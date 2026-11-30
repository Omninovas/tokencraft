use sqlx::PgPool;

use super::{provider_runs::finish_provider_run_in, queue_cooldowns, ClaimedProviderRun, RunOutcome};
use crate::{gateway_dispatch_controls, gateway_routing_policies};

#[derive(Clone, Copy)]
pub struct DispatchAuthorization {
    pub organization: i32,
    pub project: i32,
    pub alternate_estimated_usd_nanos: Option<i64>,
}

/// Authorize the outgoing call against the current lease, controls, policies,
/// and pinned key. Policy edits and key revocations take the exclusive account
/// lock. Release all locks before returning permission to call the provider.
pub async fn begin_provider_submission(
    pool: &PgPool,
    run: &ClaimedProviderRun,
    authorization: DispatchAuthorization,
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
    // A changed policy needs fresh eligibility evaluation outside the locks. A
    // switched offer must also retain the caller's approval through authorization.
    // Keep the send marker ordered even if the database wall clock moves back.
    let decision = sqlx::query_as::<_, (bool, bool, bool, bool)>(
        include_str!("authorize_provider_submission.sql"),
    )
    .bind(&run.request_id)
    .bind(run.lease)
    .bind(authorization.organization)
    .bind(authorization.project)
    .bind(&run.offer_id)
    .bind(authorization.alternate_estimated_usd_nanos)
    .fetch_optional(&mut *tx)
    .await?;
    let rejection = match decision {
        Some((_, _, false, _)) => Some("provider_fallback_offer_unavailable"),
        Some((true, false, true, _)) => Some("provider_credential_unavailable"),
        Some((true, true, true, false)) => Some("managed_credit_hold_unavailable"),
        _ => None,
    };
    if let Some(reason) = rejection {
        finish_provider_run_in(
            &mut tx, &run.request_id, run.lease,
            RunOutcome::Rejected(reason), Default::default(),
        ).await?;
    }
    tx.commit().await?;
    Ok(decision == Some((true, true, true, true)))
}
