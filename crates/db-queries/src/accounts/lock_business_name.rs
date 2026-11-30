use ids::{AccountId, UserId};
use sqlx::{Postgres, Transaction};

/// Lock the active organization before reading the prior value for its audit event.
pub async fn lock_business_name(
  tx: &mut Transaction<'_, Postgres>,
  account_id: &AccountId,
  actor: &UserId,
) -> sqlx::Result<Option<Option<String>>> {
  sqlx::query_scalar!(
    r#"SELECT a.business_name FROM accounts a
       WHERE a.id = $1 AND a.status = 'active' AND a.deleted_at IS NULL
         AND EXISTS (SELECT 1 FROM account_members m WHERE m.account_id = a.id AND m.user_id = $2)
       FOR NO KEY UPDATE OF a"#,
    account_id.as_str(),
    actor.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await
}
