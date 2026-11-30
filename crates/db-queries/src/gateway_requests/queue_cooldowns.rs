use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgExecutor, Postgres, Transaction};

use super::{ClaimedProviderRun, RequestScope};

pub struct QueueCooldown {
    pub binding_digest: String,
    pub upstream_model: String,
    pub available_after: DateTime<Utc>,
}

pub async fn active<'e>(
    exec: impl PgExecutor<'e>,
    scope: RequestScope<'_>,
) -> sqlx::Result<Vec<QueueCooldown>> {
    sqlx::query_as!(
        QueueCooldown,
        "SELECT binding_digest, upstream_model, available_after
         FROM gateway_queue_cooldowns WHERE account_id = $1 AND project_id = $2
           AND available_after > statement_timestamp()",
        scope.account.as_str(), scope.project.as_str(),
    )
    .fetch_all(exec)
    .await
}

/// The caller holds the request lock. Order the cooldown with other claims
/// and confirm the original pre-acceptance lease under its provider-run lock.
pub(super) async fn lock_for_record(
    conn: &mut PgConnection,
    run: &ClaimedProviderRun,
) -> sqlx::Result<bool> {
    lock_scope(conn, run, false).await?;
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
             WHERE r.id = $1 AND r.dispatched_at IS NOT NULL AND p.request_payload IS NOT NULL
               AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
               AND p.accepted_at IS NULL AND p.upstream_handle IS NULL
               AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at) = 0
             FOR UPDATE OF p
         ) AS "current!""#,
        run.request_id, run.lease,
    )
    .fetch_one(conn)
    .await
}

pub(super) async fn lock_scope(
    conn: &mut PgConnection,
    run: &ClaimedProviderRun,
    shared: bool,
) -> sqlx::Result<()> {
    sqlx::query(
        "SELECT CASE WHEN $5 THEN pg_advisory_xact_lock_shared(key)
            ELSE pg_advisory_xact_lock(key) END
         FROM (SELECT hashtextextended('gateway_queue_cooldown:' ||
             jsonb_build_array($1::text, $2::text, $3::text, $4::text)::text, 0) AS key) scope",
    )
    .bind(run.account_id.as_str())
    .bind(run.project_id.as_str())
    .bind(&run.binding_digest)
    .bind(&run.upstream_model)
    .bind(shared)
    .execute(conn)
    .await?;
    Ok(())
}

/// The original lease and scope have been locked and their outcome saved.
pub(super) async fn record(
    conn: &mut PgConnection,
    run: &ClaimedProviderRun,
    wait_ms: i32,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO gateway_queue_cooldowns (account_id, project_id, binding_digest, upstream_model, available_after)
         VALUES ($1, $2, $3, $4, clock_timestamp() + $5::integer * interval '1 millisecond')
         ON CONFLICT (account_id, project_id, binding_digest, upstream_model) DO UPDATE
         SET available_after = greatest(gateway_queue_cooldowns.available_after,
             clock_timestamp() + $5::integer * interval '1 millisecond')",
        run.account_id.as_str(), run.project_id.as_str(), run.binding_digest, run.upstream_model, wait_ms,
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn purge_expired(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<()> {
    sqlx::query!(
        "WITH expired AS (
            SELECT account_id, project_id, binding_digest, upstream_model
            FROM gateway_queue_cooldowns
            WHERE available_after <= statement_timestamp()
            ORDER BY available_after LIMIT 128 FOR UPDATE SKIP LOCKED
         )
         DELETE FROM gateway_queue_cooldowns USING expired
         WHERE gateway_queue_cooldowns.account_id = expired.account_id
           AND gateway_queue_cooldowns.project_id = expired.project_id
           AND gateway_queue_cooldowns.binding_digest = expired.binding_digest
           AND gateway_queue_cooldowns.upstream_model = expired.upstream_model",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}
