use ids::{GatewayBatchId, GatewayRequestId};
use sqlx::PgExecutor;

pub async fn record_batch_item<'e>(
    exec: impl PgExecutor<'e>,
    id: &GatewayBatchId,
    driver: &GatewayBatchId,
    ordinal: i16,
    request: Option<&GatewayRequestId>,
    error_code: Option<&str>,
) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        r#"WITH owned AS (
               SELECT id FROM gateway_inference_batches
               WHERE id = $1 AND driver_id = $2 AND driver_until > now() AND $3 < item_count
               FOR UPDATE
           )
           INSERT INTO gateway_inference_batch_items (batch_id, ordinal, request_id, error_code)
           SELECT id, $3, $4, $5 FROM owned
           ON CONFLICT (batch_id, ordinal) DO NOTHING"#,
        id.as_str(),
        driver.as_str(),
        ordinal,
        request.map(GatewayRequestId::as_str),
        error_code,
    )
    .execute(exec)
    .await?;
    Ok(result.rows_affected() != 0)
}
