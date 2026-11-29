//! Email/password login and logout (auth.md §2).


use db_queries::{sessions, users, User};
use enums::SessionCreationType;
use ids::SessionId;

use crate::auth::email::canonicalize;
use crate::auth::password::verify_password;
use crate::auth::token::JwtKeys;
use crate::error::{ApiError, ApiResult};


#[allow(unused_imports)]
use super::*;

/// Email + password login (auth.md §2). Generic failure — never reveals whether the email
/// exists.
pub async fn login(
  pool: &db::PgPool,
  jwt: &JwtKeys,
  email: &str,
  password: &str,
  meta: &ReqMeta,
) -> ApiResult<AuthOutcome> {
  let email_canon = canonicalize(email);
  let user = users::find_user_by_email(pool, &email_canon).await?;

  let hash = user.as_ref().and_then(|user| user.password_hash.as_deref());
  let verified = verify_password(password, hash).await?;
  let invalid = || ApiError::Unauthorized("invalid email or password".into());
  let user = user.filter(|_| verified).ok_or_else(invalid)?;
  let mut tx = pool.begin().await?;
  let user = recheck_password_user(&mut tx, &user).await?.ok_or_else(invalid)?;
  let outcome = start_session(&mut tx, jwt, user, meta, SessionCreationType::Login).await?;
  tx.commit().await?;
  Ok(outcome)
}

/// Reuse the password proof only while the verified identity is current.
pub(crate) async fn recheck_password_user(
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  observed: &User,
) -> sqlx::Result<Option<User>> {
  let current = users::lock_user_for_sign_in(tx, &observed.id).await?;
  Ok(current.filter(|user| {
    user.email == observed.email
      && user.password_hash == observed.password_hash
      && user.session_version == observed.session_version
  }))
}

/// Log out — revoke the current session (auth.md §3, path 2).
pub async fn logout(pool: &db::PgPool, session_id: &SessionId) -> ApiResult<()> {
  sessions::revoke_session(pool, session_id).await?;
  Ok(())
}
