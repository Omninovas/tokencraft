use chrono::{DateTime, Utc};
use ids::GatewayRequestId;
use sqlx::{PgConnection, PgExecutor, PgPool};

use super::{artifacts, connector_completions, RequestScope};

pub struct NewProviderRun<'a> {
    pub request: &'a GatewayRequestId,
    pub binding_digest: &'a str,
    pub upstream_model: &'a str,
    pub payload: &'a [u8],
    pub approved_fallback_targets: Option<&'a serde_json::Value>,
}

pub async fn create_provider_run<'e, E: PgExecutor<'e>>(
    exec: E,
    run: NewProviderRun<'_>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, request_payload,
                                            approved_fallback_targets)
         VALUES ($1, $2, $3, $4, $5)",
        run.request.as_str(), run.binding_digest, run.upstream_model, run.payload, run.approved_fallback_targets,
    )
    .execute(exec)
    .await?;
    Ok(())
}

pub enum RunOutcome<'a> {
    Completed {
        payload: &'a [u8],
        outputs: i16,
        artifacts: &'a [artifacts::NewArtifact],
    },
    /// An accepted provider returned a terminal response that violated the request.
    InvalidCompletion(&'a str),
    Rejected(&'a str),
    Uncertain(&'a str),
}

#[derive(Default)]
pub struct UpstreamObservation<'a> {
    pub handle: Option<&'a str>,
    pub model: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub finish_reason: Option<&'a str>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub reported_usd_nanos: Option<i64>,
    pub partial_usage: bool,
}

pub async fn finish_provider_run(
    pool: &PgPool,
    request: &str,
    lease: DateTime<Utc>,
    outcome: RunOutcome<'_>,
    observation: UpstreamObservation<'_>,
) -> sqlx::Result<()> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let outcome = match outcome {
        RunOutcome::Rejected("connector_rejected")
            if connector_completions::lock_request(&mut tx, request).await?
                && connector_completions::received(&mut tx, request).await? =>
        {
            RunOutcome::Uncertain("connector_submission_unconfirmed")
        }
        outcome => outcome,
    };
    finish_provider_run_in(&mut tx, request, lease, outcome, observation).await?;
    tx.commit().await
}

