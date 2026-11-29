use ids::PasswordResetId;
use sqlx::PgExecutor;

/// Consume a link for the current identity. The caller holds the user row lock through the
/// password update so another identity change cannot occur between claim and use.
pub async fn mark_password_reset_used<'e, E: PgExecutor<'e>>(
  exec: E,
  id: &PasswordResetId,
) -> sqlx::Result<bool> {
  let result = sqlx::query!(
    r#"UPDATE password_resets r SET used_at = clock_timestamp()
       FROM users u WHERE r.id = $1 AND r.used_at IS NULL AND r.expires_at > clock_timestamp()
         AND u.id = r.user_id AND u.deleted_at IS NULL AND r.identity_generation = u.password_reset_generation"#,
    id.as_str(),
  )
  .execute(exec)
  .await?;
  Ok(result.rows_affected() > 0)
}
