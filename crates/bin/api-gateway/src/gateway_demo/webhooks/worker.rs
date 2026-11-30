use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use db_queries::gateway_webhooks::{self, Claim, ClaimOutcome, DeliveryResult};
use tokio::task::Id;
use tracing::Instrument;

use crate::{gateway_demo::readiness::Readiness, middleware::trace_context::work_span};
use crate::gateway_demo::retry_after;

use super::config::WebhookConfig;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const DATABASE_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_IN_FLIGHT: usize = 4;
const MAX_CLAIMS_PER_TICK: usize = 16;
const OVERLOAD_COOLDOWN_MS: i32 = 2_000;

pub(in crate::gateway_demo) fn spawn(pool: db::PgPool, config: Arc<WebhookConfig>, readiness: Arc<Readiness>) {
    readiness.tasks().spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        let mut in_flight = HashMap::new();
        let groups = config.destinations_by_origin();
        let registry = config.destination_registry();
        let mut timer = tokio::time::interval(POLL_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut idle_delay = POLL_INTERVAL;
        'poll: while readiness.tick_until_shutdown(&mut timer).await {
            while let Some(result) = tasks.try_join_next_with_id() {
                let task_id = match result {
                    Ok((id, ())) => id,
                    Err(error) => {
                        tracing::warn!("webhook task stopped before writing its outcome");
                        error.id()
                    }
                };
                in_flight.remove(&task_id);
            }
            let mut idle = tasks.is_empty();
            let mut deferred_receivers = Vec::new();
            for _ in 0..MAX_CLAIMS_PER_TICK {
                if tasks.len() >= MAX_IN_FLIGHT || !readiness.accepts_work() {
                    break;
                }
                let excluded = saturated_destinations(&groups, &in_flight);
                match gateway_webhooks::claim(&pool, &registry, excluded, &deferred_receivers).await {
                    Ok(ClaimOutcome::Claimed(claim)) => {
                        idle = false;
                        let origin = config
                            .matches_destination(&claim.destination_id, &claim.destination_url)
                            .map(|url| url.origin().ascii_serialization());
                        let task = tasks.spawn(deliver(pool.clone(), Arc::clone(&config), claim));
                        if let Some(origin) = origin {
                            in_flight.insert(task.id(), origin);
                        }
                    }
                    Ok(ClaimOutcome::Closed) => idle = false,
                    Ok(ClaimOutcome::Deferred(receiver)) => {
                        idle = false;
                        deferred_receivers.push(receiver);
                    }
                    Ok(ClaimOutcome::Idle) => break,
                    Err(error) => {
                        log_database_error(&error);
                        idle_delay = POLL_INTERVAL;
                        timer.reset_after(DATABASE_RETRY_DELAY);
                        continue 'poll;
                    }
                }
            }
            if idle {
                timer.reset_after(idle_delay);
                idle_delay = (idle_delay * 2).min(MAX_IDLE_POLL_INTERVAL);
            } else {
                idle_delay = POLL_INTERVAL;
            }
        }
        while let Some(result) = tasks.join_next().await {
            if result.is_err() {
                tracing::warn!("webhook task stopped before writing its outcome");
            }
        }
    });
}

fn saturated_destinations<'a>(
    groups: &'a HashMap<String, Vec<String>>,
    in_flight: &HashMap<Id, String>,
) -> &'a [String] {
    // With multiple configured origins, keep the last slot for a different
    // receiver when one origin already owns the other three.
    if groups.len() < 2 || in_flight.len() != MAX_IN_FLIGHT - 1 {
        return &[];
    }
    let origin = in_flight.values().next().expect("three active deliveries");
    if in_flight.values().all(|value| value == origin) {
        groups.get(origin).map_or(&[], Vec::as_slice)
    } else {
        &[]
    }
}

async fn deliver(pool: db::PgPool, config: Arc<WebhookConfig>, claim: Claim) {
    let span = if claim.is_workflow {
        tracing::info_span!("workflow_webhook_delivery", workflow_run_id = %claim.subject_id)
    } else {
        work_span(
            "webhook_delivery", &claim.subject_id, claim.trace_id.as_deref(), claim.admission_span_id.as_deref(),
        )
    };
    async {
        let started = Instant::now();
        let result = send(&config, &claim).await;
        match gateway_webhooks::finish(&pool, &claim, result).await {
            Ok(true) => tracing::debug!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                attempt = claim.attempt,
                "webhook delivery cycle finished"
            ),
            Ok(false) => tracing::debug!(
                attempt = claim.attempt,
                "webhook result ignored after the claim was resolved or replaced"
            ),
            Err(error) => log_database_error(&error),
        }
    }.instrument(span).await;
}

async fn send(config: &WebhookConfig, claim: &Claim) -> DeliveryResult {
    let Some(url) = config.matches_destination(&claim.destination_id, &claim.destination_url)
    else {
        return DeliveryResult::DestinationUnavailable;
    };
    let timestamp = chrono::Utc::now().timestamp().to_string();
    let response = config
        .client
        .post(url.clone())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("webhook-id", &claim.id)
        .header("webhook-timestamp", &timestamp)
        .header("webhook-signature", config.signature(claim, &timestamp))
        .body(claim.payload.clone())
        .send()
        .await;
    let backoff = 1_000 * (1 << (claim.tries_in_cycle - 1)) + rand::random::<i32>().rem_euclid(250);
    let Ok(response) = response else {
        return DeliveryResult::NetworkError {
            retry_after_ms: backoff,
        };
    };
    let status = response.status();
    let code = status.as_u16() as i16;
    if status.is_success() {
        return DeliveryResult::Delivered(code);
    }
    let retryable = status.is_server_error() || matches!(code, 408 | 425 | 429);
    let requested = if retryable {
        retry_after::delay_ms(response.headers(), SystemTime::now())
    } else {
        0
    };
    let receiver_wait = if requested > 0 { requested } else { OVERLOAD_COOLDOWN_MS };
    DeliveryResult::HttpError {
        status: code,
        retry_after_ms: retryable.then_some(backoff.max(requested)),
        receiver_cooldown_ms: matches!(code, 429 | 503).then_some(receiver_wait),
    }
}

fn log_database_error(error: &sqlx::Error) {
    tracing::warn!(sqlstate = ?error.as_database_error().and_then(|error| error.code()), "webhook worker database operation failed");
}
