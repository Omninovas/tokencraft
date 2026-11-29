use ids::UserId;
use sqlx::PgExecutor;

/// Mark the address bound to the token as verified while it is still the user's current address.
pub async fn mark_email_verified<'e, E: PgExecutor<'e>>(
  exec: E,
  user_id: &UserId,
  email: &str,
) -> sqlx::Result<u64> {
  let result = sqlx::query!(
    r#"UPDATE users SET email_verified_at = statement_timestamp(), updated_at = statement_timestamp()
       WHERE id = $1 AND email = $2 AND email_verified_at IS NULL AND deleted_at IS NULL"#,
    user_id.as_str(),
    email,
  )
  .execute(exec)
  .await?;
  Ok(result.rows_affected())
}
