use sqlx::PgPool;

use super::{provider_runs::finish_provider_run_in, queue_cooldowns, ClaimedProviderRun, RunOutcome};
use crate::{gateway_dispatch_controls, gateway_routing_policies};

#[derive(Clone, Copy)]
pub struct DispatchPolicyRevisions {
    pub organization: i32,
    pub project: i32,
}

/// Authorize the outgoing call against the current lease, controls, policies,
/// and pinned key. Policy edits and key revocations take the exclusive account
/// lock. Release all locks before returning permission to call the provider.
pub async fn begin_provider_submission(
    pool: &PgPool,
    run: &ClaimedProviderRun,
    revisions: DispatchPolicyRevisions,
) -> sqlx::Result<bool> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    gateway_dispatch_controls::lock_boundary(&mut tx, &run.account_id, true).await?;
    gateway_routing_policies::lock_for_admission(&mut *tx, &run.account_id).await?;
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
    if run.adapter == "connector_queue" {
        queue_cooldowns::lock_scope(&mut tx, run, true).await?;
    }
    // A changed policy needs fresh eligibility evaluation outside the locks.
    // Keep the send marker ordered even if the database wall clock moves back.
    let decision = sqlx::query_as::<_, (bool, bool)>(
        "WITH decision AS (
             SELECT r.id, NOT EXISTS (
                 SELECT 1 FROM gateway_dispatch_controls c WHERE c.account_id = r.account_id
                   AND (c.pause_all OR r.provider = ANY(c.paused_providers))
             ) AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
                 SELECT 1 FROM gateway_queue_cooldowns c WHERE c.account_id = r.account_id
                   AND c.project_id = r.project_id AND c.binding_digest = p.binding_digest
                   AND c.upstream_model = p.upstream_model AND c.available_after > clock_timestamp()
             )) AND $3 = coalesce((SELECT revision FROM gateway_routing_policies
                 WHERE account_id = r.account_id AND project_id IS NULL ORDER BY revision DESC LIMIT 1), 0)
                AND $4 = coalesce((SELECT revision FROM gateway_routing_policies
                 WHERE account_id = r.account_id AND project_id = r.project_id ORDER BY revision DESC LIMIT 1), 0)
             AS ready,
             greatest(r.dispatched_at, clock_timestamp()) AS submit_started_at,
             r.provider_credential_version IS NULL OR EXISTS (
                 SELECT 1 FROM gateway_provider_credentials c
                 WHERE (c.account_id, c.scope_id, c.adapter, c.binding_slot, c.version) =
                       (r.account_id, r.provider_credential_scope_id, r.adapter,
                        r.provider_credential_binding_slot, r.provider_credential_version)
                   AND c.binding_digest = p.binding_digest AND c.revoked_at IS NULL AND c.encrypted_key IS NOT NULL
             ) AS key_available
             FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
             WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
         ), boundary AS (
             UPDATE gateway_requests r
             SET dispatched_at = CASE WHEN decision.ready THEN r.dispatched_at END,
                 chat_submission_pending = false,
                 provider_submit_started_at = CASE WHEN decision.ready THEN decision.submit_started_at
                     ELSE r.provider_submit_started_at END,
                 billable_dispatch_at = CASE WHEN decision.ready AND r.estimated_usd_nanos > 0
                     THEN coalesce(r.billable_dispatch_at, decision.submit_started_at) ELSE r.billable_dispatch_at END,
                 connector_submit_started_at = CASE WHEN decision.ready AND r.adapter = 'connector_queue'
                     THEN decision.submit_started_at ELSE r.connector_submit_started_at END
             FROM decision WHERE r.id = decision.id AND (NOT decision.ready OR decision.key_available)
             RETURNING r.id, decision.ready
         ), released AS (
             UPDATE gateway_provider_runs p SET lease_until = NULL FROM boundary
             WHERE p.request_id = boundary.id AND p.lease_until = $2 AND NOT boundary.ready
         )
         SELECT ready, key_available FROM decision",
    )
    .bind(&run.request_id)
    .bind(run.lease)
    .bind(revisions.organization)
    .bind(revisions.project)
    .fetch_optional(&mut *tx)
    .await?;
    if decision == Some((true, false)) {
        finish_provider_run_in(
            &mut tx, &run.request_id, run.lease,
            RunOutcome::Rejected("provider_credential_unavailable"), Default::default(),
        ).await?;
    }
    tx.commit().await?;
    Ok(decision == Some((true, true)))
}
