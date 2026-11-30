use chrono::{DateTime, Utc};
use ids::UserId;
use sqlx::{Postgres, Transaction};

pub struct LockedUserIdentity {
  pub email: String,
  pub email_clean: String,
  pub email_original: String,
  pub email_verified_at: Option<DateTime<Utc>>,
  pub password_hash: Option<String>,
  pub session_version: i32,
  pub password_reset_generation: i64,
}

/// Hold the active identity without serializing requests from the same user.
pub async fn lock_session_version(
  tx: &mut Transaction<'_, Postgres>,
  id: &UserId,
) -> sqlx::Result<Option<i32>> {
  sqlx::query_scalar!(
    "SELECT session_version FROM users WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
    id.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await
}

/// Serialize changes to the user's identity. Acquire this before writing verification or
/// password-reset rows and hold the lock through the transaction commit.
pub async fn lock_user_identity(
  tx: &mut Transaction<'_, Postgres>,
  id: &UserId,
) -> sqlx::Result<Option<LockedUserIdentity>> {
  sqlx::query_as!(
    LockedUserIdentity,
    r#"SELECT email, email_clean, email_original, email_verified_at, password_hash,
              session_version, password_reset_generation
       FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE"#,
    id.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await
}
