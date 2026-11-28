use chrono::{DateTime, Utc};
use ids::GatewayWebhookDeliveryId;
use serde::Serialize;
use sqlx::{PgExecutor, Postgres, Transaction};

use crate::gateway_requests::RequestScope;

use super::queue::MAX_ATTEMPTS;

#[derive(Serialize)]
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
    sqlx::query_as!(
        Delivery,
        "SELECT d.id, d.request_id, d.workflow_run_id, s.id AS subscription_id, d.event_type, d.state,
           d.occurred_at, d.available_at, d.finished_at, d.attempt_count, d.redrive_version, d.last_error,
           c.available_after AS \"receiver_available_after?\",
           CASE WHEN d.state = 'pending' AND s.revoked_at IS NULL
                      AND d.attempt_count - d.attempt_baseline < $6
                      AND greatest(d.available_at, c.available_after, statement_timestamp()) < d.deadline_at
                THEN greatest(d.available_at, c.available_after) END AS \"next_attempt_at?\"
         FROM gateway_webhook_deliveries d
           LEFT JOIN gateway_requests r ON r.id = d.request_id
           LEFT JOIN workflow_runs w ON w.id = d.workflow_run_id
           JOIN gateway_webhook_subscriptions s ON s.id = coalesce(r.webhook_subscription_id, w.webhook_subscription_id)
           LEFT JOIN gateway_webhook_cooldowns c
             ON d.state = 'pending' AND s.revoked_at IS NULL AND c.available_after > statement_timestamp()
               AND c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
         WHERE s.account_id = $1 AND s.project_id = $2 AND ($3::text IS NULL OR d.id = $3)
           AND ($4::text IS NULL OR d.id < $4)
         ORDER BY d.id DESC LIMIT $5",
        scope.account.as_str(), scope.project.as_str(), id.map(GatewayWebhookDeliveryId::as_str),
        before.map(GatewayWebhookDeliveryId::as_str), limit, MAX_ATTEMPTS,
    )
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
    // A second statement sees the receipt after a concurrent redrive commits.
    let replay = sqlx::query_scalar!(
        r#"SELECT EXISTS (
            SELECT 1 FROM gateway_webhook_deliveries d
            LEFT JOIN gateway_requests r ON r.id = d.request_id
            LEFT JOIN workflow_runs w ON w.id = d.workflow_run_id
            JOIN gateway_webhook_subscriptions s ON s.id = coalesce(r.webhook_subscription_id, w.webhook_subscription_id)
            WHERE s.account_id = $1 AND s.project_id = $2 AND d.id = $3
              AND d.redrive_version - 1 = $4 AND d.redrive_receipt_digest = $5
        ) AS "replay!""#,
        scope.account.as_str(), scope.project.as_str(), delivery.as_str(), receipt.expected_version, receipt.digest,
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(if replay { RedriveOutcome::Replay } else { RedriveOutcome::Conflict })
}
