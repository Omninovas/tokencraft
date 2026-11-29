//! Password recovery through the real gateway router and disposable PostgreSQL.

mod common;

use api_gateway::auth::service::begin_password_reset;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use common::{app_and_pool, body_json, get, post, put, session_cookie, unique_email, wait_for_identity_lock};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::time::{timeout, Duration};
use tower::ServiceExt;

const INITIAL_PASSWORD: &str = "initial-fixture-password";
const NEXT_PASSWORD: &str = "new-fixture-password";

async fn signup(app: &Router, email: &str) -> (String, ids::UserId) {
  let response = app.clone().oneshot(post(
    "/v1/auth/signup", json!({ "email": email, "password": INITIAL_PASSWORD }), None,
  )).await.unwrap();
  assert_eq!(response.status(), StatusCode::CREATED);
  let cookie = session_cookie(&response).unwrap();
  let user_id = body_json(response).await["user"]["id"].as_str().unwrap().parse().unwrap();
  (cookie, user_id)
}

async fn elapse_reset_cooldown(pool: &db::PgPool, user: &ids::UserId) {
  sqlx::query("UPDATE password_resets SET created_at = created_at - interval '61 seconds' WHERE user_id = $1")
    .bind(user.as_str()).execute(pool).await.unwrap();
}

fn confirm(token: &str, password: &str, logout: bool) -> Request<Body> {
  post("/v1/auth/password-reset/confirm", json!({
    "token": token, "new_password": password, "logout_other_sessions": logout,
  }), None)
}

