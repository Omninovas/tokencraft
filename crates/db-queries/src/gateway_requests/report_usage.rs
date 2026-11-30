use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

use super::RequestScope;

pub struct UsageFilter<'a> {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub alternate_model: Option<&'a str>,
    pub app_ref: Option<&'a str>,
    pub api_key_ref: Option<&'a str>,
    pub credential_id: Option<&'a str>,
    pub group_by: &'a str,
    pub after: Option<&'a str>,
    pub after_unattributed: bool,
}

pub struct UsageRow {
    pub group_key: Option<String>,
    pub key_label: Option<String>,
    pub is_total: bool,
    pub requests: i64,
    pub succeeded: i64,
    pub canceled: i64,
    pub failed: i64,
    pub awaiting_reconciliation: i64,
    pub in_progress: i64,
    pub provider_requests: i64,
    pub completed_outputs: i64,
    pub estimated_usd_nanos: String,
    pub in_progress_estimated_usd_nanos: String,
    pub mock_reported_usd_nanos: String,
    pub provider_reported_usd_nanos: Option<String>,
    pub provider_reports_missing_cost: i64,
    pub provider_charges: sqlx::types::Json<Vec<UsageChargeTotal>>,
    pub supplier_settled_usd_nanos: Option<String>,
    pub supplier_settled_requests: i64,
    pub provider_input_tokens: Option<i64>,
    pub provider_output_tokens: Option<i64>,
    pub avg_success_latency_ms: Option<i64>,
}

#[derive(serde::Deserialize)]
pub struct UsageChargeTotal {
    pub provider: String,
    pub unit: String,
    pub quantity: String,
    pub observations: i64,
}

