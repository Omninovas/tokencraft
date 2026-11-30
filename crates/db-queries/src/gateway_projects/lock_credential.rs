use chrono::Utc;
use ids::{GatewayPrincipalId, GatewayProjectKeyId};
use sqlx::{Postgres, Transaction};

use crate::gateway_requests::RequestScope;

/// Hold the exact key and principal through a write or receipt replay after checking their current scope.
pub async fn lock_credential(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    key: &GatewayProjectKeyId,
    principal: &GatewayPrincipalId,
    permission: &str,
) -> sqlx::Result<bool> {
    let expires_at = sqlx::query_scalar!(
        r#"SELECT k.expires_at
           FROM gateway_project_keys k JOIN gateway_service_principals p
             ON (p.account_id, p.project_id, p.id) = (k.account_id, k.project_id, k.principal_id)
           WHERE k.id = $1 AND k.account_id = $2 AND k.project_id = $3 AND k.principal_id = $4
             AND k.revoked_at IS NULL AND p.revoked_at IS NULL
             AND $6 = ANY(p.scopes) AND p.client_ref IS NOT DISTINCT FROM $5
           FOR SHARE OF k, p"#,
        key.as_str(),
        scope.account.as_str(),
        scope.project.as_str(),
        principal.as_str(),
        scope.client_ref,
        permission,
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(expires_at.is_some_and(|deadline| deadline > Utc::now()))
}
