use ids::GatewayRequestId;
use sqlx::PgExecutor;

use super::{queue_cooldowns, ClaimedProviderRun, RequestScope};

pub async fn cancel_request<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<bool> {
    let changed = sqlx::query(
        "UPDATE gateway_requests r SET canceled_at = clock_timestamp()
         WHERE r.account_id = $1 AND r.project_id = $2 AND ($3::text IS NULL OR r.client_ref = $3) AND r.id = $4
           AND gateway_request_can_cancel(r)",
    )
    .bind(scope.account.as_str())
    .bind(scope.project.as_str())
    .bind(scope.client_ref)
    .bind(request.as_str())
    .execute(exec)
    .await?;
    Ok(changed.rows_affected() == 1)
}

// Recheck controls after locking the request and dispatch scopes. The transaction
// ending here authorizes the HTTP call and serializes with cancellation. Keep
// the send marker at or after the claim even if the wall clock moves backward.
pub async fn begin_provider_submission(
    pool: &sqlx::PgPool,
    run: &ClaimedProviderRun,
) -> sqlx::Result<bool> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let active = sqlx::query_scalar::<_, String>(
        "SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
         WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
           AND r.dispatched_at IS NOT NULL AND p.request_payload IS NOT NULL
           AND num_nonnulls(r.succeeded_at, r.canceled_at, r.failed_at, r.uncertain_at) = 0
         FOR UPDATE OF r",
    )
    .bind(&run.request_id)
    .bind(run.lease)
    .fetch_optional(&mut *tx)
    .await?;
    if active.is_none() {
        return Ok(false);
    }
    crate::gateway_dispatch_controls::lock_boundary(&mut tx, &run.account_id, true).await?;
    if run.adapter == "connector_queue" {
        queue_cooldowns::lock_scope(&mut tx, run, true).await?;
    }
    let authorized = sqlx::query_scalar::<_, bool>(
        "WITH decision AS (
             SELECT r.id, NOT EXISTS (
                 SELECT 1 FROM gateway_dispatch_controls c WHERE c.account_id = r.account_id
                   AND (c.pause_all OR r.provider = ANY(c.paused_providers))
             ) AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
                 SELECT 1 FROM gateway_queue_cooldowns c WHERE c.account_id = r.account_id
                   AND c.project_id = r.project_id AND c.binding_digest = p.binding_digest
                   AND c.upstream_model = p.upstream_model AND c.available_after > clock_timestamp()
             )) AS authorized
             FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
             WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
         ), boundary AS (
             UPDATE gateway_requests r
             SET dispatched_at = CASE WHEN decision.authorized THEN r.dispatched_at END,
                 billable_dispatch_at = CASE WHEN decision.authorized AND r.estimated_usd_nanos > 0
                     THEN coalesce(r.billable_dispatch_at, clock_timestamp()) ELSE r.billable_dispatch_at END,
                 connector_submit_started_at = CASE WHEN decision.authorized AND r.adapter = 'connector_queue'
                     THEN greatest(r.dispatched_at, clock_timestamp()) ELSE r.connector_submit_started_at END
             FROM decision WHERE r.id = decision.id
             RETURNING r.id, decision.authorized
         ), released AS (
             UPDATE gateway_provider_runs p SET lease_until = NULL FROM boundary
             WHERE p.request_id = boundary.id AND p.lease_until = $2 AND NOT boundary.authorized
         )
         SELECT authorized FROM boundary",
    )
    .bind(&run.request_id)
    .bind(run.lease)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(false);
    tx.commit().await?;
    Ok(authorized)
}
