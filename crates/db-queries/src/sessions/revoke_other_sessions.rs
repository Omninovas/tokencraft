use ids::{SessionId, UserId};
use sqlx::PgExecutor;

/// "Log out everywhere else": revoke all of the user's live sessions except `keep`. Used after a
/// password change (auth.md §3). Returns the number of sessions revoked.
pub async fn revoke_other_sessions<'e, E: PgExecutor<'e>>(
  exec: E,
  user_id: &UserId,
  keep: &SessionId,
) -> sqlx::Result<u64> {
  revoke_sessions(exec, user_id, Some(keep)).await
}

/// Revoke every session after password recovery when the user requests a global sign-out.
pub async fn revoke_all_sessions<'e, E: PgExecutor<'e>>(
  exec: E,
  user_id: &UserId,
) -> sqlx::Result<u64> {
  revoke_sessions(exec, user_id, None).await
}

async fn revoke_sessions<'e, E: PgExecutor<'e>>(
  exec: E,
  user_id: &UserId,
  keep: Option<&SessionId>,
) -> sqlx::Result<u64> {
  let result = sqlx::query!(
    r#"UPDATE sessions SET revoked_at = now()
       WHERE user_id = $1 AND ($2::text IS NULL OR id <> $2) AND revoked_at IS NULL"#,
    user_id.as_str(),
    keep.map(SessionId::as_str),
  )
  .execute(exec)
  .await?;
  Ok(result.rows_affected())
}
