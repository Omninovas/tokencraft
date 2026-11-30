use ids::{AccountId, UserId};
use sqlx::PgExecutor;

use super::AccountMember;

/// Remove a membership. The caller enforces the role rules and
/// writes the `member_removed` audit rows in the same transaction (audit_logs.md §3).
/// Returns rows affected (0 = wasn't a member).
pub async fn delete_membership<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
) -> sqlx::Result<u64> {
  delete(exec, account_id, user_id, None).await
}

/// Remove only the membership and role used to authorize removal.
pub async fn delete_membership_if_current<'e, E: PgExecutor<'e>>(
  exec: E,
  expected: &AccountMember,
) -> sqlx::Result<u64> {
  delete(exec, &expected.account_id, &expected.user_id, Some(expected)).await
}

async fn delete<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
  expected: Option<&AccountMember>,
) -> sqlx::Result<u64> {
  let removed = sqlx::query!(
    "DELETE FROM account_members
     WHERE account_id = $1 AND user_id = $2
       AND ($3::text IS NULL OR (id = $3 AND role = $4))",
    account_id.as_str(),
    user_id.as_str(),
    expected.map(|member| member.id.as_str()),
    expected.map(|member| member.role.as_str()),
  )
  .execute(exec)
  .await?;
  Ok(removed.rows_affected())
}
