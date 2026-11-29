use ids::UserId;
use sqlx::{Postgres, Transaction};

use super::User;

/// Hold the current identity through session creation. Other sign-ins can read
/// the same identity while password, email, and session-version changes wait.
pub async fn lock_user_for_sign_in(
  tx: &mut Transaction<'_, Postgres>,
  id: &UserId,
) -> sqlx::Result<Option<User>> {
  sqlx::query_as!(
    User,
    r#"SELECT id AS "id: UserId", email, email_clean, email_original, email_verified_at,
              password_hash, session_version, display_name, is_staff, created_at
       FROM users
       WHERE id = $1 AND deleted_at IS NULL
       FOR SHARE"#,
    id.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await
}
