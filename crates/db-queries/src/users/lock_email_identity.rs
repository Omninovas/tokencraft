use chrono::{DateTime, Utc};
use ids::UserId;
use sqlx::{Postgres, Transaction};

pub struct EmailIdentity {
  pub email: String,
  pub email_clean: String,
  pub email_original: String,
  pub email_verified_at: Option<DateTime<Utc>>,
  pub password_hash: Option<String>,
}

/// Serialize address updates and verification operations on the live user row. Call this
/// before writing verification rows and hold the lock through the transaction commit.
pub async fn lock_email_identity(
  tx: &mut Transaction<'_, Postgres>,
  id: &UserId,
) -> sqlx::Result<Option<EmailIdentity>> {
  sqlx::query_as!(
    EmailIdentity,
    r#"SELECT email, email_clean, email_original, email_verified_at, password_hash
       FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE"#,
    id.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await
}
