use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::catalog::digest;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct Capabilities {
    #[serde(default)]
    pub inline: bool,
    #[serde(default)]
    pub lookup: bool,
}

impl Capabilities {
    pub fn enabled(self) -> bool {
        self.inline || self.lookup
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct Meter {
    pub unit: String,
    pub quantity: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::gateway_demo) enum Measurement {
    Charge {
        amount_usd_nanos: String,
        finality: Finality,
    },
    NativeCharge {
        unit: String,
        quantity: String,
    },
    Usage {
        meters: Vec<Meter>,
    },
    Aggregate {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        amount_usd_nanos: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gateway_demo) enum Finality {
    Provisional,
    Final,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct Receipt {
    pub supplier_request_id: String,
    pub endpoint_id: String,
    pub evidence_id: String,
    pub observed_at: DateTime<Utc>,
    pub measurement: Measurement,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "receipt", rename_all = "snake_case")]
pub(in crate::gateway_demo) enum Observation {
    Report(Receipt),
    Invalid,
}

impl Receipt {
    pub fn valid(&self, endpoint: &str) -> bool {
        identifier(&self.supplier_request_id)
            && identifier(&self.evidence_id)
            && self.endpoint_id == endpoint
            && self.observed_at <= Utc::now() + chrono::TimeDelta::minutes(5)
            && match &self.measurement {
                Measurement::Charge {
                    amount_usd_nanos, ..
                } => amount(amount_usd_nanos).is_some(),
                Measurement::NativeCharge { unit, quantity } => valid_meter(unit, quantity),
                Measurement::Usage { meters } => {
                    (1..=32).contains(&meters.len())
                        && meters
                            .iter()
                            .all(|meter| valid_meter(&meter.unit, &meter.quantity))
                }
                Measurement::Aggregate {
                    start,
                    end,
                    amount_usd_nanos,
                } => start < end && end <= &self.observed_at && amount(amount_usd_nanos).is_some(),
            }
    }

    pub(super) fn final_amount(&self) -> Option<i64> {
        match &self.measurement {
            Measurement::Charge {
                amount_usd_nanos,
                finality: Finality::Final,
            } => amount(amount_usd_nanos),
            _ => None,
        }
    }
}

fn amount(raw: &str) -> Option<i64> {
    if raw.is_empty() || raw.len() > 19 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn identifier(raw: &str) -> bool {
    (1..=128).contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
}

fn valid_meter(unit: &str, quantity: &str) -> bool {
    unit.len() <= 64
        && identifier(unit)
        && (1..=64).contains(&quantity.len())
        && quantity.as_bytes()[0].is_ascii_digit()
        && quantity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && quantity.parse::<f64>().is_ok_and(|value| value.is_finite())
}

pub(in crate::gateway_demo) fn decode(raw: Value, endpoint: &str) -> Observation {
    match serde_json::from_value::<Receipt>(raw) {
        Ok(receipt) if receipt.valid(endpoint) => Observation::Report(receipt),
        _ => Observation::Invalid,
    }
}

pub(in crate::gateway_demo) async fn retain(
    pool: &db::PgPool,
    task: &db_queries::gateway_requests::queued_runs::ClaimedQueuePoll,
    observation: &Observation,
) -> sqlx::Result<()> {
    let value = json!(observation);
    let invalid = json!(Observation::Invalid);
    // A worker can preserve evidence only for the active lease and original binding.
    // After eight distinct reports, retain a single ambiguity marker for overflow.
    sqlx::query(
        "WITH locked_request AS MATERIALIZED (
            SELECT id FROM gateway_requests WHERE id = $1 FOR UPDATE
         ), active AS MATERIALIZED (
            SELECT p.request_id FROM locked_request r JOIN gateway_provider_runs p ON p.request_id = r.id
            WHERE p.lease_until = $2 AND p.binding_digest = $3 AND p.upstream_handle = $4 FOR UPDATE OF p
         ), seen AS (
            SELECT count(*) AS total, coalesce(bool_or(observation_digest = $5), false) AS duplicate
            FROM gateway_adapter_billing_observations WHERE request_id = $1
         )
         INSERT INTO gateway_adapter_billing_observations
            (request_id, binding_digest, connector_handle, observation_digest, evidence)
         SELECT request_id, $3, $4, CASE WHEN total < 8 THEN $5 ELSE $7 END,
            CASE WHEN total < 8 THEN $6::jsonb ELSE $8::jsonb END
         FROM active CROSS JOIN seen WHERE NOT duplicate
         ON CONFLICT (request_id, observation_digest) DO NOTHING",
    ).bind(task.request_id.as_str()).bind(task.lease).bind(&task.binding_digest)
        .bind(&task.handle).bind(digest(value.to_string())).bind(value)
        .bind(digest(invalid.to_string())).bind(invalid).execute(pool).await?;
    Ok(())
}
