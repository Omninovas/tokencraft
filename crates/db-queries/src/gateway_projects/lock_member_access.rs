use ids::AccountMemberId;
use sqlx::{Postgres, Transaction};

use crate::gateway_requests::RequestScope;

pub struct MemberAccess {
    pub role: String,
    pub client_ref: Option<String>,
}

/// Apply the same default and organization-admin access rules as list_projects.
/// The caller already holds the account and membership rows.
pub async fn lock_member_access(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    membership: &AccountMemberId,
    admin: bool,
) -> sqlx::Result<Option<MemberAccess>> {
    let default = sqlx::query_scalar!(
        "SELECT is_default FROM gateway_projects WHERE account_id = $1 AND id = $2 FOR SHARE",
        scope.account.as_str(), scope.project.as_str(),
    )
    .fetch_optional(&mut **tx)
    .await?;
    let Some(default) = default else {
        return Ok(None);
    };
    if admin || default {
        let role = if admin { "admin" } else { "developer" };
        return Ok(Some(MemberAccess { role: role.into(), client_ref: None }));
    }
    sqlx::query_as!(
        MemberAccess,
        "SELECT role, client_ref FROM gateway_project_grants
         WHERE account_id = $1 AND project_id = $2 AND membership_id = $3 FOR SHARE",
        scope.account.as_str(), scope.project.as_str(), membership.as_str(),
    )
    .fetch_optional(&mut **tx)
    .await
}
