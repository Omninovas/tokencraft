//! End-to-end avatar + email-verification flows through the REAL router against
//! `foundation_test` — every request runs the full axum stack (routing, CORS, body limits,
//! cookie middleware, the online session check) via `tower::ServiceExt::oneshot`.
//!
//! Fixtures sign up real users over HTTP and act with their session cookie. Where a flow
//! depends on the outside world (gravatar.com, R2), the test plants the db rows the
//! background job would have written and exercises everything else for real — the genuinely
//! unreachable parts are documented in `untested.md`.

mod common;

use common::{app_and_pool, body_json, delete, get, post, post_empty, put, session_cookie, unique_email, wait_for_identity_lock};

use axum::http::StatusCode;
use axum::Router;
use serde_json::{json, Value};
use tokio::time::{timeout, Duration};
use tower::ServiceExt; // oneshot

use db_queries::{user_avatar_files, user_avatars};
use enums::AvatarFileSource;

/// Sign up a fresh user through the real endpoint; returns (cookie, user_id).
async fn signup(app: &Router) -> (String, ids::UserId) {
  let resp = app
    .clone()
    .oneshot(post(
      "/v1/auth/signup",
      json!({ "email": unique_email(), "password": "hunter2hunter2" }),
      None,
    ))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::CREATED);
  let cookie = session_cookie(&resp).expect("signup sets the session cookie");
  let body = body_json(resp).await;
  let user_id: ids::UserId = body["user"]["id"].as_str().unwrap().parse().unwrap();
  (cookie, user_id)
}

async fn me_avatar(app: &Router, cookie: &str) -> Value {
  let resp = app.clone().oneshot(get("/v1/auth/me", Some(cookie))).await.unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  body_json(resp).await["user"]["avatar"].clone()
}

/// Plant the rows the gravatar-job would have written after mirroring an image.
async fn plant_gravatar_mirror(pool: &db::PgPool, user_id: &ids::UserId) -> ids::UserAvatarFileId {
  plant_file(pool, user_id, AvatarFileSource::GravatarMirror, true).await
}

async fn plant_file(
  pool: &db::PgPool,
  user_id: &ids::UserId,
  source: AvatarFileSource,
  link_as_gravatar: bool,
) -> ids::UserAvatarFileId {
  let ulid = id_core::mint("h");
  let bucket_hash = format!("{}{}", &ulid[2..28], &ulid[2..8]);
  let file = user_avatar_files::create_user_avatar_file(
    pool,
    user_avatar_files::NewUserAvatarFile {
      user_id,
      original_user_avatar_file_id: None,
      avatar_source: source,
      bucket_hash: &bucket_hash,
      content_hash: "cafebabe",
      bucket_suffix: Some("_512"),
      bucket_extension: ".png",
      width: Some(512),
      height: Some(512),
      bytes: 999,
    },
  )
  .await
  .unwrap();
  if link_as_gravatar {
    user_avatars::set_gravatar_mirrored(pool, user_id, &file.id).await.unwrap();
  } else {
    user_avatars::set_custom_avatar(pool, user_id, &file.id).await.unwrap();
  }
  file.id
}

/* ── Gravatar: change (refresh → new mirror) ── */

