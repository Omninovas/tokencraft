//! End-to-end auth flow tests through the real router against `foundation_test`.
//!
//! Uses unique emails per run so rows never collide; the test database accumulates harmlessly
//! in the disposable database selected by `FOUNDATION_TEST_DATABASE_URL`.

mod common;

use common::{
  app_and_pool, body_json, delete, get, post, put, session_cookie, test_state, unique_email,
  wait_for_identity_lock, JWT_SECRET,
};

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tokio::time::{timeout, Duration};
use tower::ServiceExt; // oneshot

use api_gateway::auth::token::JwtKeys;
use api_gateway::AppState;

async fn pending_signup(
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  email: &str,
  password_hash: Option<String>,
) -> db_queries::User {
  let verified = password_hash.is_none().then(chrono::Utc::now);
  let user = db_queries::users::create_user(&mut **tx, db_queries::users::NewUser {
    email: email.to_owned(), email_clean: email.to_owned(), email_original: email.to_owned(),
    password_hash, display_name: None, email_verified_at: verified,
  }).await.unwrap();
  let account = db_queries::accounts::create_account(&mut **tx, db_queries::accounts::NewAccount {
    name: None, placeholder_business_name: "Signup Fixture",
  }).await.unwrap();
  db_queries::members::create_membership(&mut **tx, &account.id, &user.id, enums::MemberRole::Owner)
    .await.unwrap();
  user
}

#[tokio::test]
async fn concurrent_password_signup_resolves_to_the_winning_account() {
  const PASSWORD: &str = "signup-fixture-password";
  let (app, pool) = app_and_pool().await;
  let hash = api_gateway::auth::password::hash_password(PASSWORD).await.unwrap();
  for matching in [true, false] {
    let email = unique_email();
    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    let winner = pending_signup(&mut held, &email, Some(hash.clone())).await;
    let password = if matching { PASSWORD } else { "another-fixture-password" };
    let request = tokio::spawn(app.clone().oneshot(post(
      "/v1/auth/signup", json!({ "email": email, "password": password }), None,
    )));
    wait_for_identity_lock(&pool, blocker).await;
    held.commit().await.unwrap();

    let response = timeout(Duration::from_secs(5), request).await.unwrap().unwrap().unwrap();
    if matching {
      assert_eq!(response.status(), StatusCode::CREATED);
      assert!(session_cookie(&response).is_some());
      assert_eq!(body_json(response).await["user"]["id"], winner.id.as_str());
    } else {
      assert_eq!(response.status(), StatusCode::CONFLICT);
      assert!(session_cookie(&response).is_none());
    }
    let memberships = db_queries::members::list_memberships_for_user(&pool, &winner.id).await.unwrap();
    assert_eq!(memberships.len(), 1);
    let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &winner.id).await.unwrap();
    assert_eq!(sessions.len(), usize::from(matching));
  }
}

#[tokio::test]
async fn concurrent_sso_signup_resolves_only_using_the_provider_subject() {
  let (app, pool) = app_with_google().await;
  for (same_email, same_subject) in [(true, true), (false, true), (true, false)] {
    let email = unique_email();
    let sub = id_core::mint("g");
    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    let winner = pending_signup(&mut held, &email, None).await;
    db_queries::sso::create_sso_connection(&mut *held, db_queries::sso::NewSsoConnection {
      user_id: &winner.id, provider: "google", provider_user_id: &sub,
      provider_email: &email, provider_user_display_name: None,
    }).await.unwrap();
    let presented_email = if same_email { email.clone() } else { unique_email() };
    let presented_sub = if same_subject { sub } else { id_core::mint("g") };
    let request = tokio::spawn(app.clone().oneshot(post("/v1/auth/oauth/google/callback", json!({
      "credential": google_credential(&presented_sub, &presented_email, "Fixture", true),
    }), None)));
    wait_for_identity_lock(&pool, blocker).await;
    held.commit().await.unwrap();

    let response = timeout(Duration::from_secs(5), request).await.unwrap().unwrap().unwrap();
    if same_subject {
      assert_eq!(response.status(), StatusCode::OK);
      assert!(session_cookie(&response).is_some());
      assert_eq!(body_json(response).await["user"]["id"], winner.id.as_str());
    } else {
      assert_eq!(response.status(), StatusCode::CONFLICT);
      assert!(session_cookie(&response).is_none());
      assert!(db_queries::sso::find_sso_by_provider_sub(&pool, "google", &presented_sub).await.unwrap().is_none());
    }
    if !same_email {
      assert!(db_queries::users::find_user_by_email(&pool, &presented_email).await.unwrap().is_none());
    }
    let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &winner.id).await.unwrap();
    assert_eq!(sessions.len(), usize::from(same_subject));
  }
}

#[tokio::test]
async fn concurrent_sso_link_conflict_keeps_the_winning_connection() {
  let (app, pool) = app_with_google().await;
  let response = app.clone().oneshot(post("/v1/auth/signup", json!({
    "email": unique_email(), "password": "connection-fixture-password",
  }), None)).await.unwrap();
  assert_eq!(response.status(), StatusCode::CREATED);
  let cookie = session_cookie(&response).unwrap();
  let signed_in: ids::UserId = body_json(response).await["user"]["id"].as_str().unwrap().parse().unwrap();
  let sub = id_core::mint("g");
  let email = unique_email();
  let mut held = pool.begin().await.unwrap();
  let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
  let winner = pending_signup(&mut held, &email, None).await;
  let connection = db_queries::sso::create_sso_connection(&mut *held, db_queries::sso::NewSsoConnection {
    user_id: &winner.id, provider: "google", provider_user_id: &sub,
    provider_email: &email, provider_user_display_name: None,
  }).await.unwrap();
  let request = tokio::spawn(app.oneshot(post("/v1/auth/login_methods/google", json!({
    "credential": google_credential(&sub, &email, "Fixture", true),
  }), Some(&cookie))));
  wait_for_identity_lock(&pool, blocker).await;
  held.commit().await.unwrap();

  let response = timeout(Duration::from_secs(5), request).await.unwrap().unwrap().unwrap();
  assert_eq!(response.status(), StatusCode::CONFLICT);
  let linked = db_queries::sso::find_sso_by_provider_sub(&pool, "google", &sub).await.unwrap().unwrap();
  assert_eq!(linked.id, connection.id);
  assert_eq!(linked.user_id, winner.id);
  assert!(db_queries::sso::list_sso_for_user(&pool, &signed_in).await.unwrap().is_empty());
}

