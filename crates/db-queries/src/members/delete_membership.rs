use enums::MemberRole;
use ids::{AccountId, UserId};
use sqlx::PgExecutor;

/// Remove a membership. The caller enforces the role rules (owner can't be removed, etc.) and
/// writes the `member_removed` audit rows in the same transaction (audit_logs.md §3).
/// Returns rows affected (0 = wasn't a member).
pub async fn delete_membership<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
) -> sqlx::Result<u64> {
  delete(exec, account_id, user_id, None).await
}

/// Remove a membership only if it still has the role used to authorize removal.
pub async fn delete_membership_with_role<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
  role: MemberRole,
) -> sqlx::Result<u64> {
  delete(exec, account_id, user_id, Some(role)).await
}

async fn delete<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
  role: Option<MemberRole>,
) -> sqlx::Result<u64> {
  let result = sqlx::query!(
    r#"DELETE FROM account_members
       WHERE account_id = $1 AND user_id = $2 AND ($3::text IS NULL OR role = $3)"#,
    account_id.as_str(),
    user_id.as_str(),
    role.map(|role| role.as_str()),
  )
  .execute(exec)
  .await?;
  Ok(result.rows_affected())
}
