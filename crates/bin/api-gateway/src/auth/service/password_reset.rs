//! Forgot-password reset flow: token mint + consume (auth.md §3).

use chrono::Utc;

use db_queries::{
  password_resets, sessions, users,
};
use enums::AuditEvent;
use ids::UserId;

use crate::auth::email::canonicalize;
use crate::auth::password::hash_password;
use crate::error::{ApiError, ApiResult};
use super::link_issuance;


#[allow(unused_imports)]
use super::*;

/// A minted password reset ready to email. Returned by [`begin_password_reset`] only when the
/// address maps to a current user. The handler gives the same response body for either outcome.
pub struct PendingReset {
  pub user_id: UserId,
  pub to_email: String,
  /// Plaintext token for the emailed link (DB stores only its sha256).
  pub token: String,
}

/// Start a password reset (accounts.md §2, auth.md §3). Creates a single-use, ~1h token if the
/// email maps to a user; returns `None` otherwise (the caller responds the same either way).
pub async fn begin_password_reset(pool: &db::PgPool, email: &str) -> ApiResult<Option<PendingReset>> {
  let email_canon = canonicalize(email);
  let Some(user) = users::find_user_by_email(pool, &email_canon).await? else {
    return Ok(None);
  };
  let mut tx = pool.begin().await?;
  let Some(identity) = users::lock_user_identity(&mut tx, &user.id).await? else {
    return Ok(None);
  };
  if identity.email != email_canon || identity.password_hash != user.password_hash
    || (identity.password_hash.is_none() && identity.email_verified_at.is_none())
  {
    return Ok(None);
  }
  let recent = password_resets::list_recent_issues(
    &mut *tx, &user.id, identity.password_reset_generation, link_issuance::RECENT_ISSUE_LIMIT,
  ).await?;
  if link_issuance::retry_after(&recent).is_some() {
    return Ok(None);
  }
  let token = gen_token();
  let token_hash = sha256_hex(&token);
  let expires_at = Utc::now() + chrono::Duration::hours(1);
  password_resets::create_password_reset(
    &mut *tx, &user.id, identity.password_reset_generation, &token_hash, expires_at,
  ).await?;
  tx.commit().await?;
  Ok(Some(PendingReset { user_id: user.id, to_email: identity.email, token }))
}

/// Consume a password-reset token (accounts.md §2). Single-use + unexpired; sets the new password,
/// bumps `password_version` (record), writes `password_reset` audit, and — only if the user asked —
/// bumps `session_version` to end all existing sessions.
pub async fn consume_password_reset(
  pool: &db::PgPool,
  token: &str,
  new_password: &str,
  logout_others: bool,
  ip: Option<&str>,
) -> ApiResult<()> {
  let invalid = || ApiError::BadRequest("this reset link is invalid or has expired".into());
  if new_password.len() < MIN_PASSWORD_LEN {
    return Err(ApiError::BadRequest(format!("password must be at least {MIN_PASSWORD_LEN} characters")));
  }
  let token_hash = sha256_hex(token);
  let reset = password_resets::find_live_password_reset(pool, &token_hash)
    .await?
    .ok_or_else(invalid)?;

  let new_hash = hash_password(new_password).await?;
  let mut tx = pool.begin().await?;
  let identity = users::lock_user_identity(&mut tx, &reset.user_id).await?.ok_or_else(invalid)?;
  if identity.password_hash.is_none() && identity.email_verified_at.is_none() {
    return Err(invalid());
  }
  if !password_resets::mark_password_reset_used(&mut *tx, &reset.id).await? {
    return Err(invalid());
  }
  users::set_password_hash(&mut *tx, &reset.user_id, &new_hash).await?;
  write_user_event(&mut *tx, &reset.user_id, AuditEvent::PasswordReset, None, ip).await?;
  if logout_others {
    // No "current" session in an unauthenticated reset — bumping sv ends every existing session.
    users::bump_session_version(&mut *tx, &reset.user_id).await?;
    sessions::revoke_all_sessions(&mut *tx, &reset.user_id).await?;
  }
  tx.commit().await?;
  Ok(())
}