#[tokio::test]
async fn password_sign_in_rechecks_identity_before_creating_a_session() {
  const PASSWORD: &str = "signin-fixture-password";
  let (app, pool) = app_and_pool().await;
  for change in ["password", "email", "session version"] {
    let email = unique_email();
    let signup = app.clone().oneshot(post(
      "/v1/auth/signup", json!({ "email": email, "password": PASSWORD }), None,
    )).await.unwrap();
    assert_eq!(signup.status(), StatusCode::CREATED);
    let user: ids::UserId = body_json(signup).await["user"]["id"].as_str().unwrap().parse().unwrap();
    let replacement = api_gateway::auth::password::hash_password("replacement-fixture-password").await.unwrap();
    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    assert!(db_queries::users::lock_user_identity(&mut held, &user).await.unwrap().is_some());
    let request = tokio::spawn(app.clone().oneshot(post(
      "/v1/auth/login", json!({ "email": email, "password": PASSWORD }), None,
    )));
    wait_for_identity_lock(&pool, blocker).await;
    match change {
      "password" => {
        db_queries::users::set_password_hash(&mut *held, &user, &replacement).await.unwrap();
      }
      "email" => {
        let next = unique_email();
        db_queries::users::update_email(&mut *held, &user, &next, &next, &next).await.unwrap();
      }
      "session version" => {
        db_queries::users::bump_session_version(&mut *held, &user).await.unwrap();
      }
      _ => unreachable!(),
    }
    held.commit().await.unwrap();
    let response = timeout(Duration::from_secs(5), request).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{change}");
    assert!(session_cookie(&response).is_none());
    let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &user).await.unwrap();
    assert_eq!(sessions.len(), 1);
  }
}

#[tokio::test]
async fn sso_sign_in_rechecks_the_link_before_creating_a_session() {
  let (app, pool) = app_with_google().await;
  let sub = id_core::mint("g");
  let email = unique_email();
  let request = || post("/v1/auth/oauth/google/callback", json!({
    "credential": google_credential(&sub, &email, "Fixture", true),
  }), None);
  let signup = app.clone().oneshot(request()).await.unwrap();
  assert_eq!(signup.status(), StatusCode::OK);
  let user: ids::UserId = body_json(signup).await["user"]["id"].as_str().unwrap().parse().unwrap();
  let existing = db_queries::sso::find_sso_by_provider_sub(&pool, "google", &sub).await.unwrap().unwrap();

  let mut held = pool.begin().await.unwrap();
  let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
  assert!(db_queries::users::lock_user_identity(&mut held, &user).await.unwrap().is_some());
  let response = tokio::spawn(app.clone().oneshot(request()));
  wait_for_identity_lock(&pool, blocker).await;
  assert_eq!(db_queries::sso::delete_sso_connection(&mut *held, &user, &existing.id).await.unwrap(), 1);
  held.commit().await.unwrap();

  let response = timeout(Duration::from_secs(5), response).await.unwrap().unwrap().unwrap();
  assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
  assert!(session_cookie(&response).is_none());
  let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &user).await.unwrap();
  assert_eq!(sessions.len(), 1);
}

#[tokio::test]
async fn account_changes_recheck_the_acting_session_inside_the_transaction() {
  const PASSWORD: &str = "identity-fixture-password";
  let (app, pool) = app_with_google().await;
  let email = unique_email();
  let signup = app.clone().oneshot(post(
    "/v1/auth/signup", json!({ "email": email, "password": PASSWORD }), None,
  )).await.unwrap();
  assert_eq!(signup.status(), StatusCode::CREATED);
  let keeper = session_cookie(&signup).unwrap();
  let user_id: ids::UserId = body_json(signup).await["user"]["id"].as_str().unwrap().parse().unwrap();
  let original = db_queries::users::find_user_by_id(&pool, &user_id).await.unwrap().unwrap();
  let keeper_id = session_id(&app, &keeper).await;

  let linked_sub = id_core::mint("g");
  let link = app.clone().oneshot(post("/v1/auth/login_methods/google", json!({
    "credential": google_credential(&linked_sub, &email, "Fixture", true),
  }), Some(&keeper))).await.unwrap();
  assert_eq!(link.status(), StatusCode::OK);
  let connected = db_queries::sso::list_sso_for_user(&pool, &user_id).await.unwrap().remove(0);
  let new_sub = id_core::mint("g");
  let login = || app.clone().oneshot(post(
    "/v1/auth/login", json!({ "email": email, "password": PASSWORD }), None,
  ));

  for operation in ["email", "password", "link", "unlink", "device", "other devices"] {
    let acting = session_cookie(&login().await.unwrap()).unwrap();
    let acting_id = session_id(&app, &acting).await;
    let cookie = Some(acting.as_str());
    let request = match operation {
      "email" => put("/v1/auth/email", json!({
        "new_email": unique_email(), "current_password": PASSWORD,
      }), cookie),
      "password" => put("/v1/auth/password", json!({
        "current_password": PASSWORD, "new_password": "replacement-fixture-password",
        "logout_other_sessions": true,
      }), cookie),
      "link" => post("/v1/auth/login_methods/google", json!({
        "credential": google_credential(&new_sub, &email, "Fixture", true),
      }), cookie),
      "unlink" => delete(&format!("/v1/auth/login_methods/{}", connected.id), cookie),
      "device" => delete(&format!("/v1/auth/sessions/{keeper_id}"), cookie),
      "other devices" => delete("/v1/auth/sessions?others=true", cookie),
      _ => unreachable!(),
    };

    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    assert!(db_queries::users::lock_user_identity(&mut held, &user_id).await.unwrap().is_some());
    let response = tokio::spawn(app.clone().oneshot(request));
    wait_for_identity_lock(&pool, blocker).await;
    assert!(db_queries::sessions::revoke_session(&mut *held, &acting_id).await.unwrap());
    held.commit().await.unwrap();
    let response = timeout(Duration::from_secs(5), response).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{operation}");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
    assert!(session_cookie(&response).is_none());
  }

  let user = db_queries::users::find_user_by_id(&pool, &user_id).await.unwrap().unwrap();
  assert_eq!(user.email, original.email);
  assert_eq!(user.session_version, original.session_version);
  assert!(user.password_hash == original.password_hash);
  let methods = db_queries::sso::list_sso_for_user(&pool, &user_id).await.unwrap();
  assert_eq!(methods.len(), 1);
  assert_eq!(methods[0].id, connected.id);
  assert_eq!(session_id(&app, &keeper).await, keeper_id);

  let other = session_cookie(&login().await.unwrap()).unwrap();
  let signed_out = app.clone().oneshot(delete("/v1/auth/sessions?others=true", Some(&keeper))).await.unwrap();
  assert_eq!(signed_out.status(), StatusCode::OK);
  let reminted = session_cookie(&signed_out).unwrap();
  assert_eq!(session_id(&app, &reminted).await, keeper_id);
  for old in [keeper, other] {
    let response = app.clone().oneshot(get("/v1/auth/me", Some(&old))).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
  }
}

