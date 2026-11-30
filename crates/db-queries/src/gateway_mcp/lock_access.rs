use chrono::Utc;
use ids::{GatewayMcpGrantId, UserId};
use sqlx::{Postgres, Transaction};

use crate::gateway_requests::RequestScope;

/// Match the presented access credential, since refreshing it preserves the grant ID.
pub async fn lock_access(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    id: &GatewayMcpGrantId,
    user: &UserId,
    access_hash: &str,
    permission: &str,
) -> sqlx::Result<Option<Option<String>>> {
    let access = sqlx::query!(
        r#"SELECT g.access_expires_at AS "expires_at!", g.client_ref
           FROM gateway_mcp_grants g
           JOIN users u ON u.id = g.user_id AND u.session_version = g.session_version
           WHERE g.id = $1 AND g.access_hash = $2 AND g.user_id = $3 AND g.account_id = $4 AND g.project_id = $5
             AND g.access_expires_at IS NOT NULL AND g.revoked_at IS NULL AND u.deleted_at IS NULL
             AND $6 = ANY(g.scopes)
           FOR SHARE OF g, u"#,
        id.as_str(), access_hash, user.as_str(), scope.account.as_str(), scope.project.as_str(), permission,
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(access.filter(|row| row.expires_at > Utc::now()).map(|row| row.client_ref))
}
