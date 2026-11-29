use chrono::{DateTime, Utc};
use ids::{SessionId, UserId};
use sqlx::PgExecutor;

use crate::users::User;

pub struct AuthenticatedSession {
  pub user: User,
  pub expires_at: DateTime<Utc>,
  pub impersonating: bool,
}

/// Resolve the cookie's session and user from one database snapshot.
/// Check the returned expiry against the gateway clock after the read.
pub async fn find_authenticated_session<'e, E: PgExecutor<'e>>(
  exec: E,
  session_id: &SessionId,
  user_id: &UserId,
  session_version: i32,
) -> sqlx::Result<Option<AuthenticatedSession>> {
  let result = sqlx::query!(
    r#"SELECT u.id AS "user_id: UserId", u.email, u.email_clean, u.email_original,
              u.email_verified_at, u.password_hash, u.session_version, u.display_name,
              u.is_staff, u.created_at, s.expires_at,
              (s.impersonator_user_id IS NOT NULL) AS "impersonating!"
       FROM sessions s
       JOIN users u ON u.id = s.user_id
       WHERE s.id = $1 AND s.user_id = $2 AND s.revoked_at IS NULL
         AND u.session_version = $3 AND u.deleted_at IS NULL"#,
    session_id.as_str(),
    user_id.as_str(),
    session_version,
  )
  .fetch_optional(exec)
  .await?;
  Ok(result.map(|row| AuthenticatedSession {
    user: User {
      id: row.user_id,
      email: row.email,
      email_clean: row.email_clean,
      email_original: row.email_original,
      email_verified_at: row.email_verified_at,
      password_hash: row.password_hash,
      session_version: row.session_version,
      display_name: row.display_name,
      is_staff: row.is_staff,
      created_at: row.created_at,
    },
    expires_at: row.expires_at,
    impersonating: row.impersonating,
  }))
}
