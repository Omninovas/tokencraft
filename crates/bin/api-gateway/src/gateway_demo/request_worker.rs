use std::{sync::Arc, time::Duration};

use db::PgPool;
use db_queries::{gateway_requests, gateway_webhooks};
use sqlx::{Postgres, Transaction};
use tokio::time::{self, MissedTickBehavior};

use super::readiness::Readiness;

pub(super) fn spawn(pool: PgPool, readiness: Arc<Readiness>) {
    let tasks = readiness.tasks();
    tasks.spawn(run_queue(pool.clone(), Arc::clone(&readiness)));
    tasks.spawn(run_maintenance(pool, readiness));
}

async fn run_queue(pool: PgPool, readiness: Arc<Readiness>) {
    let mut timer = time::interval(Duration::from_millis(250));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    while readiness.work_tick(&mut timer).await {
        let result = advance_queue(&pool).await;
        readiness.queue_observed(result.is_ok());
        if let Err(error) = result {
            tracing::warn!(sqlstate = ?error.as_database_error().and_then(|error| error.code()),
                "gateway request worker tick failed");
            time::sleep(Duration::from_secs(2)).await;
        }
    }
}

async fn advance_queue(pool: &PgPool) -> sqlx::Result<()> {
    gateway_requests::dispatch_mock_requests(pool).await?;
    gateway_requests::complete_mock_attempts(pool).await?;
    Ok(())
}

async fn run_maintenance(pool: PgPool, readiness: Arc<Readiness>) {
    let mut timer = time::interval(Duration::from_secs(2));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    while readiness.work_tick(&mut timer).await {
        run_step(&pool, &readiness, "provider_deadlines", gateway_requests::expire_provider_work).await;
        run_step(&pool, &readiness, "result_expiry", gateway_requests::expire_results).await;
        run_step(&pool, &readiness, "retained_content", gateway_requests::content_history::expire).await;
        run_step(&pool, &readiness, "provider_cooldowns", gateway_requests::queue_cooldowns::purge_expired).await;
        run_step(&pool, &readiness, "webhook_cooldowns", gateway_webhooks::cooldowns::purge_expired).await;
        run_step(&pool, &readiness, "artifacts", gateway_requests::artifacts::purge_expired).await;
        run_step(&pool, &readiness, "assets", gateway_requests::assets::purge_expired).await;
        run_step(&pool, &readiness, "chat_streams", gateway_requests::chat_streams::purge_expired).await;
    }
}

async fn run_step(
    pool: &PgPool,
    readiness: &Readiness,
    step: &'static str,
    operation: impl AsyncFnOnce(&mut Transaction<'_, Postgres>) -> sqlx::Result<()>,
) {
    if !readiness.accepts_work() {
        return;
    }

    // Bound a cleanup pass even when the pool or the database stops responding.
    let result = time::timeout(Duration::from_secs(8), async {
        let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
        // Set PostgreSQL deadlines inside this transaction and preserve tighter
        // limits configured by the operator.
        sqlx::query(
            "SELECT set_config(name, least(limit_ms, coalesce(nullif(setting::int, 0), limit_ms))::text, true)
             FROM pg_settings
             JOIN (VALUES ('lock_timeout', 500), ('statement_timeout', 3000)) AS limits(name, limit_ms) USING (name)",
        )
        .execute(&mut *tx)
        .await?;
        operation(&mut tx).await?;
        tx.commit().await
    })
    .await;

    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(step, sqlstate = ?error.as_database_error().and_then(|error| error.code()),
            "gateway maintenance step failed"),
        Err(_) => tracing::warn!(step, "gateway maintenance step exceeded its deadline"),
    }
}