pub async fn report_usage<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    filter: UsageFilter<'_>,
    limit: i64,
) -> sqlx::Result<Vec<UsageRow>> {
    // Keep client and project credential equality visible to generic prepared plans.
    macro_rules! select_usage {
        ($client_filter:literal, $credential_filter:literal) => {
            sqlx::query_as!(
                UsageRow,
                r#"WITH scoped_requests AS NOT MATERIALIZED (
            SELECT r.id, r.account_id, r.provider, r.model, r.client_ref, r.app_ref, r.actor_id, r.adapter,
                   r.estimated_usd_nanos, r.created_at, r.succeeded_at, r.canceled_at, r.failed_at, r.uncertain_at
            FROM gateway_requests r
            WHERE r.account_id = $1 AND r.project_id = $2 AND r.created_at >= $3 AND r.created_at < $4
              AND "# + $client_filter + r#"
              AND ($6::text IS NULL OR r.provider = $6)
              AND ($7::text IS NULL OR r.model IN ($7, $12::text))
              AND ($11::text IS NULL OR r.app_ref = $11)
              AND ($13::text IS NULL OR r.actor_id = $13)
              AND "# + $credential_filter + r#"
          ), settlement_probe AS MATERIALIZED (
            -- Small ledgers can be read once. A full probe keeps the indexed lookup per request.
            SELECT s.request_id, s.revision, s.amount_usd_nanos
            FROM gateway_supplier_settlements s JOIN scoped_requests r ON r.id = s.request_id
            LIMIT 1024
          ), settlement_probe_full AS MATERIALIZED (
            SELECT count(*) = 1024 AS use_index FROM settlement_probe
          ), latest_settlement AS (
            SELECT DISTINCT ON (s.request_id) s.request_id, s.amount_usd_nanos
            FROM settlement_probe s WHERE NOT (SELECT use_index FROM settlement_probe_full)
            ORDER BY s.request_id, s.revision DESC
          ), activity AS (
            SELECT CASE $8::text
                   WHEN 'provider' THEN r.provider
                   WHEN 'model' THEN r.model
                   WHEN 'client' THEN r.client_ref
                   WHEN 'app' THEN r.app_ref
                   WHEN 'api_key' THEN CASE WHEN left(r.actor_id, 4) IN ('svc_', 'key_') THEN r.actor_id END
                   WHEN 'day' THEN to_char(r.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')
                 END AS group_key,
                 r.estimated_usd_nanos, r.succeeded_at, r.canceled_at, r.created_at, r.failed_at, r.uncertain_at,
                 r.provider, u.charge_unit, u.charge_quantity,
                 r.adapter <> 'mock' AS provider_request,
                 u.mock_reported, u.provider_reported, u.provider_reports_missing_cost, u.output_count,
                 u.input_tokens, u.output_tokens,
                 CASE WHEN (SELECT use_index FROM settlement_probe_full) THEN (
                   SELECT amount_usd_nanos FROM gateway_supplier_settlements
                   WHERE request_id = r.id ORDER BY revision DESC LIMIT 1
                 ) ELSE settled.amount_usd_nanos END AS supplier_settled
            FROM scoped_requests r
            LEFT JOIN LATERAL (
              SELECT sum(o.amount_usd_nanos) FILTER (WHERE o.source = 'mock_provider') AS mock_reported,
                     sum(o.amount_usd_nanos) FILTER (
                         WHERE o.source NOT IN ('mock_provider', 'connector_charge')) AS provider_reported,
                     count(*) FILTER (WHERE o.source NOT IN ('mock_provider', 'connector_charge')
                         AND o.amount_usd_nanos IS NULL) AS provider_reports_missing_cost,
                     sum(o.output_count) FILTER (WHERE o.source <> 'connector_charge') AS output_count,
                     sum(o.input_tokens) FILTER (WHERE o.source <> 'connector_charge') AS input_tokens,
                     sum(o.output_tokens) FILTER (WHERE o.source <> 'connector_charge') AS output_tokens,
                     max(o.charge_unit) FILTER (
                         WHERE o.attempt_number = 1 AND o.source = 'connector_charge') AS charge_unit,
                     max(o.charge_quantity) FILTER (
                         WHERE o.attempt_number = 1 AND o.source = 'connector_charge') AS charge_quantity
              FROM gateway_usage_observations o
              WHERE o.account_id = r.account_id AND o.request_id = r.id
            ) u ON true
            LEFT JOIN latest_settlement settled ON settled.request_id = r.id
          ), totals AS (
            SELECT group_key, GROUPING(group_key) = 1 AS is_total,
              count(*) AS requests,
              count(succeeded_at) AS succeeded,
              count(canceled_at) AS canceled,
              count(failed_at) AS failed,
              count(uncertain_at) AS awaiting_reconciliation,
              count(*) FILTER (WHERE num_nonnulls(succeeded_at, canceled_at, failed_at, uncertain_at) = 0) AS in_progress,
              count(*) FILTER (WHERE provider_request) AS provider_requests,
              coalesce(sum(output_count), 0)::bigint AS completed_outputs,
              coalesce(sum(estimated_usd_nanos), 0)::text AS estimated_usd_nanos,
              coalesce(sum(estimated_usd_nanos)
                FILTER (WHERE num_nonnulls(succeeded_at, canceled_at, failed_at, uncertain_at) = 0), 0)::text AS in_progress_estimated_usd_nanos,
              coalesce(sum(mock_reported), 0)::text AS mock_reported_usd_nanos,
              sum(provider_reported)::text AS provider_reported_usd_nanos,
              sum(supplier_settled)::text AS supplier_settled_usd_nanos,
              count(supplier_settled) AS supplier_settled_requests,
              coalesce(sum(provider_reports_missing_cost), 0)::bigint AS provider_reports_missing_cost,
              sum(input_tokens)::bigint AS provider_input_tokens,
              sum(output_tokens)::bigint AS provider_output_tokens,
              round(avg(extract(epoch FROM succeeded_at - created_at) * 1000))::bigint AS avg_success_latency_ms
            FROM activity GROUP BY GROUPING SETS ((), (group_key))
          ), page AS (
            SELECT * FROM totals
            WHERE is_total OR CASE WHEN $15 THEN group_key IS NOT NULL
                                   ELSE $9::text IS NULL OR group_key COLLATE "C" > $9 END
            ORDER BY is_total DESC, group_key COLLATE "C" NULLS FIRST LIMIT $10
          ), charges_by_unit AS (
            -- Keep every charge in the grand total and build breakdowns for this page.
            SELECT page.group_key, GROUPING(page.group_key) = 1 AS is_total, a.provider, a.charge_unit,
                   sum(a.charge_quantity)::text AS quantity, count(*) AS observations
            FROM activity a
            LEFT JOIN page ON NOT page.is_total
              AND (page.group_key IS NULL) = (a.group_key IS NULL)
              AND coalesce(page.group_key, '') = coalesce(a.group_key, '')
            WHERE a.charge_unit IS NOT NULL
            GROUP BY GROUPING SETS ((a.provider, a.charge_unit),
                                    (page.group_key, page.is_total, a.provider, a.charge_unit))
            HAVING GROUPING(page.group_key) = 1 OR page.is_total IS FALSE
          ), charges AS (
            SELECT group_key, is_total,
                   jsonb_agg(jsonb_build_object('provider', provider, 'unit', charge_unit,
                     'quantity', quantity, 'observations', observations) ORDER BY provider, charge_unit) AS metrics
            FROM charges_by_unit GROUP BY group_key, is_total
          )
          SELECT totals.group_key AS "group_key?", totals.is_total AS "is_total!", requests AS "requests!",
            CASE WHEN $8 = 'api_key' THEN coalesce(
              (SELECT name FROM gateway_service_principals WHERE account_id = $1 AND project_id = $2 AND id = totals.group_key),
              (SELECT title FROM api_keys WHERE account_id = $1 AND id = totals.group_key)
            ) END AS key_label,
            succeeded AS "succeeded!", canceled AS "canceled!", failed AS "failed!",
            awaiting_reconciliation AS "awaiting_reconciliation!", in_progress AS "in_progress!",
            provider_requests AS "provider_requests!",
            completed_outputs AS "completed_outputs!",
            estimated_usd_nanos AS "estimated_usd_nanos!",
            in_progress_estimated_usd_nanos AS "in_progress_estimated_usd_nanos!",
            mock_reported_usd_nanos AS "mock_reported_usd_nanos!",
            provider_reported_usd_nanos, provider_reports_missing_cost AS "provider_reports_missing_cost!",
            coalesce(charges.metrics, '[]'::jsonb) AS "provider_charges!: sqlx::types::Json<Vec<UsageChargeTotal>>",
            supplier_settled_usd_nanos, supplier_settled_requests AS "supplier_settled_requests!",
            provider_input_tokens, provider_output_tokens, avg_success_latency_ms
          FROM page totals LEFT JOIN charges ON charges.is_total = totals.is_total
            AND charges.group_key IS NOT DISTINCT FROM totals.group_key
          ORDER BY totals.is_total DESC, totals.group_key COLLATE "C" NULLS FIRST"#,
                scope.account.as_str(),
                scope.project.as_str(),
                filter.from,
                filter.to,
                scope.client_ref,
                filter.provider,
                filter.model,
                filter.group_by,
                filter.after,
                limit,
                filter.app_ref,
                filter.alternate_model,
                filter.api_key_ref,
                filter.credential_id,
                filter.after_unattributed,
            )
            .fetch_all(exec)
            .await
        };
    }
    // Legacy account keys are the request actor, even on rows without an admitting key ID.
    let project_credential = filter
        .credential_id
        .is_some_and(|id| !id.starts_with("key_"));
    match (scope.client_ref.is_some(), project_credential) {
        (true, true) => select_usage!("r.client_ref = $5", "r.admitting_key_id = $14"),
        (false, true) => select_usage!("$5::text IS NULL", "r.admitting_key_id = $14"),
        (true, false) => select_usage!(
            "r.client_ref = $5",
            "($14::text IS NULL OR r.actor_id = $14)"
        ),
        (false, false) => select_usage!(
            "$5::text IS NULL",
            "($14::text IS NULL OR r.actor_id = $14)"
        ),
    }
}
