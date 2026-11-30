use ids::{GatewayRequestId, WorkflowId, WorkflowRunId};
use sqlx::{Postgres, Transaction};

use super::{cancel_mock_attempts::cancel_mock_attempts, provider_runs::clear_canceled_provider_work, RequestScope};

pub async fn cancel_request(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<()> {
    let changed = sqlx::query(
        "UPDATE gateway_requests r SET canceled_at = clock_timestamp(), chat_submission_pending = false
         WHERE r.account_id = $1 AND r.project_id = $2 AND ($3::text IS NULL OR r.client_ref = $3) AND r.id = $4
           AND gateway_request_can_cancel(r)",
    )
    .bind(scope.account.as_str())
    .bind(scope.project.as_str())
    .bind(scope.client_ref)
    .bind(request.as_str())
    .execute(&mut **tx)
    .await?;
    if changed.rows_affected() == 1 {
        clear_canceled_work(tx, scope, request).await?;
    }
    Ok(())
}

/// A worker holds the parent run lock during admission, so this includes children
/// committed before the worker finished saving its checkpoint.
pub async fn cancel_workflow_children(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    workflow: &WorkflowId,
    run: &WorkflowRunId,
) -> sqlx::Result<()> {
    let canceled = sqlx::query_scalar!(
        r#"UPDATE gateway_requests r SET canceled_at = clock_timestamp(), chat_submission_pending = false
           WHERE r.account_id = $1 AND r.project_id = $2 AND r.actor_id = $3 AND r.app_ref = $4
             AND r.client_ref IS NOT DISTINCT FROM $5::text AND gateway_request_can_cancel(r)
           RETURNING r.id AS "id: GatewayRequestId""#,
        scope.account.as_str(), scope.project.as_str(), run.as_str(), workflow.as_str(), scope.client_ref,
    )
    .fetch_all(&mut **tx)
    .await?;
    for request in canceled {
        clear_canceled_work(tx, scope, &request).await?;
    }
    Ok(())
}

async fn clear_canceled_work(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<()> {
    cancel_mock_attempts(&mut **tx, scope, request).await?;
    clear_canceled_provider_work(&mut **tx, request).await
}
