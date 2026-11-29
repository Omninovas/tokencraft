use chrono::Utc;
use ids::{SessionId, UserId};
use sqlx::{Postgres, Transaction};

/// Lock the session after locking its user. Compare expiry after any row-lock wait.
pub async fn lock_live_session(
  tx: &mut Transaction<'_, Postgres>,
  user_id: &UserId,
  session_id: &SessionId,
) -> sqlx::Result<bool> {
  let expires_at = sqlx::query_scalar!(
    r#"SELECT expires_at FROM sessions
       WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL
       FOR UPDATE"#,
    session_id.as_str(),
    user_id.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await?;
  Ok(expires_at.is_some_and(|expires_at| expires_at > Utc::now()))
}
