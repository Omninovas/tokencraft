use chrono::Utc;
use ids::{WorkflowAppId, WorkflowKeyId};
use sqlx::{Postgres, Transaction};

use super::Scope;

/// Hold the exact workflow credential through commit. The caller holds the active account.
pub async fn lock_credential(
    tx: &mut Transaction<'_, Postgres>,
    scope: Scope<'_>,
    app: &WorkflowAppId,
    key: &WorkflowKeyId,
) -> sqlx::Result<Option<Vec<String>>> {
    let credential = sqlx::query!(
        r#"SELECT k.expires_at, a.scopes
           FROM workflow_keys k JOIN workflow_apps a ON (a.account_id, a.project_id, a.workflow_id, a.id)
             = (k.account_id, k.project_id, k.workflow_id, k.app_id)
           WHERE k.account_id = $1 AND k.project_id = $2 AND k.workflow_id = $3 AND k.app_id = $4 AND k.id = $5
             AND k.revoked_at IS NULL
           FOR SHARE OF k, a"#,
        scope.account.as_str(),
        scope.project.as_str(),
        scope.workflow.as_str(),
        app.as_str(),
        key.as_str(),
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(credential.filter(|row| row.expires_at > Utc::now()).map(|row| row.scopes))
}
