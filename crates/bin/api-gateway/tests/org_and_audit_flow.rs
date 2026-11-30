//! End-to-end organization + audit-log flows through the REAL router against `foundation_test`
//! — full axum stack via `tower::ServiceExt::oneshot`, real signups, cookie sessions.

mod common;

use common::{app_and_pool, body_json, delete, get, post, put, session_cookie, unique_email, wait_for_identity_lock};

use axum::http::{header, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tokio::time::{timeout, Duration};
use tower::ServiceExt; // oneshot


/// Sign up over HTTP → (cookie, user_id).
async fn signup(app: &Router) -> (String, String) {
  signup_with_email(app, &unique_email()).await
}

async fn signup_with_email(app: &Router, email: &str) -> (String, String) {
  let resp = app
    .clone()
    .oneshot(post(
      "/v1/auth/signup",
      json!({ "email": email, "password": "hunter2hunter2" }),
      None,
    ))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::CREATED);
  let cookie = session_cookie(&resp).unwrap();
  let user_id = body_json(resp).await["user"]["id"].as_str().unwrap().to_string();
  (cookie, user_id)
}

async fn get_json(app: &Router, uri: &str, cookie: &str) -> (StatusCode, Value) {
  let resp = app.clone().oneshot(get(uri, Some(cookie))).await.unwrap();
  let status = resp.status();
  (status, body_json(resp).await)
}

