use sqlx::PgExecutor;

use super::PasswordReset;

/// Look up a usable link before doing any password hashing. Claiming the link rechecks this state.
pub async fn find_live_password_reset<'e, E: PgExecutor<'e>>(
  exec: E,
  token_hash: &str,
) -> sqlx::Result<Option<PasswordReset>> {
  sqlx::query_as!(
    PasswordReset,
    r#"SELECT r.id AS "id: ids::PasswordResetId", r.user_id AS "user_id: ids::UserId",
              r.token_hash, r.created_at, r.expires_at, r.used_at
       FROM password_resets r JOIN users u ON u.id = r.user_id
       WHERE r.token_hash = $1 AND r.used_at IS NULL AND r.expires_at > clock_timestamp()
         AND r.identity_generation IS NOT NULL AND u.deleted_at IS NULL
         AND r.identity_generation = u.password_reset_generation"#,
    token_hash,
  )
  .fetch_optional(exec)
  .await
}
