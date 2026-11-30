//! Authorization helpers (auth.md §4). Roles gate account-scoped actions — always via
//! [`enums::MemberRole`], never bare strings.

use db_queries::{members, AccountMember};
use enums::MemberRole;
use ids::{AccountId, UserId};

use crate::error::{ApiError, ApiResult};
use crate::gateway_demo::scope_read;

pub(crate) async fn list_account_memberships(
  pool: &db::PgPool,
  user_id: &UserId,
) -> ApiResult<Vec<members::MembershipWithAccount>> {
  scope_read(pool, async |connection| {
    Ok(members::list_memberships_with_accounts(connection, user_id).await?)
  }).await
}

/// Require a live organization membership with one of the allowed roles.
/// An unavailable organization and a missing membership both return 404.
pub async fn require_account_role(
  pool: &db::PgPool,
  user_id: &UserId,
  account_id: &AccountId,
  allowed_roles: &[MemberRole],
) -> ApiResult<AccountMember> {
  scope_read(pool, async |connection| {
    require_account_role_on(connection, user_id, account_id, allowed_roles).await
  }).await
}

pub(crate) async fn require_account_role_on(
  connection: &mut sqlx::PgConnection,
  user_id: &UserId,
  account_id: &AccountId,
  allowed_roles: &[MemberRole],
) -> ApiResult<AccountMember> {
  check_role(members::find_active_membership(connection, account_id, user_id).await?, allowed_roles)
}

/// Require the current role while holding the membership and active account until commit.
pub(crate) async fn lock_account_role(
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  user_id: &UserId,
  account_id: &AccountId,
  allowed_roles: &[MemberRole],
) -> ApiResult<AccountMember> {
  check_role(members::lock_active_membership(tx, account_id, user_id).await?, allowed_roles)
}

fn check_role(membership: Option<AccountMember>, allowed_roles: &[MemberRole]) -> ApiResult<AccountMember> {
  let membership = membership.ok_or_else(|| ApiError::NotFound("account not found".into()))?;
  if allowed_roles.contains(&membership.role) {
    Ok(membership)
  } else {
    Err(ApiError::Forbidden(format!(
      "requires one of [{}]; you are '{}'",
      allowed_roles.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", "),
      membership.role
    )))
  }
}
