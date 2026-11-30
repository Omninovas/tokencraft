use ids::GatewayBatchId;
use sqlx::PgExecutor;

pub async fn finish_batch_attempt<'e>(
    exec: impl PgExecutor<'e>,
    id: &GatewayBatchId,
    driver: &GatewayBatchId,
) -> sqlx::Result<()> {
    sqlx::query!(
        r#"UPDATE gateway_inference_batches AS b
           SET driver_id = NULL, driver_until = NULL,
               closed_at = CASE WHEN b.item_count = (
                   SELECT count(*) FROM gateway_inference_batch_items i WHERE i.batch_id = b.id
               ) THEN now() ELSE NULL END
           WHERE b.id = $1 AND b.driver_id = $2"#,
        id.as_str(),
        driver.as_str(),
    )
    .execute(exec)
    .await?;
    Ok(())
}
