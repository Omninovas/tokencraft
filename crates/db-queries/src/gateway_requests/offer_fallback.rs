use sqlx::PgConnection;

use super::ClaimedProviderRun;
use crate::gateway_provider_credentials::Effective;

#[derive(sqlx::FromRow)]
pub struct FallbackState {
    pub quote: serde_json::Value,
    pub client_ref: Option<String>,
    pub previously_used_bindings: Vec<String>,
    pub approved_fallback_targets: serde_json::Value,
}

#[derive(sqlx::FromRow)]
pub struct ActiveQuote {
    pub quote: serde_json::Value,
    pub client_ref: Option<String>,
    pub approved_fallback_targets: Option<serde_json::Value>,
}

pub async fn active_quote(
    pool: &sqlx::PgPool,
    run: &ClaimedProviderRun,
) -> sqlx::Result<Option<ActiveQuote>> {
    sqlx::query_as(
        "SELECT r.quote, r.client_ref, p.approved_fallback_targets
         FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
         WHERE r.id = $1 AND p.lease_until = $2 AND r.offer_id <> $3",
    )
    .bind(&run.request_id)
    .bind(run.lease)
    .bind(&run.offer_id)
    .fetch_optional(pool)
    .await
}

pub async fn lock_state(
    conn: &mut PgConnection,
    run: &ClaimedProviderRun,
) -> sqlx::Result<Option<FallbackState>> {
    sqlx::query_as(
        "SELECT r.quote, r.client_ref, ARRAY(
             SELECT retry#>>'{decision,binding_digest}'
             FROM jsonb_array_elements(p.route_retries) AS retry
             WHERE retry->>'kind' = 'offer_fallback'
         ) AS previously_used_bindings, p.approved_fallback_targets
         FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
         WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
           AND r.dispatched_at IS NOT NULL AND p.binding_digest = $3
           AND p.request_payload IS NOT NULL
           AND p.approved_fallback_targets IS NOT NULL
           AND (SELECT count(*) FROM jsonb_array_elements(p.route_retries) AS retry
                WHERE retry->>'kind' = 'offer_fallback') < 3
           AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at,
                            p.accepted_at, p.upstream_handle, p.stream_started_at) = 0
         FOR UPDATE OF r",
    )
    .bind(&run.request_id)
    .bind(run.lease)
    .bind(&run.binding_digest)
    .fetch_optional(conn)
    .await
}

pub struct NextOffer<'a> {
    pub offer_id: &'a str,
    pub provider: &'a str,
    pub binding_digest: &'a str,
    pub upstream_model: &'a str,
    pub estimated_usd_nanos: i64,
    pub credential: Option<&'a Effective>,
}

/// The caller holds the request row and the shared routing policy lock. Keep the
/// original quote and offer ID for attribution while changing the active route.
pub async fn reschedule(
    conn: &mut PgConnection,
    run: &ClaimedProviderRun,
    next: NextOffer<'_>,
    reason: &str,
) -> sqlx::Result<bool> {
    let decision = serde_json::json!({
        "offer_id": run.offer_id,
        "next_offer_id": next.offer_id,
        "previous_provider": run.provider,
        "next_provider": next.provider,
        "binding_digest": run.binding_digest,
        "estimated_usd_nanos": next.estimated_usd_nanos,
        "delay_ms": 0,
        "reason": reason,
    });
    let changed = sqlx::query(
        "WITH active AS (
            UPDATE gateway_requests r SET provider = $4, estimated_usd_nanos = $7,
                dispatched_at = NULL, guarded_dispatch_at = NULL, connector_submit_started_at = NULL,
                provider_submit_started_at = NULL, chat_submission_pending = false,
                dispatch_after = clock_timestamp(),
                provider_credential_scope_id = $8,
                provider_credential_binding_slot = $9, provider_credential_version = $10
            FROM gateway_provider_runs p
            WHERE r.id = $1 AND p.request_id = r.id AND p.lease_until = $2 AND p.binding_digest = $3
              AND p.lease_until > clock_timestamp() AND p.request_payload IS NOT NULL
              AND (r.quote->>'expires_at')::timestamptz > clock_timestamp()
              AND r.budget_reserved_usd_nanos >= $7
              AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at,
                               p.accepted_at, p.upstream_handle, p.stream_started_at) = 0
              AND NOT EXISTS (SELECT 1 FROM gateway_connector_completions c
                              WHERE c.request_id = r.id AND c.received_at IS NOT NULL)
              AND NOT EXISTS (SELECT 1 FROM gateway_dispatch_controls control
                              WHERE control.account_id = r.account_id
                                AND (control.pause_all OR $4 = ANY(control.paused_providers)))
            RETURNING r.id
        )
        UPDATE gateway_provider_runs p SET binding_digest = $5, upstream_model = $6,
            lease_until = NULL, connector_recovery_enabled = false,
            route_retries = route_retries || jsonb_build_object(
                'kind', 'offer_fallback', 'at', statement_timestamp(), 'decision', $11::jsonb
            )
        FROM active WHERE active.id = p.request_id",
    )
    .bind(&run.request_id)
    .bind(run.lease)
    .bind(&run.binding_digest)
    .bind(next.provider)
    .bind(next.binding_digest)
    .bind(next.upstream_model)
    .bind(next.estimated_usd_nanos)
    .bind(next.credential.map(|key| {
        if key.organization { run.account_id.as_str() } else { run.project_id.as_str() }
    }))
    .bind(next.credential.map(|key| key.binding.as_str()))
    .bind(next.credential.map(|key| key.version))
    .bind(decision)
    .execute(conn)
    .await?;
    Ok(changed.rows_affected() == 1)
}
