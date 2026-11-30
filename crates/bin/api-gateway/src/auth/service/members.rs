//! Membership removal (auth.md §4 role rules).


use db_queries::{account_audit_logs, members, user_audit_logs};
use enums::{AuditEvent, MemberRole};
use ids::{AccountId, UserId};

use crate::authz::lock_account_role;
use crate::error::{ApiError, ApiResult};
use crate::middleware::AuthContext;


#[allow(unused_imports)]
use super::*;

/// Remove a member from an account (accounts.md §4, auth.md §4). For owners and admins:
///   - the target must currently be a member (404),
///   - nobody removes themselves (leave ≠ remove),
///   - the owner can never be removed,
///   - an admin can only remove `member`s — outranking removals need the owner.
/// Writes `member_removed` U+A audit rows in the removal transaction.
pub async fn remove_member(
  pool: &db::PgPool,
  auth: &AuthContext,
  account_id: &AccountId,
  target_user_id: &UserId,
  ip: Option<&str>,
) -> ApiResult<()> {
  let actor = &auth.user;
  let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
  auth.lock_live_identity(&mut tx).await?;
  let actor_role = lock_account_role(&mut tx, &actor.id, account_id, MemberRole::ADMINS).await?.role;
  if actor.id == *target_user_id {
    return Err(ApiError::BadRequest("you can't remove yourself from the organization".into()));
  }
  let unavailable = || ApiError::NotFound("that user is not a member of this organization".into());
  let target = members::find_membership(&mut *tx, account_id, target_user_id)
    .await?
    .ok_or_else(unavailable)?;
  if target.role == MemberRole::Owner {
    return Err(ApiError::BadRequest("the owner can't be removed".into()));
  }
  if actor_role != MemberRole::Owner && target.role != MemberRole::Member {
    return Err(ApiError::Forbidden("only the owner can remove an admin".into()));
  }

  // Keep the write conditional in case the membership is changed or replaced while it waits.
  if members::delete_membership_if_current(&mut *tx, &target).await? == 0 {
    return Err(ApiError::NotFound("that membership has changed or been removed".into()));
  }
  // This statement also sees grants committed while the membership deletion waited.
  db_queries::gateway_projects::delete_member_grants(&mut *tx, account_id, &target.id).await?;
  let data = crate::audit_data::AuditData { account_id: Some(account_id.clone()), role: Some(target.role), ..Default::default() }.value();
  user_audit_logs::create_user_audit_log(
    &mut *tx,
    user_audit_logs::NewUserAuditLog {
      user_id: target_user_id,
      actor_user_id: Some(&actor.id),
      event: AuditEvent::MemberRemoved,
      target_type: None,
      target_id: None,
      data: Some(data),
      ip,
    },
  )
  .await?;
  account_audit_logs::create_account_audit_log(
    &mut *tx,
    account_audit_logs::NewAccountAuditLog {
      account_id,
      actor_user_id: Some(&actor.id),
      user_id: Some(target_user_id),
      event: AuditEvent::MemberRemoved,
      target_type: None,
      target_id: None,
      data: Some(crate::audit_data::AuditData { role: Some(target.role), ..Default::default() }.value()),
      ip,
    },
  )
  .await?;
  tx.commit().await?;
  Ok(())
}

/* ── helpers ── */
