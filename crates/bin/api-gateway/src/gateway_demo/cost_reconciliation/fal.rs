use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{Client, StatusCode, Url, header};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};

use super::super::providers::{ProviderRuntime, QueueConnector};
use super::super::retry_after;

const ENDPOINT: &str = "https://api.fal.ai/v1/models/billing-events";
const MAX_PAGE_BYTES: usize = 512 * 1024;
const PAGE_LIMIT: usize = 5;
const DEFAULT_COOLDOWN_MS: i32 = 30_000;

pub(super) enum BillingLookup {
    Complete(HashMap<String, BillingRows>),
    Deferred(DateTime<Utc>),
    RateLimited(i32),
}

pub(super) async fn retry_at(pool: &db::PgPool) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar(
        "SELECT fal_retry_at FROM gateway_cost_reconciliation_backfill
         WHERE fal_retry_at > statement_timestamp()",
    )
    .fetch_optional(pool)
    .await
}

pub(super) async fn extend_cooldown(pool: &db::PgPool, delay_ms: i32) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar(
        "UPDATE gateway_cost_reconciliation_backfill
         SET fal_retry_at = greatest(fal_retry_at, clock_timestamp() + $1::integer * interval '1 millisecond'),
             fal_checked_at = greatest(fal_checked_at, clock_timestamp()),
             fal_healthy = false
         RETURNING fal_retry_at",
    )
    .bind(delay_ms)
    .fetch_one(pool)
    .await
}

pub(in super::super) struct FalBilling {
    pub(super) connector: QueueConnector,
    endpoint: Url,
    authorization: header::HeaderValue,
    client: Client,
}

impl FalBilling {
    pub(in super::super) fn load(
        environment: &config::Environment,
        providers: Option<&ProviderRuntime>,
    ) -> Result<Option<Self>> {
        let binding = std::env::var("TOKENCRAFT_FAL_BILLING_BINDING").ok();
        let key = std::env::var("TOKENCRAFT_FAL_BILLING_KEY").ok();
        let override_url = std::env::var("TOKENCRAFT_FAL_BILLING_DEV_URL").ok();
        let (binding, key) = match (binding, key) {
            (None, None) if override_url.is_none() => return Ok(None),
            (Some(binding), Some(key)) => (binding, key),
            _ => anyhow::bail!("fal reconciliation requires a managed binding and billing key"),
        };
        let connector = providers
            .and_then(|runtime| runtime.managed_queue_binding(&binding))
            .context("fal reconciliation requires an existing managed connector binding")?
            .clone();
        anyhow::ensure!(
            !connector.billing_evidence.enabled(),
            "configure one billing driver for a connector binding"
        );
        anyhow::ensure!(
            !key.is_empty() && key.len() <= 512,
            "invalid fal billing key"
        );
        let mut authorization = header::HeaderValue::from_str(&format!("Key {key}"))
            .ok()
            .context("invalid fal billing key")?;
        authorization.set_sensitive(true);
        let endpoint = override_url
            .as_deref()
            .unwrap_or(ENDPOINT)
            .parse::<Url>()
            .ok()
            .context("invalid fal billing endpoint")?;
        if override_url.is_some() {
            anyhow::ensure!(
                environment.is_dev()
                    && endpoint.scheme() == "http"
                    && matches!(endpoint.host_str(), Some("127.0.0.1" | "[::1]"))
                    && endpoint.username().is_empty()
                    && endpoint.password().is_none()
                    && endpoint.query().is_none()
                    && endpoint.fragment().is_none(),
                "fal billing override requires a development loopback endpoint"
            );
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(6))
            .build()?;
        Ok(Some(Self {
            connector,
            endpoint,
            authorization,
            client,
        }))
    }

