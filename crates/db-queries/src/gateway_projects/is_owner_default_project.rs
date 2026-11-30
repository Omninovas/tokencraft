use ids::{AccountId, GatewayProjectId, UserId};
use sqlx::PgExecutor;

/// Shared accounts can disconnect a previously saved key, while new usage requires sole ownership.
pub async fn is_owner_default_project<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
    project: &GatewayProjectId,
    user: &UserId,
    require_personal: bool,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
            SELECT 1 FROM account_members m
            JOIN accounts a ON a.id = m.account_id AND a.status = 'active' AND a.deleted_at IS NULL
            JOIN gateway_projects p ON p.account_id = m.account_id AND p.id = $2 AND p.is_default
            WHERE m.account_id = $1 AND m.user_id = $3 AND m.role = 'owner'
              AND (NOT $4 OR NOT EXISTS (
                  SELECT 1 FROM account_members other
                  WHERE other.account_id = m.account_id AND other.user_id <> m.user_id
              ))
        ) AS "eligible!""#,
        account.as_str(),
        project.as_str(),
        user.as_str(),
        require_personal,
    )
    .fetch_one(exec)
    .await
}