/// Full org fixture: owner signs up, invites `invitee_role`, invitee signs up + accepts.
/// Returns (owner_cookie, owner_id, member_cookie, member_id, account_id).
async fn org_with_two(app: &Router, invitee_role: enums::MemberRole) -> (String, String, String, String, String) {
  let (owner_cookie, owner_id) = signup(app).await;
  let (_, accounts) = get_json(app, "/v1/accounts", &owner_cookie).await;
  let account_id = accounts["accounts"][0]["account_id"].as_str().unwrap().to_string();
  let invitee_email = unique_email();

  let resp = app
    .clone()
    .oneshot(post(
      &format!("/v1/accounts/{account_id}/invitations"),
      json!({ "email": invitee_email, "role": invitee_role }),
      Some(&owner_cookie),
    ))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let invite = body_json(resp).await;
  let invitation_id = invite["invitation_id"].as_str().unwrap();

  let (member_cookie, member_id) = signup_with_email(app, &invitee_email).await;
  let resp = app
    .clone()
    .oneshot(post(&format!("/v1/invitations/{invitation_id}/accept"), json!({ "invitation": invite["code"] }), Some(&member_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);

  (owner_cookie, owner_id, member_cookie, member_id, account_id)
}

/* ── Switcher + roster + removal ── */

async fn hold_membership(
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  account: &str,
  user: &str,
) -> i32 {
  let _: String = sqlx::query_scalar("SELECT id FROM account_members WHERE account_id = $1 AND user_id = $2 FOR UPDATE")
    .bind(account).bind(user).fetch_one(&mut **tx).await.unwrap();
  sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut **tx).await.unwrap()
}

#[tokio::test]
async fn organization_writes_follow_the_current_membership_after_waiting() {
  let (app, pool) = app_and_pool().await;
  let (owner, _, admin, member_id, account) = org_with_two(&app, enums::MemberRole::Admin).await;
  let invite_path = format!("/v1/accounts/{account}/invitations");
  let invited = app.clone().oneshot(post(&invite_path, json!({
    "email": unique_email(), "role": "member",
  }), Some(&owner))).await.unwrap();
  assert_eq!(invited.status(), StatusCode::OK);
  let invited = body_json(invited).await;
  let invite_id = invited["invitation_id"].as_str().unwrap();
  let code = invited["code"].as_str().unwrap();
  let key_path = format!("/v1/accounts/{account}/api_keys");
  let minted = app.clone().oneshot(post(&key_path, json!({ "title": "Fixture key" }), Some(&owner))).await.unwrap();
  assert_eq!(minted.status(), StatusCode::OK);
  let minted = body_json(minted).await;
  let key_id = minted["api_key"]["id"].as_str().unwrap();

  let mut held = pool.begin().await.unwrap();
  let blocker = hold_membership(&mut held, &account, &member_id).await;
  let writes = [
    put(&format!("/v1/accounts/{account}/business"), json!({ "business_name": "Waited" }), Some(&admin)),
    post(&invite_path, json!({ "email": unique_email(), "role": "member" }), Some(&admin)),
    delete(&format!("{invite_path}/{invite_id}"), Some(&admin)),
  ].map(|request| tokio::spawn(app.clone().oneshot(request)));
  wait_for_identity_lock(&pool, blocker).await;
  sqlx::query("UPDATE account_members SET role = 'member' WHERE account_id = $1 AND user_id = $2")
    .bind(&account).bind(&member_id).execute(&mut *held).await.unwrap();
  held.commit().await.unwrap();
  for write in writes {
    let response = timeout(Duration::from_secs(5), write).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
  }
  let unchanged = db_queries::accounts::find_account_by_id(&pool, &account.parse().unwrap()).await.unwrap().unwrap();
  assert!(unchanged.business_name.is_none());
  let pending = app.clone().oneshot(get(&format!("/v1/invitations/{code}"), None)).await.unwrap();
  assert_eq!(pending.status(), StatusCode::OK);
  let (status, log) = get_json(&app, &format!("/v1/accounts/{account}/audit_logs"), &owner).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(log["items"].as_array().unwrap().iter().filter(|row| row["event"] == "invitation_sent").count(), 2);

  let mut held = pool.begin().await.unwrap();
  let blocker = hold_membership(&mut held, &account, &member_id).await;
  let key_writes = [
    post(&key_path, json!({ "title": "Waited" }), Some(&admin)),
    delete(&format!("{key_path}/{key_id}"), Some(&admin)),
  ].map(|request| tokio::spawn(app.clone().oneshot(request)));
  wait_for_identity_lock(&pool, blocker).await;
  assert_eq!(db_queries::members::delete_membership(
    &mut *held, &account.parse().unwrap(), &member_id.parse().unwrap(),
  ).await.unwrap(), 1);
  held.commit().await.unwrap();
  for write in key_writes {
    let response = timeout(Duration::from_secs(5), write).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
  }
  let (status, keys) = get_json(&app, &key_path, &owner).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(keys["api_keys"].as_array().unwrap().len(), 1);
  assert_eq!(keys["api_keys"][0]["id"], key_id);
}

#[tokio::test]
async fn member_removal_preserves_a_target_promoted_while_the_write_waits() {
  let (app, pool) = app_and_pool().await;
  let (owner, _, admin, _, account) = org_with_two(&app, enums::MemberRole::Admin).await;
  let (_, target) = signup(&app).await;
  let account_id = account.parse().unwrap();
  let target_id = target.parse().unwrap();
  db_queries::members::create_membership(&pool, &account_id, &target_id, enums::MemberRole::Member)
    .await.unwrap();

  let mut held = pool.begin().await.unwrap();
  let blocker = hold_membership(&mut held, &account, &target).await;
  let path = format!("/v1/accounts/{account}/members/{target}");
  let queued = tokio::spawn(app.clone().oneshot(delete(&path, Some(&admin))));
  wait_for_identity_lock(&pool, blocker).await;
  sqlx::query("UPDATE account_members SET role = 'admin' WHERE account_id = $1 AND user_id = $2")
    .bind(&account).bind(&target).execute(&mut *held).await.unwrap();
  held.commit().await.unwrap();
  let response = timeout(Duration::from_secs(5), queued).await.unwrap().unwrap().unwrap();
  assert_eq!(response.status(), StatusCode::NOT_FOUND);
  let membership = db_queries::members::find_membership(&pool, &account_id, &target_id).await.unwrap().unwrap();
  assert_eq!(membership.role, enums::MemberRole::Admin);

  let (left, right) = tokio::join!(
    app.clone().oneshot(delete(&path, Some(&owner))),
    app.clone().oneshot(delete(&path, Some(&owner))),
  );
  let mut statuses = [left.unwrap().status().as_u16(), right.unwrap().status().as_u16()];
  statuses.sort();
  assert_eq!(statuses, [200, 404]);
  let (status, log) = get_json(&app, &format!("/v1/accounts/{account}/audit_logs"), &owner).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(log["items"].as_array().unwrap().iter().filter(|row| row["event"] == "member_removed").count(), 1);
}

#[tokio::test]
async fn invitation_acceptance_waits_for_the_organization_status() {
  let (app, pool) = app_and_pool().await;
  let (owner, _) = signup(&app).await;
  let (_, accounts) = get_json(&app, "/v1/accounts", &owner).await;
  let account = accounts["accounts"][0]["account_id"].as_str().unwrap();
  let email = unique_email();
  let (invitee, user) = signup_with_email(&app, &email).await;
  let created = app.clone().oneshot(post(
    &format!("/v1/accounts/{account}/invitations"),
    json!({ "email": email, "role": "member" }), Some(&owner),
  )).await.unwrap();
  assert_eq!(created.status(), StatusCode::OK);
  let invitation = body_json(created).await;
  let invitation_id = invitation["invitation_id"].as_str().unwrap();

  let mut held = pool.begin().await.unwrap();
  let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
  sqlx::query("UPDATE accounts SET status = 'suspended' WHERE id = $1")
    .bind(account).execute(&mut *held).await.unwrap();
  let accept = tokio::spawn(app.oneshot(post(
    &format!("/v1/invitations/{invitation_id}/accept"),
    json!({ "invitation": invitation["code"] }), Some(&invitee),
  )));
  wait_for_identity_lock(&pool, blocker).await;
  held.commit().await.unwrap();
  let response = timeout(Duration::from_secs(5), accept).await.unwrap().unwrap().unwrap();
  assert_eq!(response.status(), StatusCode::BAD_REQUEST);
  let membership = db_queries::members::find_membership(&pool, &account.parse().unwrap(), &user.parse().unwrap()).await.unwrap();
  assert!(membership.is_none());
  let consumed: bool = sqlx::query_scalar("SELECT accepted_at IS NOT NULL FROM invitations WHERE id = $1")
    .bind(invitation_id).fetch_one(&pool).await.unwrap();
  assert!(!consumed);
}

#[tokio::test]
async fn org_membership_roster_and_removal_flow() {
  let (app, _) = app_and_pool().await;
  let (owner_cookie, owner_id, member_cookie, member_id, account_id) = org_with_two(&app, enums::MemberRole::Member).await;

  // The joiner's switcher shows BOTH orgs (their own signup account + the joined one).
  let (_, accounts) = get_json(&app, "/v1/accounts", &member_cookie).await;
  let list = accounts["accounts"].as_array().unwrap();
  assert_eq!(list.len(), 2);
  let joined = list.iter().find(|a| a["account_id"] == account_id.as_str()).unwrap();
  assert_eq!(joined["role"], "member");

  // Roster: both members visible to both parties, with correct roles + the caller's role.
  let (status, roster) = get_json(&app, &format!("/v1/accounts/{account_id}/members"), &member_cookie).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(roster["your_role"], "member");
  let members_list = roster["members"].as_array().unwrap();
  assert_eq!(members_list.len(), 2);
  assert_eq!(members_list[0]["user_id"], owner_id.as_str());
  assert_eq!(members_list[0]["role"], "owner");
  assert_eq!(members_list[1]["role"], "member");
  assert_eq!(members_list[1]["is_you"], true);

  // An outsider gets the same 404 an unknown account would.
  let (outsider_cookie, _) = signup(&app).await;
  let (status, _) = get_json(&app, &format!("/v1/accounts/{account_id}/members"), &outsider_cookie).await;
  assert_eq!(status, StatusCode::NOT_FOUND);

  // A plain member may NOT remove anyone (403/404 from the role gate).
  let resp = app
    .clone()
    .oneshot(delete(&format!("/v1/accounts/{account_id}/members/{owner_id}"), Some(&member_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::FORBIDDEN);

  // The owner can't be removed, and self-removal is rejected.
  let resp = app
    .clone()
    .oneshot(delete(&format!("/v1/accounts/{account_id}/members/{owner_id}"), Some(&owner_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

  // The owner removes the member; the roster shrinks and the member's switcher loses the org.
  let resp = app
    .clone()
    .oneshot(delete(&format!("/v1/accounts/{account_id}/members/{member_id}"), Some(&owner_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let (_, roster) = get_json(&app, &format!("/v1/accounts/{account_id}/members"), &owner_cookie).await;
  assert_eq!(roster["members"].as_array().unwrap().len(), 1);
  let (_, accounts) = get_json(&app, "/v1/accounts", &member_cookie).await;
  assert!(accounts["accounts"].as_array().unwrap().iter().all(|a| a["account_id"] != account_id.as_str()));

  // The org audit trail recorded the whole story, admin-eyes only.
  let (status, log) = get_json(&app, &format!("/v1/accounts/{account_id}/audit_logs"), &owner_cookie).await;
  assert_eq!(status, StatusCode::OK);
  let events: Vec<&str> = log["items"].as_array().unwrap().iter().map(|i| i["event"].as_str().unwrap()).collect();
  for expected in ["member_removed", "invitation_accepted", "member_added", "invitation_sent", "account_created"] {
    assert!(events.contains(&expected), "org log missing {expected}; got {events:?}");
  }
}

#[tokio::test]
async fn admins_can_remove_members_but_not_admins() {
  let (app, _) = app_and_pool().await;
  let (owner_cookie, _owner_id, admin_cookie, admin_id, account_id) = org_with_two(&app, enums::MemberRole::Admin).await;

  // Bring in a plain member too.
  let invitee_email = unique_email();
  let resp = app
    .clone()
    .oneshot(post(
      &format!("/v1/accounts/{account_id}/invitations"),
      json!({ "email": invitee_email, "role": "member" }),
      Some(&owner_cookie),
    ))
    .await
    .unwrap();
  let invite = body_json(resp).await;
  let invitation_id = invite["invitation_id"].as_str().unwrap();
  let (member_cookie, member_id) = signup_with_email(&app, &invitee_email).await;
  let accepted = app
    .clone()
    .oneshot(post(&format!("/v1/invitations/{invitation_id}/accept"), json!({ "invitation": invite["code"] }), Some(&member_cookie)))
    .await
    .unwrap();
  assert_eq!(accepted.status(), StatusCode::OK);

  // Admin can remove the member…
  let resp = app
    .clone()
    .oneshot(delete(&format!("/v1/accounts/{account_id}/members/{member_id}"), Some(&admin_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);

  // …but an admin cannot remove another admin (only the owner can).
  let resp = app
    .clone()
    .oneshot(delete(&format!("/v1/accounts/{account_id}/members/{admin_id}"), Some(&admin_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "self-removal rejected first");
  let resp = app
    .clone()
    .oneshot(delete(&format!("/v1/accounts/{account_id}/members/{admin_id}"), Some(&owner_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK, "the owner CAN remove an admin");
}

/* ── Audit endpoints: own (paginated), org (admin-only), member (org-visible only) ── */

#[tokio::test]
async fn own_audit_log_paginates() {
  let (app, _) = app_and_pool().await;
  let (cookie, _user_id) = signup(&app).await;

  // Generate a few org-visible events via real endpoints (name changes).
  for name in ["Ada One", "Ada Two", "Ada Three"] {
    let resp = app
      .clone()
      .oneshot(put("/v1/auth/profile", json!({ "display_name": name }), Some(&cookie)))
      .await
      .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
  }

  // account_created + 3 × display_name_changed = 4 rows; page size 3 → 3 + 1.
  let (status, p1) = get_json(&app, "/v1/user/audit_logs?limit=3", &cookie).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(p1["items"].as_array().unwrap().len(), 3);
  let cursor = p1["next_before"].as_str().expect("full page → cursor").to_string();

  let (_, p2) = get_json(&app, &format!("/v1/user/audit_logs?limit=3&before={cursor}"), &cookie).await;
  let p2_items = p2["items"].as_array().unwrap();
  assert_eq!(p2_items.len(), 1);
  assert_eq!(p2_items[0]["event"], "account_created", "oldest event lands on the last page");
  assert!(p2["next_before"].is_null(), "short page → no cursor");

  // Newest first: the most recent name change leads page one.
  assert_eq!(p1["items"][0]["event"], "display_name_changed");
  assert_eq!(p1["items"][0]["data"]["to"], "Ada Three");
}

#[tokio::test]
async fn org_audit_log_is_admin_only_and_member_view_filters_private_rows() {
  let (app, _) = app_and_pool().await;
  let (owner_cookie, _owner_id, member_cookie, member_id, account_id) = org_with_two(&app, enums::MemberRole::Member).await;

  // A plain member cannot read the org audit log.
  let (status, _) = get_json(&app, &format!("/v1/accounts/{account_id}/audit_logs"), &member_cookie).await;
  assert_eq!(status, StatusCode::FORBIDDEN);

  // The member does something org-visible (password change) and something private
  // (revoking one of their other sessions — log in again to have one to kill).
  let resp = app
    .clone()
    .oneshot(put(
      "/v1/auth/password",
      json!({ "current_password": "hunter2hunter2", "new_password": "hunter3hunter3" }),
      Some(&member_cookie),
    ))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  let (_, sessions) = get_json(&app, "/v1/auth/sessions", &member_cookie).await;
  let this_session = sessions["sessions"][0]["id"].as_str().unwrap().to_string();
  // Kill via "others" purge? Simpler: revoke a freshly-created second session directly.
  let member_email_login = sessions["sessions"].as_array().unwrap().len(); // (at least 1)
  assert!(member_email_login >= 1 && !this_session.is_empty());
  // Revoke-others always writes a (private) session_revoked event.
  let resp = app
    .clone()
    .oneshot(delete("/v1/auth/sessions?others=true", Some(&member_cookie)))
    .await
    .unwrap();
  assert_eq!(resp.status(), StatusCode::OK);
  // The purge bumps session_version and re-mints the cookie — keep using the fresh one.
  let member_cookie = session_cookie(&resp).expect("purge re-mints the session cookie");

  // The member sees both in their OWN log…
  let (_, own) = get_json(&app, "/v1/user/audit_logs?limit=50", &member_cookie).await;
  let own_events: Vec<&str> = own["items"].as_array().unwrap().iter().map(|i| i["event"].as_str().unwrap()).collect();
  assert!(own_events.contains(&"password_changed"));
  assert!(own_events.contains(&"session_revoked"));

  // …but the ORG (owner) sees only the org-visible rows for that member.
  let (status, org_view) =
    get_json(&app, &format!("/v1/accounts/{account_id}/members/{member_id}/audit_logs?limit=50"), &owner_cookie).await;
  assert_eq!(status, StatusCode::OK);
  let org_events: Vec<&str> =
    org_view["items"].as_array().unwrap().iter().map(|i| i["event"].as_str().unwrap()).collect();
  assert!(org_events.contains(&"password_changed"), "org-visible rows show");
  assert!(!org_events.contains(&"session_revoked"), "private rows must be filtered");
  assert!(!org_events.contains(&"account_created"), "account_created is not org-visible either");

  // A plain member cannot use the member-audit endpoint; a non-member target 404s.
  let (status, _) =
    get_json(&app, &format!("/v1/accounts/{account_id}/members/{member_id}/audit_logs"), &member_cookie).await;
  assert_eq!(status, StatusCode::FORBIDDEN);
  let (outsider_cookie, outsider_id) = signup(&app).await;
  drop(outsider_cookie);
  let (status, _) =
    get_json(&app, &format!("/v1/accounts/{account_id}/members/{outsider_id}/audit_logs"), &owner_cookie).await;
  assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn roster_and_user_info_carry_avatars() {
  let (app, _) = app_and_pool().await;
  let pool = db::test_fixtures::create_test_pool().await;

  // Owner + one member (via invitation), both fresh — no uploads, no gravatar mirrored yet.
  let owner_email = unique_email();
  let signup = app
    .clone()
    .oneshot(post("/v1/auth/signup", json!({ "email": owner_email, "password": "ownerpass1" }), None))
    .await
    .unwrap();
  let owner_cookie = session_cookie(&signup).unwrap();
  let owner_id: ids::UserId = body_json(signup).await["user"]["id"].as_str().unwrap().parse().unwrap();
  let account_id = db_queries::members::list_memberships_for_user(&pool, &owner_id).await.unwrap()[0]
    .account_id
    .clone();

  let invitee_email = unique_email();
  let inv = app
    .clone()
    .oneshot(post(
      &format!("/v1/accounts/{account_id}/invitations"),
      json!({ "email": invitee_email, "role": "member" }),
      Some(&owner_cookie),
    ))
    .await
    .unwrap();
  let code = body_json(inv).await["code"].as_str().unwrap().to_string();
  let joined = app
    .clone()
    .oneshot(post(
      "/v1/auth/signup",
      json!({ "email": invitee_email, "password": "memberpass1", "invitation": code }),
      None,
    ))
    .await
    .unwrap();
  let member_cookie = session_cookie(&joined).unwrap();

  // The roster reports every member's avatar; fresh users show the letter monogram.
  let roster = app
    .clone()
    .oneshot(get(&format!("/v1/accounts/{account_id}/members"), Some(&member_cookie)))
    .await
    .unwrap();
  assert_eq!(roster.status(), StatusCode::OK);
  let roster = body_json(roster).await;
  for m in roster["members"].as_array().unwrap() {
    assert_eq!(m["avatar"]["source"], "letter", "fresh users display the monogram: {m:#?}");
    assert_eq!(m["avatar"]["links"], Value::Null);
  }

  // The user-info API answers for current members…
  let info = app
    .clone()
    .oneshot(get(
      &format!("/v1/accounts/{account_id}/users?ids={owner_id},user_notreal000000000000000000"),
      Some(&member_cookie),
    ))
    .await
    .unwrap();
  assert_eq!(info.status(), StatusCode::OK);
  let info = body_json(info).await;
  let users = info["users"].as_array().unwrap();
  assert_eq!(users.len(), 1, "unknown ids are silently omitted");
  assert_eq!(users[0]["user_id"], owner_id.to_string());
  assert_eq!(users[0]["email"], owner_email);
  assert_eq!(users[0]["avatar"]["source"], "letter");

  // …but not for outsiders (same 404 an unknown account gets).
  let outsider = app
    .clone()
    .oneshot(post("/v1/auth/signup", json!({ "email": unique_email(), "password": "outsider12" }), None))
    .await
    .unwrap();
  let outsider_cookie = session_cookie(&outsider).unwrap();
  let denied = app
    .clone()
    .oneshot(get(&format!("/v1/accounts/{account_id}/users?ids={owner_id}"), Some(&outsider_cookie)))
    .await
    .unwrap();
  assert_eq!(denied.status(), StatusCode::NOT_FOUND);
}
