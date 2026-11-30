use ids::GatewayBatchId;
use sqlx::PgExecutor;

use super::Batch;
use crate::gateway_requests::RequestScope;

pub struct BatchIntent<'a> {
    pub id: &'a GatewayBatchId,
    pub scope: RequestScope<'a>,
    pub actor: &'a str,
    pub key_digest: &'a str,
    pub intent_digest: &'a str,
    pub item_count: i16,
}

pub async fn begin_batch<'e>(
    exec: impl PgExecutor<'e>,
    input: BatchIntent<'_>,
) -> sqlx::Result<Batch> {
    sqlx::query_as!(
        Batch,
        r#"INSERT INTO gateway_inference_batches
               (id, account_id, project_id, client_ref, actor_id, key_digest, intent_digest, item_count)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
           ON CONFLICT (account_id, project_id, actor_id, key_digest)
               DO UPDATE SET id = gateway_inference_batches.id
           RETURNING id AS "id: GatewayBatchId", intent_digest, item_count, created_at, closed_at"#,
        input.id.as_str(), input.scope.account.as_str(), input.scope.project.as_str(),
        input.scope.client_ref, input.actor, input.key_digest, input.intent_digest, input.item_count,
    )
    .fetch_one(exec)
    .await
}
