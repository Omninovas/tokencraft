use ids::GatewayBatchId;
use sqlx::PgExecutor;

pub async fn claim_batch<'e>(
    exec: impl PgExecutor<'e>,
    id: &GatewayBatchId,
    driver: &GatewayBatchId,
) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        r#"UPDATE gateway_inference_batches
           SET driver_id = $2, driver_until = now() + interval '30 seconds'
           WHERE id = $1 AND closed_at IS NULL
             AND (driver_until IS NULL OR driver_until <= now() OR driver_id = $2)"#,
        id.as_str(),
        driver.as_str(),
    )
    .execute(exec)
    .await?;
    Ok(result.rows_affected() != 0)
}
