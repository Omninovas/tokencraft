use ids::{SsoConnectionId, UserId};
use sqlx::PgExecutor;

/// Record use and confirm the same connection still belongs to this user.
pub async fn touch_sso_last_used<'e, E: PgExecutor<'e>>(
  exec: E,
  user_id: &UserId,
  id: &SsoConnectionId,
) -> sqlx::Result<bool> {
  let updated = sqlx::query!(
    r#"UPDATE user_sso_connections SET last_used_at = clock_timestamp()
       WHERE id = $1 AND user_id = $2"#,
    id.as_str(),
    user_id.as_str(),
  )
  .execute(exec)
  .await?;
  Ok(updated.rows_affected() == 1)
}