#[tokio::test]
async fn changing_gravatar_full_flow() {
  let (app, pool) = app_and_pool().await;
  let (cookie, user_id) = signup(&app).await;

  // Fresh signup: auto preference, poll pending, monogram shows.
  let avatar = me_avatar(&app, &cookie).await;
  assert_eq!(avatar["preferred_source"], "not_yet_set");
  assert_eq!(avatar["source"], "letter");
  assert_eq!(avatar["gravatar_checked"], false);

  // The job mirrors one → it displays automatically (auto-pick) with CDN links.
  plant_gravatar_mirror(&pool, &user_id).await;
  let avatar = me_avatar(&app, &cookie).await;
  assert_eq!(avatar["source"], "gravatar");
  assert_eq!(avatar["has_gravatar"], true);
  let first_url = avatar["links"]["cdn_url"].as_str().unwrap().to_string();
  assert!(first_url.starts_with("http"), "links must be absolute: {first_url}");

  // The user asks for a refresh (the CHANGE) → checked goes pending, old mirror still shows.
  let resp = app
    .clone()
    .oneshot(post_empty("/v1/auth/avatar/gravatar/refresh", Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let avatar = body_json(resp).await["avatar"].clone();
  assert_eq!(avatar["gravatar_checked"], false, "refresh re-requests the poll");
  assert_eq!(avatar["source"], "gravatar", "the current mirror keeps displaying meanwhile");

  // The job re-mirrors (new image) → the links change.
  plant_gravatar_mirror(&pool, &user_id).await;
  let avatar = me_avatar(&app, &cookie).await;
  assert_eq!(avatar["gravatar_checked"], true);
  let second_url = avatar["links"]["cdn_url"].as_str().unwrap();
  assert_ne!(second_url, first_url, "a changed gravatar produces a new CDN URL");
}

/* ── Gravatar: dismiss (prefer away; mirror kept) + remove ── */

#[tokio::test]
async fn dismissing_gravatar_full_flow() {
  let (app, pool) = app_and_pool().await;
  let (cookie, user_id) = signup(&app).await;
  plant_gravatar_mirror(&pool, &user_id).await;

  // Dismiss = choose the monogram; the mirror stays available.
  let resp = app
    .clone()
    .oneshot(put("/v1/auth/avatar/preference", json!({ "source": "letter" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let avatar = body_json(resp).await["avatar"].clone();
  assert_eq!(avatar["preferred_source"], "letter");
  assert_eq!(avatar["source"], "letter");
  assert_eq!(avatar["has_gravatar"], true, "dismissal keeps the mirror");
  assert!(avatar["links"].is_null(), "monogram has no image links");

  // Re-enable by choosing it again.
  let resp = app
    .clone()
    .oneshot(put("/v1/auth/avatar/preference", json!({ "source": "gravatar" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(body_json(resp).await["avatar"]["source"], "gravatar");

  // Remove the mirror entirely → monogram, and it stays gone (no auto re-poll).
  let resp = app
    .clone()
    .oneshot(delete("/v1/auth/avatar/gravatar", Some(&cookie)))
    .await
    .unwrap();
  let avatar = body_json(resp).await["avatar"].clone();
  assert_eq!(avatar["has_gravatar"], false);
  assert_eq!(avatar["source"], "letter");
  assert_eq!(avatar["gravatar_checked"], true, "removal must not re-queue a poll");

  // Unknown enum value is rejected by serde at the boundary (422).
  let resp = app
    .clone()
    .oneshot(put("/v1/auth/avatar/preference", json!({ "source": "banana" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

/* ── Custom avatar: choose over gravatar, dismiss ──
   (SETTING via the upload endpoint needs R2 — see untested.md; the display/choice/removal
   surface is fully covered by planting the rows the upload would have written.) */

#[tokio::test]
async fn uploaded_avatar_choice_and_dismissal_full_flow() {
  let (app, pool) = app_and_pool().await;
  let (cookie, user_id) = signup(&app).await;

  // Preferring "custom" with no upload is a 400.
  let resp = app
    .clone()
    .oneshot(put("/v1/auth/avatar/preference", json!({ "source": "custom" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

  // Plant an uploaded avatar (as the upload endpoint records it) + a mirrored gravatar.
  plant_file(&pool, &user_id, AvatarFileSource::CustomUpload, false).await;
  plant_gravatar_mirror(&pool, &user_id).await;

  // Upload set the preference to custom; both options are available.
  let avatar = me_avatar(&app, &cookie).await;
  assert_eq!(avatar["source"], "custom");
  assert_eq!(avatar["has_custom"], true);
  assert_eq!(avatar["has_gravatar"], true);

  // The user can choose the gravatar OVER the upload — and switch back.
  let resp = app
    .clone()
    .oneshot(put("/v1/auth/avatar/preference", json!({ "source": "gravatar" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(body_json(resp).await["avatar"]["source"], "gravatar");
  let resp = app
    .clone()
    .oneshot(put("/v1/auth/avatar/preference", json!({ "source": "custom" }), Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(body_json(resp).await["avatar"]["source"], "custom");

  // Dismiss the upload → falls back to the gravatar (auto-pick), pointer cleared.
  let resp = app.clone().oneshot(delete("/v1/auth/avatar", Some(&cookie))).await.unwrap();
  let avatar = body_json(resp).await["avatar"].clone();
  assert_eq!(avatar["has_custom"], false);
  assert_eq!(avatar["source"], "gravatar", "auto-pick falls back to the mirrored gravatar");
}

/* ── Email change ── */

#[tokio::test]
async fn changing_email_full_flow() {
  let (app, pool) = app_and_pool().await;
  let (cookie, user_id) = signup(&app).await;

  let new_email = unique_email();
  let resp = app
    .clone()
    .oneshot(put(
      "/v1/auth/email",
      json!({ "new_email": new_email, "current_password": "hunter2hunter2" }),
      Some(&cookie),
    ))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);

  // /me reflects the new address, unverified.
  let resp = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  let user = body_json(resp).await["user"].clone();
  assert_eq!(user["email"], new_email);
  assert_eq!(user["email_verified"], false);

  // The email-change log row and the ORG-VISIBLE audit event were written.
  let change_rows: i64 =
    sqlx::query_scalar("SELECT count(*) FROM email_changes WHERE user_id = $1 AND change_source = 'user'")
      .bind(user_id.as_str())
      .fetch_one(&pool)
      .await
      .unwrap();
  assert_eq!(change_rows, 1);
  let (event_count, org_visible): (i64, bool) = sqlx::query_as(
    "SELECT count(*), bool_and(is_org_visible) FROM user_audit_logs WHERE user_id = $1 AND event = 'email_changed'",
  )
  .bind(user_id.as_str())
  .fetch_one(&pool)
  .await
  .unwrap();
  assert_eq!(event_count, 1);
  assert!(org_visible, "email_changed must be visible at the org/account level");

  // Wrong password is a 401 and changes nothing.
  let resp = app
    .clone()
    .oneshot(put(
      "/v1/auth/email",
      json!({ "new_email": unique_email(), "current_password": "wrong" }),
      Some(&cookie),
    ))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

  let (_, other_id) = signup(&app).await;
  let other = db_queries::users::find_user_by_id(&pool, &other_id).await.unwrap().unwrap();
  let conflict = app.clone().oneshot(put(
    "/v1/auth/email",
    json!({ "new_email": other.email, "current_password": "hunter2hunter2" }),
    Some(&cookie),
  )).await.unwrap();
  assert_eq!(conflict.status(), StatusCode::CONFLICT);
  let current = db_queries::users::find_user_by_id(&pool, &user_id).await.unwrap().unwrap();
  assert_eq!(current.email, new_email);
}

/* ── Send verification email + confirm ──
   (The actual Resend delivery is not exercised — key is None, so the send records + skips;
   see untested.md. Everything else is the real path.) */

#[tokio::test]
async fn send_verification_email_full_flow() {
  let (app, pool) = app_and_pool().await;
  let (cookie, user_id) = signup(&app).await;

  // Separate gateway instances share the same issuance budget.
  let (peer, _peer_pool) = app_and_pool().await;
  let request = || post_empty("/v1/auth/email/verification", Some(&cookie));
  let (first, second) = tokio::join!(app.clone().oneshot(request()), peer.oneshot(request()));
  let mut responses = [first.unwrap(), second.unwrap()];
  responses.sort_by_key(|response| response.status());
  let [accepted, limited] = responses;
  assert_eq!(accepted.status(), StatusCode::OK);
  assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
  assert_eq!(limited.headers()["Cache-Control"], "private, no-store");
  let retry: u32 = limited.headers()["Retry-After"].to_str().unwrap().parse().unwrap();
  assert!((1..=60).contains(&retry));
  assert_eq!(body_json(limited).await["error"]["code"], "email_verification_rate_limit");

  // A verification row + an email_sends log row exist.
  let token_rows: i64 =
    sqlx::query_scalar("SELECT count(*) FROM email_verifications WHERE user_id = $1 AND validated_at IS NULL \
                       AND expires_at > clock_timestamp()")
      .bind(user_id.as_str())
      .fetch_one(&pool)
      .await
      .unwrap();
  assert_eq!(token_rows, 1);
  let send_rows: i64 =
    sqlx::query_scalar("SELECT count(*) FROM email_sends WHERE user_id = $1 AND template = 'email_verify'")
      .bind(user_id.as_str())
      .fetch_one(&pool)
      .await
      .unwrap();
  assert_eq!(send_rows, 1);

  // We can't read the emailed plaintext token (only its hash is stored) — plant a known one,
  // exactly as the email link would deliver it.
  let token = format!("e2e-{}", id_core::mint("tok"));
  let token_hash = {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
  };
  sqlx::query("UPDATE email_verifications SET token_hash = $1 WHERE user_id = $2 AND validated_at IS NULL \
               AND expires_at > clock_timestamp()")
    .bind(&token_hash)
    .bind(user_id.as_str())
    .execute(&pool)
    .await
    .unwrap();

  // Confirm — PUBLIC endpoint, no cookie: the token is the proof.
  let confirm = || app.clone().oneshot(post("/v1/auth/email/verification/confirm", json!({ "token": token }), None));
  let (first, retry) = tokio::join!(confirm(), confirm());
  assert_eq!(first.unwrap().status(), StatusCode::OK);
  assert_eq!(retry.unwrap().status(), StatusCode::OK);

  // Verified now, with the ORG-VISIBLE audit event.
  let resp = app.clone().oneshot(get("/v1/auth/me", Some(&cookie))).await.unwrap();
  assert_eq!(body_json(resp).await["user"]["email_verified"], true);
  let (event_count, org_visible): (i64, bool) = sqlx::query_as(
    "SELECT count(*), bool_and(is_org_visible) FROM user_audit_logs WHERE user_id = $1 AND event = 'email_verified'",
  )
  .bind(user_id.as_str())
  .fetch_one(&pool)
  .await
  .unwrap();
  assert_eq!(event_count, 1);
  assert!(org_visible, "email_verified must be visible at the org/account level");

  // Re-requesting while verified is a 400.
  let resp = app
    .clone()
    .oneshot(post_empty("/v1/auth/email/verification", Some(&cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn verification_rechecks_the_address_and_expiry_after_waiting() {
  use api_gateway::auth::service::request_email_verification;
  use db_queries::users::{find_user_by_id, lock_user_identity, update_email};

  let (app, pool) = app_and_pool().await;
  let (_, user_id) = signup(&app).await;
  let original = find_user_by_id(&pool, &user_id).await.unwrap().unwrap();
  let replacement = unique_email();

  for address_changes in [true, false] {
    let user = find_user_by_id(&pool, &user_id).await.unwrap().unwrap();
    let pending = request_email_verification(&pool, &user).await.unwrap();
    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    assert!(lock_user_identity(&mut held, &user_id).await.unwrap().is_some());
    let confirm = post("/v1/auth/email/verification/confirm", json!({ "token": pending.token }), None);
    let response = tokio::spawn(app.clone().oneshot(confirm));
    wait_for_identity_lock(&pool, blocker).await;

    if address_changes {
      // Leave the old proof otherwise valid to exercise the address check independently.
      update_email(&mut *held, &user_id, &replacement, &replacement, &replacement).await.unwrap();
    } else {
      // The token deadline follows confirmation's transaction start and precedes its claim.
      sqlx::query("UPDATE email_verifications SET expires_at = clock_timestamp() + interval '50 milliseconds' \
                   WHERE user_id = $1 AND email = $2")
        .bind(user_id.as_str()).bind(&replacement).execute(&mut *held).await.unwrap();
      sqlx::query("SELECT pg_sleep(0.1)").execute(&mut *held).await.unwrap();
    }
    held.commit().await.unwrap();
    let response = timeout(Duration::from_secs(5), response).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
  }

  assert!(matches!(request_email_verification(&pool, &original).await,
                   Err(api_gateway::error::ApiError::BadRequest(_))));
  let current = find_user_by_id(&pool, &user_id).await.unwrap().unwrap();
  assert_eq!(current.email, replacement);
  assert!(current.email_verified_at.is_none());
  let claimed: i64 = sqlx::query_scalar("SELECT count(*) FROM email_verifications WHERE user_id = $1 AND validated_at IS NOT NULL")
    .bind(user_id.as_str()).fetch_one(&pool).await.unwrap();
  assert_eq!(claimed, 0);
  let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM user_audit_logs WHERE user_id = $1 AND event = 'email_verified'")
    .bind(user_id.as_str()).fetch_one(&pool).await.unwrap();
  assert_eq!(audit, 0);
}

#[tokio::test]
async fn verification_hourly_budget_applies_after_an_address_change() {
  let (app, pool) = app_and_pool().await;
  let (cookie, user_id) = signup(&app).await;
  let request = |cookie: &str| app.clone().oneshot(post_empty("/v1/auth/email/verification", Some(cookie)));

  for _ in 0..5 {
    assert_eq!(request(&cookie).await.unwrap().status(), StatusCode::OK);
    sqlx::query("UPDATE email_verifications SET created_at = created_at - interval '61 seconds' WHERE user_id = $1")
      .bind(user_id.as_str()).execute(&pool).await.unwrap();
  }
  let changed = app.clone().oneshot(put("/v1/auth/email", json!({
    "new_email": unique_email(), "current_password": "hunter2hunter2",
  }), Some(&cookie))).await.unwrap();
  assert_eq!(changed.status(), StatusCode::OK);
  let limited = request(&cookie).await.unwrap();
  assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
  let retry: u32 = limited.headers()["Retry-After"].to_str().unwrap().parse().unwrap();
  assert!((61..=3_600).contains(&retry));

  let (unrelated, _) = signup(&app).await;
  assert_eq!(request(&unrelated).await.unwrap().status(), StatusCode::OK);
  sqlx::query("UPDATE email_verifications SET created_at = clock_timestamp() - interval '3601 seconds' \
     WHERE id = (SELECT id FROM email_verifications WHERE user_id = $1 ORDER BY created_at LIMIT 1)")
    .bind(user_id.as_str()).execute(&pool).await.unwrap();
  assert_eq!(request(&cookie).await.unwrap().status(), StatusCode::OK);
}
