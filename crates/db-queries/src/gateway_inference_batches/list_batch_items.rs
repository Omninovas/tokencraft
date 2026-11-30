use ids::{GatewayBatchId, GatewayRequestId};
use sqlx::PgExecutor;

use super::BatchItem;

pub async fn list_batch_items<'e>(
    exec: impl PgExecutor<'e>,
    id: &GatewayBatchId,
) -> sqlx::Result<Vec<BatchItem>> {
    sqlx::query_as!(
        BatchItem,
        r#"SELECT i.ordinal, i.request_id AS "request_id?: GatewayRequestId", i.error_code,
                  (CASE WHEN r.id IS NULL THEN NULL
                        WHEN r.uncertain_at IS NOT NULL THEN 'awaiting_reconciliation'
                        WHEN r.failed_at IS NOT NULL THEN 'failed'
                        WHEN r.canceled_at IS NOT NULL THEN 'canceled'
                        WHEN r.succeeded_at IS NOT NULL THEN 'succeeded'
                        WHEN r.dispatched_at IS NOT NULL THEN 'running'
                        ELSE 'queued' END) AS "status?"
           FROM gateway_inference_batch_items i
           JOIN gateway_inference_batches b ON b.id = i.batch_id
           LEFT JOIN gateway_requests r ON r.id = i.request_id
               AND r.project_id = b.project_id AND r.account_id = b.account_id
           WHERE b.id = $1
           ORDER BY i.ordinal"#,
        id.as_str(),
    )
    .fetch_all(exec)
    .await
}
