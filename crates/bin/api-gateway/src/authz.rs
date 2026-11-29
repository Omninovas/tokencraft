//! Authorization helpers (auth.md §4). Roles gate account-scoped actions — always via
//! [`enums::MemberRole`], never bare strings.

use db_queries::{members, AccountMember};
use enums::MemberRole;
use ids::{AccountId, UserId};

use crate::error::{ApiError, ApiResult};

/// Require a live organization membership with one of the allowed roles.
/// An unavailable organization and a missing membership both return 404.
pub async fn require_account_role(
  pool: &db::PgPool,
  user_id: &UserId,
  account_id: &AccountId,
  allowed_roles: &[MemberRole],
) -> ApiResult<AccountMember> {
  let membership = members::find_active_membership(pool, account_id, user_id)
    .await?
    .ok_or_else(|| ApiError::NotFound("account not found".into()))?;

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