pub(super) async fn finish_provider_run_in(
    conn: &mut PgConnection,
    request: &str,
    lease: DateTime<Utc>,
    outcome: RunOutcome<'_>,
    observation: UpstreamObservation<'_>,
) -> sqlx::Result<bool> {
    let report_failed_completion = matches!(outcome, RunOutcome::InvalidCompletion(_))
        && (observation.input_tokens.is_some() || observation.output_tokens.is_some()
            || observation.reported_usd_nanos.is_some());
    let (state, failure_code, output, outputs, media) = match outcome {
        RunOutcome::Completed {
            payload,
            outputs,
            artifacts,
        } => ("succeeded", None, Some(payload), outputs, artifacts),
        RunOutcome::Rejected(code) | RunOutcome::InvalidCompletion(code) => ("failed", Some(code), None, 0, &[][..]),
        RunOutcome::Uncertain(code) => ("uncertain", Some(code), None, 0, &[][..]),
    };
    let updated = sqlx::query!(
        "UPDATE gateway_requests r SET
            chat_submission_pending = false,
            succeeded_at = CASE WHEN $2::text = 'succeeded' THEN clock_timestamp() END,
            failed_at = CASE WHEN $2 = 'failed' THEN clock_timestamp() END,
            uncertain_at = CASE WHEN $2 = 'uncertain' THEN coalesce(r.uncertain_at, clock_timestamp()) END,
            budget_reserved_usd_nanos = CASE
                WHEN coalesce(r.quote #> '{input,fallback_offer_ids}' <> '[]'::jsonb, false)
                    THEN r.estimated_usd_nanos ELSE r.budget_reserved_usd_nanos END
         FROM gateway_provider_runs p
         WHERE r.id = $1 AND p.request_id = r.id AND p.lease_until = $3
           AND p.lease_until > clock_timestamp()
           AND (p.poll_deadline IS NULL OR p.poll_deadline > clock_timestamp())
           AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
           AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
         RETURNING r.account_id, r.adapter",
        request,
        state,
        lease,
    )
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(row) = updated {
        let expiry = sqlx::query_scalar!(
            "UPDATE gateway_provider_runs SET request_payload = NULL, lease_until = NULL, error_code = $2,
               response_payload = $3, result_expires_at = CASE
                 WHEN $3::bytea IS NOT NULL THEN coalesce(
                   (SELECT archive_at FROM gateway_content_history WHERE request_id = $1),
                   clock_timestamp() + CASE WHEN $9 THEN interval '24 hours' ELSE interval '1 hour' END) END,
               upstream_handle = coalesce($4::text, upstream_handle), reported_model = $5,
               reported_provider = $6, finish_reason = $7, poll_after = NULL, poll_deadline = NULL,
               poll_retry_after = NULL,
               queue_state = CASE WHEN accepted_at IS NOT NULL AND $8::text IN ('succeeded', 'failed')
                   THEN 'completed' ELSE queue_state END
             WHERE request_id = $1 RETURNING coalesce(
               (SELECT expires_at FROM gateway_content_history WHERE request_id = $1),
               result_expires_at) AS artifact_expiry",
            request, failure_code, output, observation.handle, observation.model, observation.provider, observation.finish_reason,
            state, !media.is_empty(),
        )
        .fetch_one(&mut *conn)
        .await?;
        if let Some(expires_at) = expiry {
            artifacts::insert(conn, request, expires_at, media).await?;
        }
        if output.is_some() || observation.partial_usage || report_failed_completion {
            let source = match (row.adapter.as_str(), observation.partial_usage) {
                ("openai_compatible_chat", true) => "local_chat_stream_partial",
                ("openai_compatible_chat", false) => "local_chat_report",
                ("fal_queue", _) => "fal_result",
                ("kinovi_queue", _) => "kinovi_result",
                ("connector_queue", _) => "connector_result",
                (_, true) => "openrouter_stream_partial",
                _ => "openrouter_report",
            };
            sqlx::query!(
                "INSERT INTO gateway_usage_observations
                   (account_id, request_id, attempt_number, source, amount_usd_nanos, output_count, reported_at, input_tokens, output_tokens)
                 VALUES ($1, $2, 1, $3, $4, $5, clock_timestamp(), $6, $7)",
                row.account_id, request,
                source,
                observation.reported_usd_nanos, outputs, observation.input_tokens, observation.output_tokens,
            )
            .execute(conn)
            .await?;
        }
        return Ok(true);
    }
    Ok(false)
}

pub async fn expire_provider_work(pool: &PgPool) -> sqlx::Result<()> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let expired = sqlx::query_file_scalar!("src/gateway_requests/select_provider_expiries.sql")
        .fetch_all(&mut *tx)
        .await?;
    if expired.is_empty() {
        return tx.commit().await;
    }

    // Recheck deadlines after taking the request locks. Requeue only when
    // durable evidence shows the expired claim never reached its send boundary.
    sqlx::query!(
        "WITH current AS MATERIALIZED (
           SELECT r.id, p.accepted_at IS NOT NULL AS acknowledged,
             CASE
               WHEN r.canceled_at IS NOT NULL THEN 'canceled'
               WHEN r.dispatched_at IS NULL THEN 'queue_expired'
               WHEN r.guarded_dispatch_at = r.dispatched_at
                 AND r.uncertain_at IS NULL AND r.content_removed_at IS NULL
                 AND p.accepted_at IS NULL AND p.upstream_handle IS NULL AND p.poll_deadline IS NULL
                 AND p.lease_until <= statement_timestamp() AND p.request_payload IS NOT NULL
                 AND (
                   (r.adapter = 'openai_compatible_chat' AND r.chat_submission_pending
                     AND r.provider_submit_started_at IS NULL
                     AND (r.billable_dispatch_at IS NULL
                          OR (r.billable_dispatch_at < r.dispatched_at
                              AND p.route_retries->-1->>'kind' = 'offer_fallback')))
                   OR (r.adapter = 'connector_queue'
                     AND ((r.connector_submit_started_at IS NULL AND r.billable_dispatch_at IS NULL
                           AND p.route_retries = '[]'::jsonb)
                       OR (r.connector_submit_started_at IS NULL
                           AND p.route_retries->-1->>'kind' = 'offer_fallback')
                       OR (r.connector_submit_started_at < r.dispatched_at AND p.route_retries <> '[]'::jsonb))
                     AND NOT EXISTS (SELECT 1 FROM gateway_connector_completions c
                                     WHERE c.request_id = r.id AND c.received_at IS NOT NULL))
                 )
               THEN CASE WHEN queue.expired THEN 'queue_expired' ELSE 'requeue' END
               ELSE 'uncertain'
             END AS action
           FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
           CROSS JOIN LATERAL (SELECT
               least(r.created_at, r.dispatch_after) <= statement_timestamp() - interval '15 minutes' AS expired
           ) queue
           WHERE r.id = ANY($1::text[]) AND (
             r.canceled_at IS NOT NULL OR (
               num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
               AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
               AND (least(p.poll_deadline, CASE WHEN p.accepted_at IS NULL THEN p.lease_until END)
                        <= statement_timestamp()
                    OR (r.dispatched_at IS NULL AND p.request_payload IS NOT NULL AND queue.expired))
             )
           )
         ), changed AS (
           UPDATE gateway_requests r SET
               chat_submission_pending = false,
               dispatched_at = CASE WHEN current.action = 'uncertain' THEN r.dispatched_at END,
               failed_at = CASE WHEN current.action = 'queue_expired' THEN clock_timestamp() END,
               uncertain_at = CASE WHEN current.action = 'uncertain' THEN coalesce(r.uncertain_at, clock_timestamp()) END,
               budget_reserved_usd_nanos = CASE
                   WHEN current.action <> 'requeue'
                    AND coalesce(r.quote #> '{input,fallback_offer_ids}' <> '[]'::jsonb, false)
                       THEN r.estimated_usd_nanos ELSE r.budget_reserved_usd_nanos END
           FROM current WHERE r.id = current.id AND current.action <> 'canceled'
           RETURNING r.id
         )
         UPDATE gateway_provider_runs p SET
             request_payload = CASE WHEN current.action = 'requeue' THEN p.request_payload END, lease_until = NULL,
             poll_after = NULL, poll_deadline = NULL,
             poll_retry_after = CASE WHEN current.action = 'uncertain' AND current.acknowledged
                 AND p.recheck_requested_at IS NULL AND p.poll_retry_after > statement_timestamp()
                 THEN p.poll_retry_after END,
             error_code = CASE WHEN current.action IN ('requeue', 'canceled') THEN p.error_code
               WHEN current.action = 'queue_expired' THEN 'queued_payload_expired'
               WHEN current.acknowledged THEN 'provider_poll_deadline'
               WHEN p.stream_started_at IS NOT NULL THEN 'provider_stream_interrupted'
               ELSE 'submission_interrupted' END
         FROM current LEFT JOIN changed ON changed.id = current.id
         WHERE p.request_id = current.id AND (current.action = 'canceled' OR changed.id IS NOT NULL)",
        &expired,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn clear_canceled_provider_work<'e, E: PgExecutor<'e>>(
    exec: E,
    request: &GatewayRequestId,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE gateway_provider_runs SET request_payload = NULL, lease_until = NULL,
             poll_after = NULL, poll_deadline = NULL, poll_retry_after = NULL
         WHERE request_id = $1
           AND num_nonnulls(request_payload, lease_until, poll_after, poll_deadline, poll_retry_after) > 0",
        request.as_str(),
    )
    .execute(exec)
    .await?;
    Ok(())
}

pub struct ProviderResult {
    pub payload: Vec<u8>,
    pub expires_at: DateTime<Utc>,
    pub adapter: String,
}

pub async fn provider_result(
    pool: &PgPool,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<ProviderResult>> {
    sqlx::query_as!(
        ProviderResult,
        r#"SELECT p.response_payload AS "payload!", p.result_expires_at AS "expires_at!", r.adapter
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.account_id = $1 AND r.project_id = $2 AND ($3::text IS NULL OR r.client_ref = $3)
             AND r.id = $4 AND r.content_removed_at IS NULL
             AND p.result_expires_at > statement_timestamp() AND p.response_payload IS NOT NULL"#,
        scope.account.as_str(), scope.project.as_str(), scope.client_ref, request.as_str(),
    )
    .fetch_optional(pool)
    .await
}

pub async fn provider_result_is_current(
    pool: &PgPool,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
    expires_at: DateTime<Utc>,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
             WHERE r.account_id = $1 AND r.project_id = $2 AND ($3::text IS NULL OR r.client_ref = $3)
               AND r.id = $4 AND r.content_removed_at IS NULL AND p.response_payload IS NOT NULL
               AND p.result_expires_at = $5 AND p.result_expires_at > clock_timestamp()
           ) AS "current!""#,
        scope.account.as_str(), scope.project.as_str(), scope.client_ref, request.as_str(), expires_at,
    )
    .fetch_one(pool)
    .await
}
