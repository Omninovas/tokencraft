use chrono::{DateTime, Utc};
use ids::GatewayWebhookDeliveryId;
use serde::Serialize;
use sqlx::{PgExecutor, Postgres, QueryBuilder, Transaction};

use crate::gateway_requests::RequestScope;

use super::queue::MAX_ATTEMPTS;

#[derive(Serialize, sqlx::FromRow)]
pub struct Delivery {
    pub id: String,
    pub request_id: Option<String>,
    pub workflow_run_id: Option<String>,
    pub subscription_id: String,
    pub event_type: String,
    pub state: String,
    pub occurred_at: DateTime<Utc>,
    pub available_at: DateTime<Utc>,
    pub receiver_available_after: Option<DateTime<Utc>>,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub attempt_count: i32,
    pub redrive_version: i32,
    pub last_error: Option<String>,
}

pub async fn deliveries<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    id: Option<&GatewayWebhookDeliveryId>,
    before: Option<&GatewayWebhookDeliveryId>,
    limit: i64,
) -> sqlx::Result<Vec<Delivery>> {
    // Scoped index order drives the page. Bound each joined lookup so the
    // planner can stop at the page limit, even for a generic prepared plan.
    // The single-element array keeps the project column in the sort prefix.
    let mut query = QueryBuilder::new(
        "SELECT d.id, d.request_id, d.workflow_run_id, s.id AS subscription_id, d.event_type, d.state,
           d.occurred_at, d.available_at, d.finished_at, d.attempt_count, d.redrive_version, d.last_error,
           c.available_after AS receiver_available_after,
           CASE WHEN d.state = 'pending' AND s.revoked_at IS NULL
                      AND d.attempt_count - d.attempt_baseline < ",
    );
    query
        .push_bind(MAX_ATTEMPTS)
        .push(
            " AND greatest(d.available_at, c.available_after, statement_timestamp()) < d.deadline_at
                THEN greatest(d.available_at, c.available_after) END AS next_attempt_at
         FROM gateway_webhook_deliveries d
           JOIN LATERAL (
             SELECT s.id, s.revoked_at, s.destination_url FROM gateway_webhook_subscriptions s
             WHERE s.id = coalesce(
                 (SELECT r.webhook_subscription_id FROM gateway_requests r WHERE r.id = d.request_id),
                 (SELECT w.webhook_subscription_id FROM workflow_runs w WHERE w.id = d.workflow_run_id)
             )
               AND s.project_id = d.project_id AND s.account_id = ",
        )
        .push_bind(scope.account.as_str())
        .push(
            " LIMIT 1
           ) s ON true
           LEFT JOIN LATERAL (
             SELECT c.available_after FROM gateway_webhook_cooldowns c
             WHERE d.state = 'pending' AND s.revoked_at IS NULL AND c.available_after > statement_timestamp()
               AND c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
             LIMIT 1
           ) c ON true
         WHERE d.project_id = ANY(ARRAY[",
        )
        .push_bind(scope.project.as_str())
        .push("])");
    if let Some(id) = id {
        query.push(" AND d.id = ").push_bind(id.as_str());
    }
    if let Some(before) = before {
        query.push(" AND d.id < ").push_bind(before.as_str());
    }
    query
        .push(" ORDER BY d.project_id, d.id DESC LIMIT ")
        .push_bind(limit)
        .build_query_as()
        .fetch_all(exec)
        .await
}

#[derive(Serialize)]
pub struct DeliveryAttempt {
    pub number: i32,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub outcome: Option<String>,
    pub http_status: Option<i16>,
}

pub async fn attempts<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    delivery: &GatewayWebhookDeliveryId,
) -> sqlx::Result<Vec<DeliveryAttempt>> {
    sqlx::query_as!(
        DeliveryAttempt,
        "SELECT a.number, a.started_at, a.finished_at, a.outcome, a.http_status
         FROM gateway_webhook_attempts a JOIN gateway_webhook_deliveries d ON d.id = a.delivery_id
           LEFT JOIN gateway_requests r ON r.id = d.request_id
           LEFT JOIN workflow_runs w ON w.id = d.workflow_run_id
           JOIN gateway_webhook_subscriptions s ON s.id = coalesce(r.webhook_subscription_id, w.webhook_subscription_id)
         WHERE s.account_id = $1 AND s.project_id = $2 AND a.delivery_id = $3
         ORDER BY a.number DESC LIMIT 50",
        scope.account.as_str(),
        scope.project.as_str(),
        delivery.as_str(),
    )
    .fetch_all(exec)
    .await
}

pub struct RedriveReceipt<'a> {
    pub expected_version: i32,
    pub digest: &'a [u8],
}

pub enum RedriveOutcome {
    Queued,
    Replay,
    Conflict,
}

pub async fn redrive(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    delivery: &GatewayWebhookDeliveryId,
    receipt: Option<RedriveReceipt<'_>>,
) -> sqlx::Result<RedriveOutcome> {
    let res = sqlx::query!(
        "UPDATE gateway_webhook_deliveries d
         SET state = 'pending', attempt_baseline = attempt_count, available_at = clock_timestamp(),
             deadline_at = clock_timestamp() + interval '15 minutes', finished_at = NULL, last_error = NULL,
             redrive_version = redrive_version + 1, redrive_receipt_digest = $5
         WHERE d.id = $3 AND d.state = 'dead'
           AND ($4::int IS NULL OR (d.redrive_version = $4 AND d.redrive_receipt_digest IS DISTINCT FROM $5))
           AND EXISTS (
             SELECT 1 FROM gateway_webhook_subscriptions s
             WHERE s.id = coalesce(
                 (SELECT r.webhook_subscription_id FROM gateway_requests r WHERE r.id = d.request_id),
                 (SELECT w.webhook_subscription_id FROM workflow_runs w WHERE w.id = d.workflow_run_id)
             )
               AND s.account_id = $1 AND s.project_id = $2
               AND s.revoked_at IS NULL
             FOR SHARE OF s
         )",
        scope.account.as_str(), scope.project.as_str(), delivery.as_str(),
        receipt.as_ref().map(|value| value.expected_version), receipt.as_ref().map(|value| value.digest),
    )
    .execute(&mut **tx)
    .await?;
    if res.rows_affected() == 1 {
        return Ok(RedriveOutcome::Queued);
    }
    let Some(receipt) = receipt else { return Ok(RedriveOutcome::Conflict) };
    // Lock the current receipt through the administrator recheck and commit.
    let replay = sqlx::query_scalar::<_, bool>(
        "SELECT true FROM gateway_webhook_deliveries d
            LEFT JOIN gateway_requests r ON r.id = d.request_id
            LEFT JOIN workflow_runs w ON w.id = d.workflow_run_id
            JOIN gateway_webhook_subscriptions s ON s.id = coalesce(r.webhook_subscription_id, w.webhook_subscription_id)
            WHERE s.account_id = $1 AND s.project_id = $2 AND d.id = $3
              AND d.redrive_version - 1 = $4 AND d.redrive_receipt_digest = $5
            FOR SHARE OF d",
    )
    .bind(scope.account.as_str())
    .bind(scope.project.as_str())
    .bind(delivery.as_str())
    .bind(receipt.expected_version)
    .bind(receipt.digest)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(if replay.is_some() { RedriveOutcome::Replay } else { RedriveOutcome::Conflict })
}