async fn session_id(app: &Router, cookie: &str) -> ids::SessionId {
  let response = app.clone().oneshot(get("/v1/auth/me", Some(cookie))).await.unwrap();
  assert_eq!(response.status(), StatusCode::OK);
  body_json(response).await["session_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn device_changes_recheck_session_version_and_expiry_after_waiting() {
  let (app, pool) = app_and_pool().await;
  for superseded in [false, true] {
    let signup = app.clone().oneshot(post(
      "/v1/auth/signup",
      json!({ "email": unique_email(), "password": "device-fixture-password" }),
      None,
    )).await.unwrap();
    assert_eq!(signup.status(), StatusCode::CREATED);
    let cookie = session_cookie(&signup).unwrap();
    let session = session_id(&app, &cookie).await;
    let user: ids::UserId = body_json(signup).await["user"]["id"].as_str().unwrap().parse().unwrap();

    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    let original = db_queries::users::lock_user_identity(&mut held, &user).await.unwrap().unwrap();
    let request = tokio::spawn(app.clone().oneshot(delete("/v1/auth/sessions?others=true", Some(&cookie))));
    wait_for_identity_lock(&pool, blocker).await;
    let expected = if superseded {
      db_queries::users::bump_session_version(&mut *held, &user).await.unwrap()
    } else {
      sqlx::query("UPDATE sessions SET expires_at = clock_timestamp() WHERE id = $1")
        .bind(session.as_str()).execute(&mut *held).await.unwrap();
      original.session_version
    };
    held.commit().await.unwrap();

    let response = timeout(Duration::from_secs(5), request).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(session_cookie(&response).is_none());
    let current = db_queries::users::find_user_by_id(&pool, &user).await.unwrap().unwrap();
    assert_eq!(current.session_version, expected);
  }
}

#[tokio::test]
async fn browser_auth_uses_current_session_ownership_and_lifecycle() {
  let (app, pool) = app_and_pool().await;
  let signup = || app.clone().oneshot(post("/v1/auth/signup", json!({
    "email": unique_email(), "password": "session-fixture-password",
  }), None));
  let second = signup().await.unwrap();
  assert_eq!(second.status(), StatusCode::CREATED);
  let other_user = body_json(second).await["user"]["id"].as_str().unwrap().to_owned();
  for lifecycle in ["revoked", "expired", "superseded", "deleted user", "changed owner", "impersonation"] {
    let response = signup().await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let cookie = session_cookie(&response).unwrap();
    let details = body_json(response).await;
    let user: ids::UserId = details["user"]["id"].as_str().unwrap().parse().unwrap();
    let session: ids::SessionId = details["session_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(session_id(&app, &cookie).await, session);

    match lifecycle {
      "revoked" => {
        assert!(db_queries::sessions::revoke_session(&pool, &session).await.unwrap());
      }
      "expired" => {
        sqlx::query("UPDATE sessions SET expires_at = clock_timestamp() WHERE id = $1")
          .bind(session.as_str()).execute(&pool).await.unwrap();
      }
      "superseded" => {
        db_queries::users::bump_session_version(&pool, &user).await.unwrap();
      }
      "deleted user" => {
        sqlx::query("UPDATE users SET deleted_at = clock_timestamp() WHERE id = $1")
          .bind(user.as_str()).execute(&pool).await.unwrap();
      }
      "changed owner" => {
        sqlx::query("UPDATE sessions SET user_id = $2 WHERE id = $1")
          .bind(session.as_str()).bind(&other_user).execute(&pool).await.unwrap();
      }
      "impersonation" => {
        sqlx::query("UPDATE sessions SET impersonator_user_id = $2 WHERE id = $1")
          .bind(session.as_str()).bind(&other_user).execute(&pool).await.unwrap();
      }
      _ => unreachable!(),
    }

    let response = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
    if lifecycle == "impersonation" {
      assert_eq!(response.status(), StatusCode::OK);
      let me = body_json(response).await;
      assert_eq!(me["user"]["id"], user.as_str());
      assert_eq!(me["session_id"], session.as_str());
      assert_eq!(me["impersonation"], true);
    } else {
      assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{lifecycle}");
    }
  }
}

#[tokio::test]
async fn signup_sets_cookie_and_me_returns_user() {
  let (app, _pool) = app_and_pool().await;
  let email = unique_email();

  let resp = app
    .clone()
    .oneshot(post("/v1/auth/signup", json!({ "email": email, "password": "hunter2hunter2", "display_name": "Ada" }), None))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::CREATED);
  assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, no-store");
  let cookie = session_cookie(&resp).expect("signup should set a session cookie");
  let body = body_json(resp).await;
  assert_eq!(body["user"]["email"], email);

  // /me with the cookie → the same user.
  let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  assert_eq!(me.status(), StatusCode::OK);
  assert_eq!(me.headers()[header::CACHE_CONTROL], "private, no-store");
  assert_eq!(body_json(me).await["user"]["email"], email);

  // /me without a cookie → 401.
  let anon = app.oneshot(get("/v1/auth/me", None)).await.unwrap();
  assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
  assert_eq!(anon.headers()[header::CACHE_CONTROL], "private, no-store");
}

#[tokio::test]
async fn short_password_is_rejected() {
  let (app, _pool) = app_and_pool().await;
  let resp = app
    .oneshot(post("/v1/auth/signup", json!({ "email": unique_email(), "password": "short" }), None))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn login_succeeds_with_correct_password_and_fails_otherwise() {
  let (app, pool) = app_and_pool().await;
  let email = unique_email();
  let pw = "correct horse staple";

  let signup = app.clone().oneshot(post(
    "/v1/auth/signup", json!({ "email": email, "password": pw }), None,
  )).await.unwrap();
  assert_eq!(signup.status(), StatusCode::CREATED);
  let user: ids::UserId = body_json(signup).await["user"]["id"].as_str().unwrap().parse().unwrap();
  let mut concurrent = pool.begin().await.unwrap();
  assert!(db_queries::users::lock_user_for_sign_in(&mut concurrent, &user).await.unwrap().is_some());
  let ok = timeout(Duration::from_secs(5), app.clone().oneshot(post(
    "/v1/auth/login", json!({ "email": email, "password": pw }), None,
  ))).await.expect("sign-ins can share the same identity lock").unwrap();
  concurrent.commit().await.unwrap();
  assert_eq!(ok.status(), StatusCode::OK);
  assert!(session_cookie(&ok).is_some());

  let bad = app.clone().oneshot(post("/v1/auth/login", json!({ "email": email, "password": "wrong" }), None)).await.unwrap();
  assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);

  // Unknown email → same generic 401 (no enumeration).
  let unknown = app.oneshot(post("/v1/auth/login", json!({ "email": "nobody@example.com", "password": "x" }), None)).await.unwrap();
  assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn duplicate_signup_with_wrong_password_conflicts() {
  let (app, _pool) = app_and_pool().await;
  let email = unique_email();
  app.clone().oneshot(post("/v1/auth/signup", json!({ "email": email, "password": "firstpass1" }), None)).await.unwrap();

  let dup = app.oneshot(post("/v1/auth/signup", json!({ "email": email, "password": "different!" }), None)).await.unwrap();
  assert_eq!(dup.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn logout_revokes_the_session() {
  let (app, _pool) = app_and_pool().await;
  let email = unique_email();
  let signup = app.clone().oneshot(post("/v1/auth/signup", json!({ "email": email, "password": "logmeout12" }), None)).await.unwrap();
  let cookie = session_cookie(&signup).unwrap();

  // logout
  let out = app.clone().oneshot(post("/v1/auth/logout", json!({}), Some(&cookie))).await.unwrap();
  assert_eq!(out.status(), StatusCode::OK);

  // the same cookie is now rejected (session revoked → online check fails)
  let me = app.oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  assert_eq!(me.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn targeted_sign_out_keeps_the_replacement_session_and_audits_once() {
  let (app, _pool) = app_and_pool().await;
  let email = unique_email();
  let credentials = json!({ "email": email, "password": "session-fixture-password" });
  let signup = app.clone().oneshot(post("/v1/auth/signup", credentials.clone(), None)).await.unwrap();
  assert_eq!(signup.status(), StatusCode::CREATED);
  let original = session_cookie(&signup).unwrap();
  let target = session_id(&app, &original).await;
  let path = format!("/v1/auth/sessions/{target}");

  let outsider = app.clone().oneshot(post("/v1/auth/signup", json!({
    "email": unique_email(), "password": "outsider-fixture-password",
  }), None)).await.unwrap();
  assert_eq!(outsider.status(), StatusCode::CREATED);
  let outsider = session_cookie(&outsider).unwrap();
  let denied = app.clone().oneshot(delete(&path, Some(&outsider))).await.unwrap();
  assert_eq!(denied.status(), StatusCode::NOT_FOUND);
  assert_eq!(denied.headers()[header::CACHE_CONTROL], "private, no-store");
  assert!(!denied.headers().contains_key(header::SET_COOKIE));
  assert_eq!(session_id(&app, &original).await, target);

  let login = app.clone().oneshot(post("/v1/auth/login", credentials, None)).await.unwrap();
  assert_eq!(login.status(), StatusCode::OK);
  let replacement = session_cookie(&login).unwrap();
  let replacement_id = session_id(&app, &replacement).await;
  assert_ne!(target, replacement_id);
  let (first, retry) = tokio::join!(
    app.clone().oneshot(delete(&path, Some(&replacement))),
    app.clone().oneshot(delete(&path, Some(&replacement))),
  );
  for response in [first.unwrap(), retry.unwrap()] {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
    assert!(!response.headers().contains_key(header::SET_COOKIE));
  }

  let revoked = app.clone().oneshot(get("/v1/auth/me", Some(&original))).await.unwrap();
  assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
  assert_eq!(session_id(&app, &replacement).await, replacement_id);
  let audit = app.oneshot(get("/v1/user/audit_logs", Some(&replacement))).await.unwrap();
  assert_eq!(audit.status(), StatusCode::OK);
  let body = body_json(audit).await;
  let revocations = body["items"].as_array().unwrap().iter().filter(|row| row["event"] == "session_revoked");
  assert_eq!(revocations.count(), 1);
}

/* ── Google SSO (GIS credential flow — tokens signed with a throwaway TEST key) ── */

const GOOGLE_TEST_KEY_PEM: &str = include_str!("fixtures/google_test_key.pem");
const GOOGLE_TEST_JWKS: &str = include_str!("fixtures/google_test_jwks.json");
const GOOGLE_TEST_CLIENT_ID: &str = "test-client-id.apps.googleusercontent.com";

/// An app whose Google verifier trusts the TEST keypair — full flow, no network, no secrets.
async fn app_with_google() -> (Router, db::PgPool) {
  let pool = db::test_fixtures::create_test_pool().await;
  let state = AppState {
    google: Some(Arc::new(api_gateway::auth::google::GoogleAuth::with_static_jwks(
      GOOGLE_TEST_CLIENT_ID.to_string(),
      GOOGLE_TEST_JWKS,
    ))),
    ..test_state(pool.clone())
  };
  (api_gateway::build_router(state), pool)
}

fn google_credential(sub: &str, email: &str, name: &str, email_verified: bool) -> String {
  use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
  let now = chrono::Utc::now().timestamp();
  let claims = json!({
    "iss": "https://accounts.google.com",
    "aud": GOOGLE_TEST_CLIENT_ID,
    "sub": sub,
    "email": email,
    "email_verified": email_verified,
    "name": name,
    "iat": now,
    "exp": now + 300,
  });
  let mut header = Header::new(Algorithm::RS256);
  header.kid = Some("foundation-test-key".to_string());
  encode(&header, &claims, &EncodingKey::from_rsa_pem(GOOGLE_TEST_KEY_PEM.as_bytes()).unwrap()).unwrap()
}

#[tokio::test]
async fn google_sso_signs_up_then_logs_in_on_repeat() {
  let (app, pool) = app_with_google().await;
  let email = unique_email();
  let sub = format!("10881{}", id_core::mint("g"));

  // First visit: verified credential → user + own org created, session cookie set.
  let credential = google_credential(&sub, &email, "SSO User", true);
  let first = app
    .clone()
    .oneshot(post("/v1/auth/oauth/google/callback", json!({ "credential": credential }), None))
    .await
    .unwrap();
  assert_eq!(first.status(), StatusCode::OK);
  let cookie = session_cookie(&first).unwrap();
  let body = body_json(first).await;
  assert_eq!(body["user"]["email"], email);
  assert_eq!(body["user"]["display_name"], "SSO User");
  let user_id: ids::UserId = body["user"]["id"].as_str().unwrap().parse().unwrap();

  // SSO emails count as verified, the session works, and created_via says sso_signup.
  let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  let me = body_json(me).await;
  assert_eq!(me["user"]["email_verified"], true);
  assert_eq!(me["user"]["has_password"], false);
  assert_eq!(me["sso_providers"], json!(["google"]));
  let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &user_id).await.unwrap();
  assert_eq!(sessions[0].created_via, enums::SessionCreationType::SsoSignup);

  // Same (provider, sub) again — even with a CHANGED email — logs into the same user.
  let second_credential = google_credential(&sub, &unique_email(), "SSO User", true);
  let second = app
    .clone()
    .oneshot(post("/v1/auth/oauth/google/callback", json!({ "credential": second_credential }), None))
    .await
    .unwrap();
  assert_eq!(second.status(), StatusCode::OK);
  assert_eq!(body_json(second).await["user"]["id"], user_id.to_string());
  let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &user_id).await.unwrap();
  assert_eq!(sessions[0].created_via, enums::SessionCreationType::SsoLogin);
}

#[tokio::test]
async fn google_sso_rejects_bad_credentials_and_collisions() {
  let (app, _pool) = app_with_google().await;

  // Garbage / unverifiable credential → 401.
  let bad = app
    .clone()
    .oneshot(post("/v1/auth/oauth/google/callback", json!({ "credential": "not-a-real-jwt" }), None))
    .await
    .unwrap();
  assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);

  // Google-unverified email → 401 (we mark SSO emails verified, so we require Google's word).
  let email = unique_email();
  let unverified = google_credential(&format!("10882{}", id_core::mint("g")), &email, "X", false);
  let resp = app
    .clone()
    .oneshot(post("/v1/auth/oauth/google/callback", json!({ "credential": unverified }), None))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

  // Email already registered with a password and NO Google link → 409, no silent merge.
  let taken = unique_email();
  let signup = app
    .clone()
    .oneshot(post("/v1/auth/signup", json!({ "email": taken, "password": "password1" }), None))
    .await
    .unwrap();
  assert_eq!(signup.status(), StatusCode::CREATED);
  let colliding = google_credential(&format!("10883{}", id_core::mint("g")), &taken, "X", true);
  let resp = app
    .clone()
    .oneshot(post("/v1/auth/oauth/google/callback", json!({ "credential": colliding }), None))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::CONFLICT);

  // Unsupported provider → 400.
  let gh = app
    .clone()
    .oneshot(post("/v1/auth/oauth/github/callback", json!({ "credential": "x" }), None))
    .await
    .unwrap();
  assert_eq!(gh.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn google_sso_unconfigured_server_says_so() {
  let (app, _pool) = app_and_pool().await; // google: None
  let resp = app
    .oneshot(post("/v1/auth/oauth/google/callback", json!({ "credential": "anything" }), None))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn invite_create_resolve_and_accept() {
  let (app, pool) = app_and_pool().await;

  // Owner signs up.
  let owner_email = unique_email();
  let signup = app.clone().oneshot(post("/v1/auth/signup", json!({ "email": owner_email, "password": "ownerpass1" }), None)).await.unwrap();
  let owner_cookie = session_cookie(&signup).unwrap();
  let owner_id: ids::UserId = body_json(signup).await["user"]["id"].as_str().unwrap().parse().unwrap();

  // Find the owner's account (signup created it + an owner membership).
  let account_id = db_queries::members::list_memberships_for_user(&pool, &owner_id).await.unwrap()[0]
    .account_id
    .clone();

  // Owner creates an invitation.
  let invitee_email = unique_email();
  let inv = app
    .clone()
    .oneshot(post(&format!("/v1/accounts/{account_id}/invitations"), json!({ "email": invitee_email, "role": "member" }), Some(&owner_cookie)))
    .await
    .unwrap();
  assert_eq!(inv.status(), StatusCode::OK);
  let inv_body = body_json(inv).await;
  let code = inv_body["code"].as_str().unwrap().to_string();
  let invitation_id = inv_body["invitation_id"].as_str().unwrap().to_string();

  // Resolve via code (public).
  let resolved = app.clone().oneshot(get(&format!("/v1/invitations/{code}"), None)).await.unwrap();
  assert_eq!(resolved.status(), StatusCode::OK);
  assert_eq!(body_json(resolved).await["role"], "member");

  // Invitee signs up, then accepts.
  let joiner_signup = app.clone().oneshot(post("/v1/auth/signup", json!({ "email": invitee_email, "password": "joinerpass1" }), None)).await.unwrap();
  let joiner_cookie = session_cookie(&joiner_signup).unwrap();
  let joiner_id: ids::UserId = body_json(joiner_signup).await["user"]["id"].as_str().unwrap().parse().unwrap();

  let accept = app.clone().oneshot(post(&format!("/v1/invitations/{invitation_id}/accept"), json!({ "invitation": code }), Some(&joiner_cookie))).await.unwrap();
  assert_eq!(accept.status(), StatusCode::OK);

  // The joiner is now a member of the owner's account.
  let mem = db_queries::members::find_membership(&pool, &account_id, &joiner_id).await.unwrap();
  assert_eq!(mem.unwrap().role, enums::MemberRole::Member);

  // A non-member cannot invite (403/404).
  let outsider_email = unique_email();
  let outsider_signup = app.clone().oneshot(post("/v1/auth/signup", json!({ "email": outsider_email, "password": "outsider12" }), None)).await.unwrap();
  let outsider_cookie = session_cookie(&outsider_signup).unwrap();
  let forbidden = app
    .oneshot(post(&format!("/v1/accounts/{account_id}/invitations"), json!({ "email": unique_email(), "role": "member" }), Some(&outsider_cookie)))
    .await
    .unwrap();
  assert!(forbidden.status() == StatusCode::NOT_FOUND || forbidden.status() == StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn api_status_reports_reachability_and_operator_message() {
  // Quiet by default: ok, no message.
  let (app, pool) = app_and_pool().await;
  let resp = app.clone().oneshot(get("/v1/api_status", None)).await.unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let body = body_json(resp).await;
  assert_eq!(body["ok"], true);
  assert_eq!(body["message"], Value::Null);

  // With an operator message (API_STATUS_MESSAGE at deploy) it's surfaced verbatim.
  let state = AppState {
    status_message: Some("Scheduled maintenance at 03:00 UTC.".into()),
    ..test_state(pool)
  };
  let app = api_gateway::build_router(state);
  let resp = app.oneshot(get("/v1/api_status", None)).await.unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let body = body_json(resp).await;
  assert_eq!(body["ok"], true);
  assert_eq!(body["message"], "Scheduled maintenance at 03:00 UTC.");
}

#[tokio::test]
async fn sso_only_user_sets_first_password_without_current_then_rules_apply() {
  let (app, _pool) = app_with_google().await;
  let email = unique_email();
  let sub = format!("10884{}", id_core::mint("g"));

  // SSO signup — /me reports has_password: false (drives the "Set password" form).
  let credential = google_credential(&sub, &email, "SSO User", true);
  let sso = app
    .clone()
    .oneshot(post("/v1/auth/oauth/google/callback", json!({ "credential": credential }), None))
    .await
    .unwrap();
  let cookie = session_cookie(&sso).unwrap();
  let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  assert_eq!(body_json(me).await["user"]["has_password"], false);

  // Setting the FIRST password needs no current_password.
  let set = app
    .clone()
    .oneshot(put("/v1/auth/password", json!({ "new_password": "brand-new-pass1" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(set.status(), StatusCode::OK);
  let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  assert_eq!(body_json(me).await["user"]["has_password"], true);

  // Email/password login now works alongside SSO.
  let login = app
    .clone()
    .oneshot(post("/v1/auth/login", json!({ "email": email, "password": "brand-new-pass1" }), None))
    .await
    .unwrap();
  assert_eq!(login.status(), StatusCode::OK);

  // From here the normal rules apply: current required (400 absent, 401 wrong).
  let missing = app
    .clone()
    .oneshot(put("/v1/auth/password", json!({ "new_password": "another-pass-1" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
  let wrong = app
    .clone()
    .oneshot(put(
      "/v1/auth/password",
      json!({ "current_password": "not-it", "new_password": "another-pass-1" }),
      Some(&cookie),
    ))
    .await
    .unwrap();
  assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
}

/// PUT with a JSON body + optional cookie (this file's `post` is POST-only).
#[tokio::test]
async fn settings_factoids_and_monogram_gradient() {
  let (app, _pool) = app_and_pool().await;
  let email = unique_email();
  let signup = app
    .clone()
    .oneshot(post("/v1/auth/signup", json!({ "email": email, "password": "password1" }), None))
    .await
    .unwrap();
  let cookie = session_cookie(&signup).unwrap();

  // Password signup: has_password true, no SSO connections, default (null) monogram gradient.
  let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  let me = body_json(me).await;
  assert_eq!(me["user"]["has_password"], true);
  assert_eq!(me["sso_providers"], json!([]));
  assert_eq!(me["user"]["avatar"]["monogram_gradient"], Value::Null);

  // Pick a gradient — stored, echoed, and visible on /me thereafter.
  let set = app
    .clone()
    .oneshot(put("/v1/auth/avatar/monogram", json!({ "gradient": "ocean" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(set.status(), StatusCode::OK);
  assert_eq!(body_json(set).await["avatar"]["monogram_gradient"], "ocean");
  let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  assert_eq!(body_json(me).await["user"]["avatar"]["monogram_gradient"], "ocean");

  // Unknown slugs are rejected at deserialization.
  let bad = app
    .clone()
    .oneshot(put("/v1/auth/avatar/monogram", json!({ "gradient": "neon-zebra" }), Some(&cookie)))
    .await
    .unwrap();
  assert!(bad.status().is_client_error(), "got {}", bad.status());
}

/* ── GitHub SSO (web application flow against a LOCAL mock github — no secrets) ── */

const GITHUB_TEST_CLIENT_ID: &str = "Iv23test";
const GITHUB_TEST_CLIENT_SECRET: &str = "test-secret-not-real";

/// A local stand-in for github.com: token exchange (validating our creds + the code),
/// /user, and /user/emails.
async fn mock_github(user_id: u64, email: &str) -> String {
  use axum::extract::Form;
  use axum::routing::{get as axget, post as axpost};
  use axum::Json as AxJson;

  let email = email.to_string();
  let token = axpost(|Form(form): Form<Vec<(String, String)>>| async move {
    let field = |k: &str| form.iter().find(|(fk, _)| fk == k).map(|(_, v)| v.as_str());
    if field("client_id") != Some(GITHUB_TEST_CLIENT_ID)
      || field("client_secret") != Some(GITHUB_TEST_CLIENT_SECRET)
      || field("code") != Some("good-code")
    {
      return AxJson(json!({ "error": "bad_verification_code" }));
    }
    AxJson(json!({ "access_token": "ghu_testtoken", "token_type": "bearer" }))
  });
  let user = axget(move || async move {
    AxJson(json!({ "id": user_id, "login": "octocat", "name": "Octo Cat", "email": null }))
  });
  let emails = axget(move || {
    let email = email.clone();
    async move { AxJson(json!([{ "email": email, "primary": true, "verified": true }])) }
  });
  let app = Router::new()
    .route("/login/oauth/access_token", token)
    .route("/user", user)
    .route("/user/emails", emails);
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let addr = listener.local_addr().unwrap();
  tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
  format!("http://{addr}")
}

async fn app_with_github(mock_base: &str) -> (Router, db::PgPool) {
  let pool = db::test_fixtures::create_test_pool().await;
  let state = AppState {
    github: Some(Arc::new(api_gateway::auth::github::GithubAuth::with_endpoints(
      GITHUB_TEST_CLIENT_ID.into(),
      GITHUB_TEST_CLIENT_SECRET.into(),
      format!("{mock_base}/login/oauth/access_token"),
      mock_base.to_string(),
    ))),
    ..test_state(pool.clone())
  };
  (api_gateway::build_router(state), pool)
}

#[tokio::test]
async fn github_sso_signs_up_then_logs_in_on_repeat() {
  // Unique numeric id + email per run (the mock echoes them).
  let numeric_id = 100_000 + (chrono::Utc::now().timestamp_micros() % 1_000_000) as u64;
  let email = unique_email();
  let base = mock_github(numeric_id, &email).await;
  let (app, pool) = app_with_github(&base).await;

  // First visit: code exchanged, verified email fetched → user + org + session.
  let first = app
    .clone()
    .oneshot(post(
      "/v1/auth/oauth/github/callback",
      json!({ "code": "good-code", "code_verifier": "pkce-verifier-123" }),
      None,
    ))
    .await
    .unwrap();
  assert_eq!(first.status(), StatusCode::OK);
  let cookie = session_cookie(&first).unwrap();
  let body = body_json(first).await;
  assert_eq!(body["user"]["email"], email);
  assert_eq!(body["user"]["display_name"], "Octo Cat");
  let user_id: ids::UserId = body["user"]["id"].as_str().unwrap().parse().unwrap();

  // The factoids know, the email counts as verified, created_via says sso_signup.
  let me = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  let me = body_json(me).await;
  assert_eq!(me["sso_providers"], json!(["github"]));
  assert_eq!(me["user"]["email_verified"], true);
  assert_eq!(me["user"]["has_password"], false);
  let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &user_id).await.unwrap();
  assert_eq!(sessions[0].created_via, enums::SessionCreationType::SsoSignup);

  // Same numeric id again → logs into the same user (created_via sso_login).
  let second = app
    .clone()
    .oneshot(post("/v1/auth/oauth/github/callback", json!({ "code": "good-code" }), None))
    .await
    .unwrap();
  assert_eq!(second.status(), StatusCode::OK);
  assert_eq!(body_json(second).await["user"]["id"], user_id.to_string());
  let sessions = db_queries::sessions::list_live_sessions_for_user(&pool, &user_id).await.unwrap();
  assert_eq!(sessions[0].created_via, enums::SessionCreationType::SsoLogin);

  // A bad/stolen code → 401; a missing code → 400.
  let bad = app
    .clone()
    .oneshot(post("/v1/auth/oauth/github/callback", json!({ "code": "stolen" }), None))
    .await
    .unwrap();
  assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
  let missing = app
    .clone()
    .oneshot(post("/v1/auth/oauth/github/callback", json!({}), None))
    .await
    .unwrap();
  assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn github_sso_unconfigured_server_says_so() {
  let (app, _pool) = app_and_pool().await; // github: None
  let resp = app
    .oneshot(post("/v1/auth/oauth/github/callback", json!({ "code": "anything" }), None))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/* ── Login methods: link / unlink SSO from settings ── */

#[tokio::test]
async fn login_methods_link_and_unlink_google() {
  let (app, _pool) = app_with_google().await;

  // A password user (email not yet verified — the password alone permits removal).
  let email = unique_email();
  let signup = app
    .clone()
    .oneshot(post("/v1/auth/signup", json!({ "email": email, "password": "password1" }), None))
    .await
    .unwrap();
  let cookie = session_cookie(&signup).unwrap();

  let list = app.clone().oneshot(get("/v1/auth/login_methods", Some(&cookie))).await.unwrap();
  let list = body_json(list).await;
  assert_eq!(list["password"]["is_enabled"], true);
  assert_eq!(list["sso_connections"], json!([]));

  // Link Google (provider email may differ from the account email — allowed by design).
  let sub = format!("10885{}", id_core::mint("g"));
  let credential = google_credential(&sub, &unique_email(), "Ada", true);
  let linked = app
    .clone()
    .oneshot(post("/v1/auth/login_methods/google", json!({ "credential": credential }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(linked.status(), StatusCode::OK);
  let linked = body_json(linked).await;
  assert_eq!(linked["sso_connections"].as_array().unwrap().len(), 1);
  assert_eq!(linked["sso_connections"][0]["provider"], "google");
  let sso_id = linked["sso_connections"][0]["id"].as_str().unwrap().to_string();

  let another = google_credential(&id_core::mint("g"), &unique_email(), "Fixture", true);
  let conflict = app.clone().oneshot(post(
    "/v1/auth/login_methods/google", json!({ "credential": another }), Some(&cookie),
  )).await.unwrap();
  assert_eq!(conflict.status(), StatusCode::CONFLICT);

  // Linking the same sub to a DIFFERENT user → 409, never a silent move.
  let other = app
    .clone()
    .oneshot(post("/v1/auth/signup", json!({ "email": unique_email(), "password": "password1" }), None))
    .await
    .unwrap();
  let other_cookie = session_cookie(&other).unwrap();
  let stolen = google_credential(&sub, &unique_email(), "Ada", true);
  let conflict = app
    .clone()
    .oneshot(post("/v1/auth/login_methods/google", json!({ "credential": stolen }), Some(&other_cookie)))
    .await
    .unwrap();
  assert_eq!(conflict.status(), StatusCode::CONFLICT);

  // Unlink (password set → allowed); the connect/disconnect pair is audited.
  let unlink = Request::builder()
    .method("DELETE")
    .uri(format!("/v1/auth/login_methods/{sso_id}"))
    .header(header::COOKIE, &cookie)
    .body(Body::empty())
    .unwrap();
  let resp = app.clone().oneshot(unlink).await.unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let list = app.clone().oneshot(get("/v1/auth/login_methods", Some(&cookie))).await.unwrap();
  assert_eq!(body_json(list).await["sso_connections"], json!([]));

  let audit = app.clone().oneshot(get("/v1/user/audit_logs", Some(&cookie))).await.unwrap();
  let audit = body_json(audit).await;
  let events: Vec<&str> = audit["items"].as_array().unwrap().iter().map(|i| i["event"].as_str().unwrap()).collect();
  assert!(events.contains(&"sso_connected"), "events: {events:?}");
  assert!(events.contains(&"sso_disconnected"), "events: {events:?}");

  // Unknown id → 404.
  let ghost = ids::SsoConnectionId::generate();
  let resp = app
    .clone()
    .oneshot(
      Request::builder()
        .method("DELETE")
        .uri(format!("/v1/auth/login_methods/{ghost}"))
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap(),
    )
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unlink_is_refused_when_it_could_lock_the_user_out() {
  let (app, pool) = app_and_pool().await;

  // Hand-craft the dangerous state: NO password, UNVERIFIED email, one SSO connection.
  let email = unique_email();
  let user = db_queries::users::create_user(
    &pool,
    db_queries::users::NewUser {
      email: email.clone(),
      email_clean: email.clone(),
      email_original: email.clone(),
      password_hash: None,
      display_name: None,
      email_verified_at: None,
    },
  )
  .await
  .unwrap();
  let conn = db_queries::sso::create_sso_connection(
    &pool,
    db_queries::sso::NewSsoConnection {
      user_id: &user.id,
      provider: "google",
      provider_user_id: &format!("10886{}", id_core::mint("g")),
      provider_email: &email,
      provider_user_display_name: None,
    },
  )
  .await
  .unwrap();
  let session = db_queries::sessions::create_session(
    &pool,
    db_queries::sessions::NewSession {
      user_id: &user.id,
      expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
      ip: None,
      user_agent: None,
      device: None,
      impersonator_user_id: None,
      created_via: enums::SessionCreationType::SsoLogin,
    },
  )
  .await
  .unwrap();
  let token = JwtKeys::new(JWT_SECRET).mint(session.id.as_str(), user.id.as_str(), user.session_version).unwrap();
  let cookie = format!("foundation_session={token}");

  // Removal would strand them: no password to log in with, no verified email to reset with.
  let unlink = |cookie: String| {
    Request::builder()
      .method("DELETE")
      .uri(format!("/v1/auth/login_methods/{}", conn.id))
      .header(header::COOKIE, cookie)
      .body(Body::empty())
      .unwrap()
  };
  let refused = app.clone().oneshot(unlink(cookie.clone())).await.unwrap();
  assert_eq!(refused.status(), StatusCode::FORBIDDEN);

  // A password gives them a way back in — now removal is allowed.
  db_queries::users::set_password_hash(&pool, &user.id, "argon2$fakehash").await.unwrap();
  let allowed = app.clone().oneshot(unlink(cookie)).await.unwrap();
  assert_eq!(allowed.status(), StatusCode::OK);
}
