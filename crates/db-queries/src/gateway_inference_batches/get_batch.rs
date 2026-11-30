use ids::GatewayBatchId;
use sqlx::PgExecutor;

use super::Batch;
use crate::gateway_requests::RequestScope;

pub async fn get_batch<'e>(
    exec: impl PgExecutor<'e>,
    scope: RequestScope<'_>,
    id: &GatewayBatchId,
) -> sqlx::Result<Option<Batch>> {
    sqlx::query_as!(
        Batch,
        r#"SELECT id AS "id: GatewayBatchId", intent_digest, item_count, created_at, closed_at
           FROM gateway_inference_batches
           WHERE id = $1 AND account_id = $2 AND project_id = $3
             AND ($4::text IS NULL OR client_ref = $4)"#,
        id.as_str(),
        scope.account.as_str(),
        scope.project.as_str(),
        scope.client_ref,
    )
    .fetch_optional(exec)
    .await
}
