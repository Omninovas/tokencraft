//! Account business-name updates.


use db_queries::{account_audit_logs, accounts, Account};
use enums::{AuditEvent, MemberRole};
use ids::AccountId;

use crate::authz::lock_account_role;
use crate::error::{ApiError, ApiResult};
use crate::middleware::AuthContext;


#[allow(unused_imports)]
use super::*;

/// Set or clear the business display name. Owner/admin only;
/// `None` clears it, falling back to `placeholder_business_name` in clients. Writes
/// `business_name_changed` to the account audit log in the update's transaction.
pub async fn update_business_name(
  pool: &db::PgPool,
  account_id: &AccountId,
  auth: &AuthContext,
  business_name: Option<&str>,
  ip: Option<&str>,
) -> ApiResult<Account> {
  let mut tx = pool.begin().await?;
  auth.lock_live_identity(&mut tx).await?;
  let before = accounts::lock_business_name(&mut tx, account_id, &auth.user.id)
    .await?
    .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
  lock_account_role(&mut tx, &auth.user.id, account_id, MemberRole::ADMINS).await?;
  let account = accounts::set_business_name(&mut *tx, account_id, business_name)
    .await?
    .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
  account_audit_logs::create_account_audit_log(
    &mut *tx,
    account_audit_logs::NewAccountAuditLog {
      account_id,
      actor_user_id: Some(&auth.user.id),
      user_id: None,
      event: AuditEvent::BusinessNameChanged,
      target_type: None,
      target_id: None,
      data: Some(crate::audit_data::AuditData { from: before, to: account.business_name.clone(), ..Default::default() }.value()),
      ip,
    },
  )
  .await?;
  tx.commit().await?;
  Ok(account)
}
