use ids::{AccountId, UserId};
use sqlx::PgExecutor;

use super::AccountMember;

pub async fn find_membership<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
) -> sqlx::Result<Option<AccountMember>> {
  find(exec, account_id, user_id, false).await
}

/// Use for authorization. Raw membership remains available for identity and audit bookkeeping.
pub async fn find_active_membership<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
) -> sqlx::Result<Option<AccountMember>> {
  find(exec, account_id, user_id, true).await
}

async fn find<'e, E: PgExecutor<'e>>(
  exec: E,
  account_id: &AccountId,
  user_id: &UserId,
  active_only: bool,
) -> sqlx::Result<Option<AccountMember>> {
  sqlx::query_as!(
    AccountMember,
    r#"SELECT id AS "id: ids::AccountMemberId", account_id AS "account_id: AccountId",
              user_id AS "user_id: UserId", role AS "role: enums::MemberRole", created_at
       FROM account_members
       WHERE account_id = $1 AND user_id = $2
         AND (NOT $3 OR EXISTS (
           SELECT 1 FROM accounts a WHERE a.id = account_members.account_id
             AND a.status = 'active' AND a.deleted_at IS NULL
         ))"#,
    account_id.as_str(),
    user_id.as_str(),
    active_only,
  )
  .fetch_optional(exec)
  .await
}