    pub(super) async fn lookup(
        &self,
        pool: &db::PgPool,
        ids: &[&str],
        oldest: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<BillingLookup> {
        let start = (oldest - TimeDelta::hours(12)).max(now - TimeDelta::days(89));
        let end = now + TimeDelta::minutes(1);
        let ids_filter = ids.join(",");
        let ids = ids.iter().copied().collect::<HashSet<_>>();
        let mut cursor: Option<String> = None;
        let mut used_cursors = HashSet::new();
        let mut charges = HashMap::<String, BillingRows>::new();
        for _ in 0..PAGE_LIMIT {
            if let Some(until) = retry_at(pool).await? {
                return Ok(BillingLookup::Deferred(until));
            }
            let mut url = self.endpoint.clone();
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("request_id", &ids_filter)
                    .append_pair("start", &start.to_rfc3339())
                    .append_pair("end", &end.to_rfc3339())
                    .append_pair("limit", "100");
                if let Some(cursor) = &cursor {
                    query.append_pair("cursor", cursor);
                }
            }
            let mut response = self
                .client
                .get(url)
                .header(header::AUTHORIZATION, self.authorization.clone())
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("fal billing transport failed"))?;
            if matches!(
                response.status(),
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            ) {
                let delay = retry_after::delay_ms(response.headers(), SystemTime::now());
                let delay = if delay > 0 { delay } else { DEFAULT_COOLDOWN_MS };
                return Ok(BillingLookup::RateLimited(delay));
            }
            anyhow::ensure!(
                response.status().is_success(),
                "fal billing status {}",
                response.status()
            );
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("fal billing response interrupted"))?
            {
                anyhow::ensure!(
                    chunk.len() <= MAX_PAGE_BYTES - bytes.len(),
                    "fal billing response too large"
                );
                bytes.extend_from_slice(&chunk);
            }
            let page: Page =
                serde_json::from_slice(&bytes).context("invalid fal billing response")?;
            anyhow::ensure!(
                page.billing_events.len() <= 100,
                "fal billing page exceeds requested limit"
            );
            for row in page.billing_events {
                let id = row
                    .get("request_id")
                    .and_then(Value::as_str)
                    .filter(|id| ids.contains(id))
                    .context("unexpected fal billing request ID")?
                    .to_owned();
                let observed = serde_json::from_value::<Row>(row)
                    .map_err(anyhow::Error::from)
                    .and_then(|row| row.normalize(start, end));
                let record = charges.entry(id).or_default();
                match (record, observed) {
                    (BillingRows::Complete(rows), Ok(charge)) if !rows.contains(&charge) => {
                        rows.push(charge)
                    }
                    (record, Err(_)) => *record = BillingRows::Malformed,
                    _ => {}
                }
            }
            match (page.has_more, page.next_cursor) {
                (false, None) => return Ok(BillingLookup::Complete(charges)),
                (true, Some(next))
                    if !next.is_empty()
                        && next.len() <= 1024
                        && used_cursors.insert(next.clone()) =>
                {
                    cursor = Some(next);
                }
                _ => anyhow::bail!("invalid fal billing cursor"),
            }
        }
        anyhow::bail!("fal billing pagination exceeded the read limit")
    }
}

pub(super) enum BillingRows {
    Complete(Vec<Charge>),
    Malformed,
}

impl Default for BillingRows {
    fn default() -> Self {
        Self::Complete(Vec::new())
    }
}

#[derive(Deserialize)]
struct Page {
    billing_events: Vec<Value>,
    has_more: bool,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Row {
    endpoint_id: String,
    timestamp: DateTime<Utc>,
    cost_estimate_nano_usd: i64,
    unit: String,
    output_units: Number,
    unit_price: Number,
    percent_discount: Option<Number>,
    cost_subtotal: Option<Number>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Charge {
    pub endpoint_id: String,
    pub timestamp: DateTime<Utc>,
    #[serde(serialize_with = "serialize_amount")]
    pub amount_usd_nanos: i64,
    pub(super) unit: String,
    pub(super) output_units: String,
    pub(super) unit_price_usd: String,
    percent_discount: Option<String>,
    cost_subtotal_usd: Option<String>,
}

impl Row {
    fn normalize(self, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<Charge> {
        anyhow::ensure!(
            self.endpoint_id.len() <= 160
                && !self.endpoint_id.is_empty()
                && self.unit.len() <= 64
                && !self.unit.is_empty()
                && self.cost_estimate_nano_usd >= 0
                && (start..end).contains(&self.timestamp),
            "invalid fal billing row"
        );
        Ok(Charge {
            endpoint_id: self.endpoint_id,
            timestamp: self.timestamp,
            amount_usd_nanos: self.cost_estimate_nano_usd,
            unit: self.unit,
            output_units: exact_decimal(&self.output_units)?,
            unit_price_usd: exact_decimal(&self.unit_price)?,
            percent_discount: self
                .percent_discount
                .as_ref()
                .map(exact_decimal)
                .transpose()?,
            cost_subtotal_usd: self.cost_subtotal.as_ref().map(exact_decimal).transpose()?,
        })
    }
}

fn serialize_amount<S: serde::Serializer>(amount: &i64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&amount.to_string())
}

fn exact_decimal(value: &Number) -> Result<String> {
    let raw = value.as_str();
    anyhow::ensure!(
        raw.len() <= 64
            && raw.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && raw
                .parse::<f64>()
                .is_ok_and(|value| value.is_finite() && value >= 0.0),
        "invalid fal billing decimal"
    );
    // Validation checks magnitude. Keep the original decimal token for audit and future metering.
    Ok(raw.to_owned())
}

pub(super) fn valid_handle(handle: &str) -> bool {
    !handle.is_empty()
        && handle.len() <= 160
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_exact_fal_quantities_and_large_integer_charge() {
        let row: Row = serde_json::from_str(
            r#"{
            "request_id":"abc", "endpoint_id":"fal-ai/model",
            "timestamp":"2026-01-01T00:00:01Z", "cost_estimate_nano_usd":9007199254740993,
            "unit":"megapixel", "output_units":1.123456789123456789,
            "unit_price":0.035, "percent_discount":0
        }"#,
        )
        .unwrap();
        let charge = row
            .normalize(
                "2026-01-01T00:00:00Z".parse().unwrap(),
                "2026-01-01T01:00:00Z".parse().unwrap(),
            )
            .unwrap();
        assert_eq!(charge.amount_usd_nanos, 9_007_199_254_740_993);
        assert_eq!(charge.output_units, "1.123456789123456789");
        assert_eq!(charge.percent_discount.as_deref(), Some("0"));
        assert!(!valid_handle("abc,other"));
    }
}
