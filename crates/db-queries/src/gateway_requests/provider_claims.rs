use chrono::{DateTime, Utc};
use ids::{AccountId, GatewayProjectId};
use sqlx::{PgConnection, PgPool};

use super::queue_turns::QueueLane;

pub struct ClaimedProviderRun {
    pub request_id: String,
    pub trace_id: Option<String>,
    pub admission_span_id: Option<String>,
    pub account_id: AccountId,
    pub project_id: GatewayProjectId,
    pub provider: String,
    pub offer_id: String,
    pub data_requirements: Option<serde_json::Value>,
    pub adapter: String,
    pub binding_digest: String,
    pub upstream_model: String,
    pub request_payload: Vec<u8>,
    pub lease: DateTime<Utc>,
    pub credential_version: Option<i32>,
    pub fallback_requested: bool,
}

#[derive(Clone, Copy)]
pub struct SubmitBindings<'a> {
    pub local_chat: &'a [String],
    pub connectors: &'a [String],
    pub connector_recovery: &'a [String],
}

pub async fn claim_provider_run(
    pool: &PgPool,
    bindings: SubmitBindings<'_>,
    accepts_work: impl Fn() -> bool,
) -> sqlx::Result<Option<ClaimedProviderRun>> {
    let lane = QueueLane::ProviderSubmit;
    let Some(mut tx) = lane.begin(pool).await? else {
        return Ok(None);
    };
    let mut deferred_scopes = Vec::new();
    loop {
        // Limit before trying the shared advisory lock. The sorted scan
        // itself must not take a lock on every connector scope it examines.
        // Skip candidates with either row locked before start updates the provider run.
        // The lock key is shared with queue_cooldowns::lock_for_record.
        let ready = sqlx::query!(
            r#"WITH ready AS MATERIALIZED (
                 SELECT r.id, scope.lock_key
                 FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
                 LEFT JOIN gateway_queue_turns q ON q.project_id = r.project_id AND q.lane = $3
                 CROSS JOIN LATERAL (
                     SELECT CASE WHEN r.adapter = 'connector_queue' THEN
                         hashtextextended('gateway_queue_cooldown:' || jsonb_build_array(
                             r.account_id, r.project_id, p.binding_digest, p.upstream_model
                         )::text, 0)
                     END AS lock_key
                 ) scope
                 WHERE ((r.adapter = 'openai_compatible_chat' AND p.binding_digest = ANY($1::text[]))
                     OR (r.adapter = 'connector_queue' AND p.binding_digest = ANY($2::text[])))
                   AND r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
                   AND r.dispatch_after <= statement_timestamp()
                   AND r.dispatch_after > statement_timestamp() - interval '15 minutes'
                   AND r.created_at > statement_timestamp() - interval '15 minutes'
                   AND p.request_payload IS NOT NULL
                   AND (cardinality($4::bigint[]) = 0 OR scope.lock_key IS NULL OR scope.lock_key <> ALL($4))
                   AND NOT EXISTS (
                     SELECT 1 FROM gateway_dispatch_controls control WHERE control.account_id = r.account_id
                       AND (control.pause_all OR r.provider = ANY(control.paused_providers))
                   )
                   AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
                     SELECT 1 FROM gateway_queue_cooldowns c
                     WHERE c.account_id = r.account_id AND c.project_id = r.project_id
                       AND c.binding_digest = p.binding_digest AND c.upstream_model = p.upstream_model
                       AND c.available_after > statement_timestamp()
                   ))
                 ORDER BY coalesce(q.turn, 0), r.dispatch_after, r.sid
                 LIMIT 1 FOR UPDATE OF r, p SKIP LOCKED
               )
               SELECT id AS "id!", lock_key AS "lock_key?",
                   CASE WHEN lock_key IS NULL THEN true ELSE pg_try_advisory_xact_lock_shared(lock_key)
                   END AS "unblocked!"
               FROM ready"#,
            bindings.local_chat,
            bindings.connectors,
            lane.key(),
            &deferred_scopes,
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(ready) = ready else {
            break;
        };
        if ready.unblocked {
            if let Some(run) = start(&mut tx, &ready.id, lane, bindings.connector_recovery).await? {
                // The database claim may have waited while the worker began draining.
                // Roll it back before dispatch so a replacement can claim the same request.
                if !accepts_work() {
                    tx.rollback().await?;
                    return Ok(None);
                }
                tx.commit().await?;
                return Ok(Some(run));
            }
        }
        let Some(key) = ready.lock_key else {
            break;
        };
        deferred_scopes.push(key);
    }
    tx.commit().await?;
    Ok(None)
}

async fn start(
    conn: &mut PgConnection,
    request: &str,
    lane: QueueLane,
    recovery_bindings: &[String],
) -> sqlx::Result<Option<ClaimedProviderRun>> {
    // Take a fresh snapshot after the scope lock to see a cooldown that
    // committed during candidate selection.
    sqlx::query_as!(
        ClaimedProviderRun,
        r#"WITH started AS (
             UPDATE gateway_requests r SET dispatched_at = statement_timestamp(),
                                            guarded_dispatch_at = statement_timestamp(),
                                            chat_submission_pending = (r.adapter = 'openai_compatible_chat')
             FROM gateway_provider_runs p
             WHERE r.id = $1 AND p.request_id = r.id AND p.request_payload IS NOT NULL
               AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
                 SELECT 1 FROM gateway_queue_cooldowns c
                 WHERE c.account_id = r.account_id AND c.project_id = r.project_id
                   AND c.binding_digest = p.binding_digest AND c.upstream_model = p.upstream_model
                   AND c.available_after > statement_timestamp()
               ))
             RETURNING r.id, r.account_id, r.project_id, r.provider, r.adapter, r.provider_credential_version,
                       r.trace_id, r.admission_span_id, r.offer_id,
                       coalesce(r.quote #> '{input,fallback_offer_ids}' <> '[]'::jsonb, false) AS fallback_requested,
                       r.quote #> '{routing,data_requirements}' AS data_requirements
           ), served AS (
             INSERT INTO gateway_queue_turns (project_id, lane)
             SELECT project_id, $2 FROM started
             ON CONFLICT (project_id, lane) DO UPDATE SET turn = excluded.turn
           )
           UPDATE gateway_provider_runs p SET lease_until = clock_timestamp() + interval '40 seconds',
               connector_recovery_enabled = started.adapter = 'connector_queue'
                   AND p.binding_digest = ANY($3::text[])
           FROM started WHERE p.request_id = started.id
           RETURNING p.request_id, started.adapter AS "adapter!", p.binding_digest, p.upstream_model,
                     started.account_id AS "account_id!: AccountId", started.project_id AS "project_id!: GatewayProjectId",
                     started.provider AS "provider!",
                     coalesce(p.route_retries->-1->'decision'->>'next_offer_id', started.offer_id) AS "offer_id!",
                     started.data_requirements AS "data_requirements?",
                     started.trace_id AS "trace_id?", started.admission_span_id AS "admission_span_id?",
                     p.request_payload AS "request_payload!", p.lease_until AS "lease!",
                     started.fallback_requested AS "fallback_requested!",
                     started.provider_credential_version AS "credential_version?""#,
        request,
        lane.key(),
        recovery_bindings,
    )
    .fetch_optional(conn)
    .await
}
