use ids::{AccountId, UserId};
use sqlx::{Postgres, Transaction};

use super::AccountMember;

/// Hold the active account and membership through an authorized write.
pub async fn lock_active_membership(
  tx: &mut Transaction<'_, Postgres>,
  account_id: &AccountId,
  user_id: &UserId,
) -> sqlx::Result<Option<AccountMember>> {
  sqlx::query_as!(
    AccountMember,
    r#"SELECT m.id AS "id: ids::AccountMemberId", m.account_id AS "account_id: AccountId",
              m.user_id AS "user_id: UserId", m.role AS "role: enums::MemberRole", m.created_at
       FROM accounts a
       JOIN account_members m ON m.account_id = a.id
       WHERE a.id = $1 AND m.user_id = $2 AND a.status = 'active' AND a.deleted_at IS NULL
       FOR SHARE OF a, m"#,
    account_id.as_str(),
    user_id.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await
}