#[tokio::test]
async fn reset_links_are_bound_to_current_identity_and_preserve_optional_sessions() {
  let (app, pool) = app_and_pool().await;
  let email = unique_email();
  let (cookie, user_id) = signup(&app, &email).await;

  let request = |address: &str| app.clone().oneshot(post(
    "/v1/auth/password-reset", json!({ "email": address }), None,
  ));
  let known = request(&email).await.unwrap();
  let unknown = request(&unique_email()).await.unwrap();
  assert_eq!(known.status(), StatusCode::OK);
  assert_eq!(unknown.status(), StatusCode::OK);
  assert_eq!(body_json(known).await, body_json(unknown).await);

  // The legacy insert shape represents a link carried forward from schema 120.
  let legacy = format!("legacy-{}", ids::PasswordResetId::generate());
  sqlx::query("INSERT INTO password_resets (id, user_id, token_hash, expires_at) \
               VALUES ($1, $2, $3, clock_timestamp() + interval '1 hour')")
    .bind(ids::PasswordResetId::generate().as_str()).bind(user_id.as_str())
    .bind(hex::encode(Sha256::digest(legacy.as_bytes()))).execute(&pool).await.unwrap();
  let rejected = app.clone().oneshot(confirm(&legacy, NEXT_PASSWORD, false)).await.unwrap();
  assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

  elapse_reset_cooldown(&pool, &user_id).await;
  let before_email_change = begin_password_reset(&pool, &email).await.unwrap().unwrap();
  for address in [unique_email(), email.clone()] {
    let changed = app.clone().oneshot(put("/v1/auth/email", json!({
      "new_email": address, "current_password": INITIAL_PASSWORD,
    }), Some(&cookie))).await.unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
  }
  let rejected = app.clone().oneshot(confirm(&before_email_change.token, NEXT_PASSWORD, false)).await.unwrap();
  assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

  let before_password_change = begin_password_reset(&pool, &email).await.unwrap().unwrap();
  let changed = app.clone().oneshot(put("/v1/auth/password", json!({
    "current_password": INITIAL_PASSWORD, "new_password": "changed-fixture-password",
  }), Some(&cookie))).await.unwrap();
  assert_eq!(changed.status(), StatusCode::OK);
  let rejected = app.clone().oneshot(confirm(&before_password_change.token, NEXT_PASSWORD, false)).await.unwrap();
  assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

  let current = begin_password_reset(&pool, &email).await.unwrap().unwrap();
  assert_eq!(current.to_email, email);
  let reset = app.clone().oneshot(confirm(&current.token, NEXT_PASSWORD, false)).await.unwrap();
  assert_eq!(reset.status(), StatusCode::OK);
  assert_eq!(app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap().status(), StatusCode::OK);
  let login = app.clone().oneshot(post(
    "/v1/auth/login", json!({ "email": email, "password": NEXT_PASSWORD }), None,
  )).await.unwrap();
  assert_eq!(login.status(), StatusCode::OK);
  let replay = app.oneshot(confirm(&current.token, INITIAL_PASSWORD, false)).await.unwrap();
  assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn one_reset_wins_and_global_sign_out_revokes_session_rows() {
  let (app, pool) = app_and_pool().await;
  let email = unique_email();
  let (first_cookie, user_id) = signup(&app, &email).await;
  let login = app.clone().oneshot(post(
    "/v1/auth/login", json!({ "email": email, "password": INITIAL_PASSWORD }), None,
  )).await.unwrap();
  let second_cookie = session_cookie(&login).unwrap();

  let first = begin_password_reset(&pool, &email).await.unwrap().unwrap();
  elapse_reset_cooldown(&pool, &user_id).await;
  let second = begin_password_reset(&pool, &email).await.unwrap().unwrap();
  let (one, two) = tokio::join!(
    app.clone().oneshot(confirm(&first.token, NEXT_PASSWORD, true)),
    app.clone().oneshot(confirm(&second.token, NEXT_PASSWORD, true)),
  );
  let mut statuses = [one.unwrap().status().as_u16(), two.unwrap().status().as_u16()];
  statuses.sort();
  assert_eq!(statuses, [200, 400]);
  for cookie in [first_cookie, second_cookie] {
    let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
    assert_eq!(me.status(), StatusCode::UNAUTHORIZED);
  }
  assert!(db_queries::sessions::list_live_sessions_for_user(&pool, &user_id).await.unwrap().is_empty());
  let (claimed, audits): (i64, i64) = sqlx::query_as(
    "SELECT (SELECT count(*) FROM password_resets WHERE user_id = $1 AND used_at IS NOT NULL), \
            (SELECT count(*) FROM user_audit_logs WHERE user_id = $1 AND event = 'password_reset')",
  ).bind(user_id.as_str()).fetch_one(&pool).await.unwrap();
  assert_eq!((claimed, audits), (1, 1));
}

#[tokio::test]
async fn reset_rechecks_identity_and_expiry_after_waiting() {
  use db_queries::users::{find_user_by_id, lock_user_identity, set_password_hash};

  let (app, pool) = app_and_pool().await;
  let email = unique_email();
  let (_, user_id) = signup(&app, &email).await;
  let user = find_user_by_id(&pool, &user_id).await.unwrap().unwrap();

  for identity_changes in [true, false] {
    let reset = begin_password_reset(&pool, &email).await.unwrap().unwrap();
    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    assert!(lock_user_identity(&mut held, &user_id).await.unwrap().is_some());
    let response = tokio::spawn(app.clone().oneshot(confirm(&reset.token, NEXT_PASSWORD, true)));
    wait_for_identity_lock(&pool, blocker).await;

    if identity_changes {
      // A password rotation advances the binding even if the encoded hash is the same.
      set_password_hash(&mut *held, &user_id, user.password_hash.as_deref().unwrap()).await.unwrap();
    } else {
      sqlx::query("UPDATE password_resets SET expires_at = clock_timestamp() + interval '50 milliseconds' \
                   WHERE token_hash = $1")
        .bind(hex::encode(Sha256::digest(reset.token.as_bytes()))).execute(&mut *held).await.unwrap();
      sqlx::query("SELECT pg_sleep(0.1)").execute(&mut *held).await.unwrap();
    }
    held.commit().await.unwrap();
    let response = timeout(Duration::from_secs(5), response).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
  }
  let claimed: i64 = sqlx::query_scalar("SELECT count(*) FROM password_resets WHERE user_id = $1 AND used_at IS NOT NULL")
    .bind(user_id.as_str()).fetch_one(&pool).await.unwrap();
  assert_eq!(claimed, 0);
}

#[tokio::test]
async fn reset_retries_share_limits_without_disclosing_or_consuming_the_link() {
  let (app, pool) = app_and_pool().await;
  let (peer, _peer_pool) = app_and_pool().await;
  let email = unique_email();
  let (_, user_id) = signup(&app, &email).await;
  let request = |address: &str| post("/v1/auth/password-reset", json!({ "email": address }), None);
  let (first, second) = tokio::join!(app.clone().oneshot(request(&email)), peer.clone().oneshot(request(&email)));
  let unknown = peer.clone().oneshot(request(&unique_email())).await.unwrap();
  assert_eq!(unknown.status(), StatusCode::OK);
  assert!(unknown.headers().get("Retry-After").is_none());
  let generic_body = body_json(unknown).await;
  for response in [first.unwrap(), second.unwrap()] {
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("Retry-After").is_none());
    assert_eq!(body_json(response).await, generic_body);
  }
  let (links, sends): (i64, i64) = sqlx::query_as(
    "SELECT (SELECT count(*) FROM password_resets WHERE user_id = $1), \
            (SELECT count(*) FROM email_sends WHERE user_id = $1 AND template = 'password_reset')",
  ).bind(user_id.as_str()).fetch_one(&pool).await.unwrap();
  assert_eq!((links, sends), (1, 1));

  let mut newest = None;
  for _ in 1..5 {
    elapse_reset_cooldown(&pool, &user_id).await;
    newest = begin_password_reset(&pool, &email).await.unwrap();
    assert!(newest.is_some());
  }
  elapse_reset_cooldown(&pool, &user_id).await;
  let limited = peer.clone().oneshot(request(&email)).await.unwrap();
  assert_eq!(limited.status(), StatusCode::OK);
  assert!(limited.headers().get("Retry-After").is_none());
  assert_eq!(body_json(limited).await, generic_body);
  assert!(begin_password_reset(&pool, &email).await.unwrap().is_none());

  sqlx::query("UPDATE password_resets SET created_at = clock_timestamp() - interval '3601 seconds' \
     WHERE id = (SELECT id FROM password_resets WHERE user_id = $1 ORDER BY created_at LIMIT 1)")
    .bind(user_id.as_str()).execute(&pool).await.unwrap();
  assert!(begin_password_reset(&pool, &email).await.unwrap().is_some());
  let recovery = app.oneshot(confirm(&newest.unwrap().token, NEXT_PASSWORD, false)).await.unwrap();
  assert_eq!(recovery.status(), StatusCode::OK);
}
