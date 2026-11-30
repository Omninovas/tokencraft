use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use db::PgPool;
use db_queries::gateway_supplier_settlements::{self as settlements, NewPosting};
use ids::GatewayRequestId;
use serde_json::{Value, json};

use super::catalog::digest;
use super::catalog_observations::json_number_with_scale;
use super::providers::ProviderRuntime;
use super::readiness::Readiness;

pub(super) mod adapter;
pub(super) mod admin;
mod fal;
pub(super) mod rate_verification;
pub(super) use fal::FalBilling;

const BATCH_LIMIT: i64 = 24;
const FAL_PAGINATION_TIMEOUT: Duration = Duration::from_secs(10);
const MISSING_AFTER: TimeDelta = TimeDelta::minutes(15);
const BILLING_WINDOW: TimeDelta = TimeDelta::days(88);

#[derive(sqlx::FromRow)]
struct Check {
    request_id: String,
    lease_version: i64,
    created_at: DateTime<Utc>,
    terminal_at: Option<DateTime<Utc>>,
    provider: String,
    adapter: String,
    estimated_usd_nanos: i64,
    binding_digest: Option<String>,
    upstream_model: Option<String>,
    upstream_handle: Option<String>,
    supplier_receipt: Option<String>,
    tenant_credential: bool,
    accepted: bool,
}

impl Check {
    fn fal_connector_handle(&self, source: &FalBilling, now: DateTime<Utc>) -> Option<&str> {
        (self.provider == "fal"
            && self.adapter == "connector_queue"
            && !self.tenant_credential
            && self.binding_digest.as_deref() == Some(source.connector.digest.as_str())
            && self.accepted
            && self.terminal_at.is_some()
            && now - self.created_at < BILLING_WINDOW)
            .then_some(self.upstream_handle.as_deref())
            .flatten()
            .filter(|handle| fal::valid_handle(handle))
    }
}

pub(super) fn spawn(
    pool: PgPool,
    source: Option<Arc<FalBilling>>,
    providers: Option<Arc<ProviderRuntime>>,
    readiness: Arc<Readiness>,
) {
    let tasks = readiness.tasks();
    tasks.spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(5));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while readiness.work_tick(&mut timer).await {
            if let Err(error) = tick(&pool, source.as_deref(), providers.as_deref()).await {
                tracing::warn!(sqlstate = ?error.as_database_error().and_then(|e| e.code()),
                    "supplier cost reconciliation tick failed");
            }
        }
    });
}

async fn tick(
    pool: &PgPool,
    source: Option<&FalBilling>,
    providers: Option<&ProviderRuntime>,
) -> sqlx::Result<()> {
    backfill(pool).await?;
    let checks = claim(pool).await?;
    let now = Utc::now();
    let (fal_checks, adapter_checks) = checks.into_iter().partition(|check| {
        source.is_some_and(|source| check.fal_connector_handle(source, now).is_some())
    });
    let (fal_result, adapter_result) = tokio::join!(
        async {
            match source {
                Some(source) => reconcile_fal(pool, source, fal_checks, now).await,
                None => Ok(None),
            }
        },
        reconcile_adapters(pool, providers, adapter_checks, now),
    );
    let source_health = fal_result?;
    adapter_result?;
    sqlx::query(
        "UPDATE gateway_cost_reconciliation_backfill SET worker_seen_at = clock_timestamp(),
         fal_checked_at = CASE WHEN $1::boolean IS NULL THEN fal_checked_at ELSE $2 END,
         fal_healthy = coalesce($1, fal_healthy)
         WHERE $1::boolean IS NULL OR (
             (fal_retry_at IS NULL OR fal_retry_at <= clock_timestamp())
             AND (fal_checked_at IS NULL OR fal_checked_at <= $2)
         )",
    )
    .bind(source_health)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

async fn reconcile_fal(
    pool: &PgPool,
    source: &FalBilling,
    checks: Vec<Check>,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<bool>> {
    if checks.is_empty() {
        return Ok(None);
    }
    if let Some(until) = fal::retry_at(pool).await? {
        defer_fal_checks(pool, &checks, until).await?;
        return Ok(None);
    }
    let receipts = resolve_receipts(source, &checks, now).await;
    let mut ids = HashSet::new();
    let mut duplicates = HashSet::new();
    for receipt in receipts.values() {
        if !ids.insert(receipt.as_str()) {
            duplicates.insert(receipt.as_str());
        }
    }
    let ids = ids
        .into_iter()
        .filter(|id| !duplicates.contains(id))
        .collect::<Vec<_>>();
    let (incoming, source_health) = if ids.is_empty() {
        (None, None)
    } else {
        let oldest = checks
            .iter()
            .filter(|check| receipts.contains_key(&check.request_id))
            .map(|check| check.created_at)
            .min()
            .unwrap_or(now);
        match tokio::time::timeout(FAL_PAGINATION_TIMEOUT, source.lookup(pool, &ids, oldest, now)).await {
            Ok(Ok(fal::BillingLookup::Complete(rows))) => (Some(rows), Some(true)),
            Ok(Ok(fal::BillingLookup::Deferred(until))) => {
                defer_fal_checks(pool, &checks, until).await?;
                return Ok(None);
            }
            Ok(Ok(fal::BillingLookup::RateLimited(delay))) => {
                let until = fal::extend_cooldown(pool, delay).await?;
                defer_fal_checks(pool, &checks, until).await?;
                return Ok(None);
            }
            _ => (None, Some(false)),
        }
    };
    if source_health == Some(false) {
        tracing::warn!("fal billing lookup failed; reconciliation will retry");
    }
    let mut first_error = None;
    for check in checks {
        let receipt = receipts.get(&check.request_id).map(String::as_str);
        let provider_result = receipt.map(|receipt| {
            if duplicates.contains(receipt) {
                return Err(BillingIssue::DuplicateReceipt);
            }
            match incoming.as_ref() {
                Some(rows) => match rows.get(receipt) {
                    Some(fal::BillingRows::Complete(charges)) => Ok(charges.as_slice()),
                    Some(fal::BillingRows::Malformed) => Err(BillingIssue::Malformed),
                    None => Ok(&[][..]),
                },
                None => Err(BillingIssue::LookupFailed),
            }
        });
        if let Err(error) = record(pool, &check, receipt, provider_result, true, None, now).await
        {
            first_error.get_or_insert(error);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(source_health)
}

async fn defer_fal_checks(pool: &PgPool, checks: &[Check], until: DateTime<Utc>) -> sqlx::Result<()> {
    let (requests, leases): (Vec<_>, Vec<_>) = checks
        .iter()
        .map(|check| (check.request_id.as_str(), check.lease_version))
        .unzip();
    sqlx::query(
        "UPDATE gateway_cost_reconciliation c SET next_check_at = $3
         FROM unnest($1::text[], $2::bigint[]) AS claimed(request_id, lease_version)
         WHERE c.request_id = claimed.request_id AND c.lease_version = claimed.lease_version",
    )
    .bind(&requests)
    .bind(&leases)
    .bind(until)
    .execute(pool)
    .await?;
    Ok(())
}

type AdapterLookup = Result<Option<adapter::Observation>, ()>;

async fn reconcile_adapters(
    pool: &PgPool,
    providers: Option<&ProviderRuntime>,
    checks: Vec<Check>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let mut lookups = tokio::task::JoinSet::new();
    for check in checks {
        let connector = (!check.tenant_credential && check.accepted && check.terminal_at.is_some())
            .then(|| {
                providers?
                    .billing_connector(check.binding_digest.as_deref()?)
                    .filter(|connector| connector.billing_evidence.lookup)
                    .cloned()
            })
            .flatten();
        lookups.spawn(async move {
            let evidence = match (&connector, &check.upstream_handle, &check.upstream_model) {
                (Some(connector), Some(handle), Some(endpoint)) => {
                    Some(connector.lookup_billing(handle, endpoint).await)
                }
                _ => None,
            };
            (check, evidence)
        });
    }
    let mut first_error = None;
    while let Some(result) = lookups.join_next().await {
        if let Ok((check, evidence)) = result {
            if let Err(error) = record(pool, &check, None, None, false, evidence, now).await {
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn resolve_receipts(
    source: &FalBilling,
    checks: &[Check],
    now: DateTime<Utc>,
) -> HashMap<String, String> {
    let mut receipts = HashMap::new();
    let mut lookups = tokio::task::JoinSet::new();
    for check in checks {
        let Some(handle) = check.fal_connector_handle(source, now) else {
            continue;
        };
        if let Some(receipt) = &check.supplier_receipt {
            receipts.insert(check.request_id.clone(), receipt.clone());
            continue;
        }
        let connector = source.connector.clone();
        let request = check.request_id.clone();
        let handle = handle.to_owned();
        // Bound the batch by the number of leased cases and the connector's read timeout.
        lookups.spawn(async move {
            let receipt = connector.billing_receipt(&request, &handle).await;
            (request, receipt)
        });
    }
    while let Some(result) = lookups.join_next().await {
        if let Ok((request, Some(receipt))) = result {
            receipts.insert(request, receipt);
        }
    }
    receipts
}

async fn backfill(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH bounds AS MATERIALIZED (
            SELECT after_sid, through_sid FROM gateway_cost_reconciliation_backfill
            WHERE after_sid < through_sid FOR UPDATE SKIP LOCKED
         ), batch AS MATERIALIZED (
            SELECT r.sid, r.id, gateway_cost_trackable(r) AS trackable
            FROM bounds CROSS JOIN LATERAL (
                SELECT * FROM gateway_requests WHERE sid > bounds.after_sid AND sid <= bounds.through_sid
                ORDER BY sid LIMIT 250
            ) r
         ), queued AS (
            INSERT INTO gateway_cost_reconciliation (request_id, request_sid)
                SELECT id, sid FROM batch WHERE trackable ON CONFLICT (request_id) DO NOTHING
         )
         UPDATE gateway_cost_reconciliation_backfill
         SET after_sid = coalesce((SELECT max(sid) FROM batch), bounds.through_sid)
         FROM bounds",
    ).execute(pool).await?;
    Ok(())
}

async fn claim(pool: &PgPool) -> sqlx::Result<Vec<Check>> {
    sqlx::query_as(
        "WITH due AS (
            SELECT request_id FROM gateway_cost_reconciliation
            WHERE next_check_at <= statement_timestamp()
            ORDER BY next_check_at, request_sid LIMIT $1 FOR UPDATE SKIP LOCKED
         ), claimed AS (
            UPDATE gateway_cost_reconciliation c
            SET next_check_at = clock_timestamp() + interval '3 minutes', lease_version = lease_version + 1
            FROM due WHERE due.request_id = c.request_id
            RETURNING c.request_id, c.lease_version, c.supplier_receipt,
                c.receipt_binding_digest, c.receipt_connector_handle
         )
         SELECT r.id AS request_id, c.lease_version, r.created_at,
            coalesce(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at) AS terminal_at,
            r.provider, r.adapter, r.estimated_usd_nanos,
            p.binding_digest, p.upstream_model, p.upstream_handle,
            CASE WHEN c.receipt_binding_digest = p.binding_digest AND c.receipt_connector_handle = p.upstream_handle
                 THEN c.supplier_receipt END AS supplier_receipt,
            r.provider_credential_version IS NOT NULL AS tenant_credential,
            p.accepted_at IS NOT NULL AS accepted
         FROM claimed c JOIN gateway_requests r ON r.id = c.request_id
         LEFT JOIN gateway_provider_runs p ON p.request_id = r.id",
    ).bind(BATCH_LIMIT).fetch_all(pool).await
}

#[derive(sqlx::FromRow)]
struct Current {
    dispatch_recorded: bool,
    account_id: String,
    offer_id: String,
    quote: Value,
    still_trackable: bool,
    configured_image_count: Option<i64>,
    provider: String,
    estimated_usd_nanos: i64,
    binding_digest: Option<String>,
    upstream_model: Option<String>,
    upstream_handle: Option<String>,
    tenant_credential: bool,
    accepted: bool,
}

#[derive(sqlx::FromRow)]
struct Projection {
    state: String,
    revision: i32,
    evidence_digest: Option<String>,
    evidence: Option<Value>,
    amount_usd_nanos: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Settlement {
    revision: i32,
    amount_usd_nanos: i64,
    evidence_ref: String,
}

#[derive(Clone, Copy)]
enum BillingIssue {
    DuplicateReceipt,
    Malformed,
    LookupFailed,
}

type FalResult<'a> = Option<Result<&'a [fal::Charge], BillingIssue>>;

async fn record(
    pool: &PgPool,
    check: &Check,
    receipt: Option<&str>,
    mut provider_result: FalResult<'_>,
    expects_receipt: bool,
    adapter_lookup: Option<AdapterLookup>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Same lock order as request outcome updates and manual settlement postings.
    let current: Current = sqlx::query_as(
        "SELECT r.dispatched_at IS NOT NULL AS dispatch_recorded, r.account_id, r.offer_id, r.quote,
            gateway_cost_trackable(r) AS still_trackable,
            CASE WHEN r.quote #>> '{input,workload,kind}' = 'image'
                 AND r.quote #>> '{input,workload,count}' ~ '^[1-9][0-9]{0,4}$'
                 THEN (r.quote #>> '{input,workload,count}')::bigint END AS configured_image_count,
            r.provider, r.estimated_usd_nanos, p.binding_digest, p.upstream_model, p.upstream_handle,
            r.provider_credential_version IS NOT NULL AS tenant_credential,
            p.accepted_at IS NOT NULL AS accepted
         FROM gateway_requests r LEFT JOIN gateway_provider_runs p ON p.request_id = r.id
         WHERE r.id = $1 FOR UPDATE OF r",
    ).bind(&check.request_id).fetch_one(&mut *tx).await?;
    let projection: Option<Projection> = sqlx::query_as(
        "SELECT state, revision, evidence_digest, evidence, amount_usd_nanos
         FROM gateway_cost_reconciliation WHERE request_id = $1 AND lease_version = $2 FOR UPDATE",
    )
    .bind(&check.request_id)
    .bind(check.lease_version)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(projection) = projection else {
        return Ok(());
    };
    if !current.still_trackable
        || current.provider != check.provider
        || current.estimated_usd_nanos != check.estimated_usd_nanos
        || current.binding_digest != check.binding_digest
        || current.upstream_model != check.upstream_model
        || current.upstream_handle != check.upstream_handle
        || current.tenant_credential != check.tenant_credential
        || current.accepted != check.accepted
    {
        return Ok(());
    }
    let lookup_declared = adapter_lookup.is_some();
    let lookup_failed = matches!(&adapter_lookup, Some(Err(())));
    let mut reports = if current.tenant_credential {
        Vec::new()
    } else {
        read_adapter_evidence(&mut tx, check).await?
    };
    if let Some(Ok(Some(observation))) = adapter_lookup {
        if !reports.contains(&observation) {
            let observation = if reports.len() >= 8 {
                adapter::Observation::Invalid
            } else {
                observation
            };
            if !reports.contains(&observation) {
                let document = json!(&observation);
                sqlx::query(
                    "INSERT INTO gateway_adapter_billing_observations
                        (request_id, binding_digest, connector_handle, observation_digest, evidence)
                     VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
                )
                .bind(&check.request_id)
                .bind(&check.binding_digest)
                .bind(&check.upstream_handle)
                .bind(digest(document.to_string()))
                .bind(document)
                .execute(&mut *tx)
                .await?;
                reports.push(observation);
            }
        }
    }
    let mut common = adapter_result(&reports, check);
    let receipt = receipt.or_else(|| common.receipt()).map(str::to_owned);
    let receipt = receipt.as_deref();
    let binding = check.binding_digest.as_deref();
    let mut retained_receipt = None;
    if let (Some(receipt), Some(binding)) = (receipt, binding) {
        if !matches!(provider_result, Some(Err(BillingIssue::DuplicateReceipt))) {
            let lock_key = format!("gateway_supplier_billing_receipt:{binding}:{receipt}");
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(lock_key)
                .execute(&mut *tx)
                .await?;
            let duplicate = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM gateway_cost_reconciliation
                 WHERE receipt_binding_digest = $1 AND supplier_receipt = $2 AND request_id <> $3)",
            )
            .bind(binding)
            .bind(receipt)
            .bind(&check.request_id)
            .fetch_one(&mut *tx)
            .await?;
            if duplicate {
                if provider_result.is_some() {
                    provider_result = Some(Err(BillingIssue::DuplicateReceipt));
                } else {
                    common = AdapterResult::Conflict;
                }
            } else {
                retained_receipt = Some(receipt);
            }
        }
    }

    let latest: Option<Settlement> = sqlx::query_as(
        "SELECT revision, amount_usd_nanos, evidence_ref FROM gateway_supplier_settlements
         WHERE request_id = $1 ORDER BY revision DESC LIMIT 1",
    )
    .bind(&check.request_id)
    .fetch_optional(&mut *tx)
    .await?;

    let mut provider_charge = None;
    let mut evidence = latest.as_ref().map(|posting| {
        json!({
            "source": "supplier_settlement",
            "settlement_revision": posting.revision,
            "evidence_ref": posting.evidence_ref,
        })
    });
    let mut amount = latest.as_ref().map(|posting| posting.amount_usd_nanos);
    let checked_fal = provider_result.is_some();
    let has_adapter = !reports.is_empty() || lookup_declared;
    let mut state = match provider_result {
        Some(Ok([charge]))
            if Some(charge.endpoint_id.as_str()) == current.upstream_model.as_deref()
                && charge.timestamp >= check.created_at - TimeDelta::minutes(1) =>
        {
            let comparison = compare_image_meter(
                current.configured_image_count,
                current.estimated_usd_nanos,
                charge,
            );
            let charge_state =
                if comparison.get("unit_rate_changed").and_then(Value::as_bool) == Some(true) {
                    "variance"
                } else {
                    compare(current.estimated_usd_nanos, charge.amount_usd_nanos)
                };
            let charge_evidence = json!({
                "source": "fal_billing_events", "charge": charge, "comparison": comparison,
                "provider_request_id": receipt, "binding_digest": check.binding_digest,
            });
            if let Some(existing) = &latest {
                if existing.amount_usd_nanos != charge.amount_usd_nanos {
                    evidence = Some(json!({
                        "source": "fal_billing_events", "charge": charge, "comparison": comparison,
                        "provider_request_id": receipt, "binding_digest": check.binding_digest,
                        "settlement_revision": existing.revision, "evidence_ref": existing.evidence_ref,
                    }));
                    "conflicting_charge"
                } else {
                    evidence = Some(charge_evidence);
                    charge_state
                }
            } else if current.dispatch_recorded {
                provider_charge = Some(charge.amount_usd_nanos);
                evidence = Some(charge_evidence);
                amount = provider_charge;
                charge_state
            } else {
                evidence = Some(charge_evidence);
                "ambiguous_charge"
            }
        }
        Some(Ok(rows)) if !rows.is_empty() => {
            evidence = Some(json!({
                "source": "fal_billing_events",
                "reason": "rows_differ_or_do_not_match_submission",
                "provider_request_id": receipt, "binding_digest": check.binding_digest,
                "row_count": rows.len(),
                "charges": rows.iter().take(3).collect::<Vec<_>>(),
            }));
            "ambiguous_charge"
        }
        Some(Err(BillingIssue::DuplicateReceipt)) => {
            evidence = Some(json!({
                "source": "fal_billing_events", "reason": "duplicate_supplier_receipt",
                "provider_request_id": receipt, "binding_digest": binding,
            }));
            "ambiguous_charge"
        }
        Some(Err(BillingIssue::Malformed)) => {
            evidence = Some(json!({
                "source": "fal_billing_events", "reason": "invalid_billing_row",
                "provider_request_id": receipt, "binding_digest": check.binding_digest,
            }));
            "ambiguous_charge"
        }
        Some(Err(BillingIssue::LookupFailed)) if latest.is_none() => "source_error",
        _ if has_adapter && !checked_fal => {
            use AdapterResult::*;
            match common {
                Conflict => {
                    evidence = Some(
                        json!({"source": "adapter_billing", "reason": "conflicting_adapter_evidence",
                        "reports": reports.iter().take(8).collect::<Vec<_>>() }),
                    );
                    "conflicting_charge"
                }
                Invalid => {
                    evidence = Some(
                        json!({"source": "adapter_billing", "reason": "invalid_adapter_evidence"}),
                    );
                    "ambiguous_charge"
                }
                Report(report) => {
                    evidence = Some(json!({"source": "adapter_billing", "report": report}));
                    if let Some(observed) = report.final_amount() {
                        if let Some(posting) = &latest {
                            if posting.amount_usd_nanos != observed {
                                evidence = Some(
                                    json!({"source": "adapter_billing", "report": report,
                                    "settlement_revision": posting.revision, "evidence_ref": posting.evidence_ref }),
                                );
                                "conflicting_charge"
                            } else {
                                compare(current.estimated_usd_nanos, observed)
                            }
                        } else if current.dispatch_recorded {
                            provider_charge = Some(observed);
                            amount = provider_charge;
                            compare(current.estimated_usd_nanos, observed)
                        } else {
                            "ambiguous_charge"
                        }
                    } else if let Some(known) = amount {
                        compare(current.estimated_usd_nanos, known)
                    } else {
                        match report.measurement {
                            adapter::Measurement::NativeCharge { .. } => "native_charge_only",
                            adapter::Measurement::Usage { .. } => "metered_only",
                            adapter::Measurement::Aggregate { .. } => "aggregate_only",
                            adapter::Measurement::Charge { .. } if overdue(check, now) => {
                                "missing_charge"
                            }
                            adapter::Measurement::Charge { .. } => "pending",
                        }
                    }
                }
                Absent if amount.is_some() => {
                    compare(current.estimated_usd_nanos, amount.unwrap_or_default())
                }
                Absent if lookup_failed => "source_error",
                Absent if overdue(check, now) => "missing_charge",
                Absent => "pending",
            }
        }
        Some(Ok([])) if latest.is_none() && overdue(check, now) => "missing_charge",
        Some(Ok([])) if latest.is_none() => "pending",
        _ if amount.is_some() => compare(current.estimated_usd_nanos, amount.unwrap_or_default()),
        _ if (expects_receipt || check.upstream_handle.is_none()) && overdue(check, now) => {
            "missing_handle"
        }
        _ if overdue(check, now) => "source_unavailable",
        _ => "pending",
    };
    if !checked_fal && !has_adapter && amount.is_none() {
        let native: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT charge_unit, charge_quantity::text FROM gateway_usage_observations
             WHERE account_id = (SELECT account_id FROM gateway_requests WHERE id = $1)
               AND request_id = $1 AND source = 'connector_charge' ORDER BY reported_at DESC LIMIT 1",
        ).bind(&check.request_id).fetch_optional(&mut *tx).await?;
        if let Some((Some(unit), Some(quantity))) = native {
            evidence =
                Some(json!({"source": "connector_charge", "unit": unit, "quantity": quantity}));
            if !expects_receipt {
                state = "native_charge_only";
            }
        }
    }
    // A temporary absence never erases the provenance of a posted charge.
    if matches!(
        provider_result,
        Some(Err(BillingIssue::LookupFailed)) | Some(Ok([]))
    ) && projection.amount_usd_nanos == amount
        && projection
            .evidence
            .as_ref()
            .and_then(|value| value.get("source"))
            .and_then(Value::as_str)
            == Some("fal_billing_events")
    {
        evidence = projection.evidence.clone();
        if matches!(
            projection.state.as_str(),
            "matched" | "variance" | "ambiguous_charge" | "conflicting_charge"
        ) {
            state = projection.state.as_str();
        }
    }
    if lookup_failed
        && amount == projection.amount_usd_nanos
        && projection
            .evidence
            .as_ref()
            .and_then(|value| value.get("source"))
            .and_then(Value::as_str)
            == Some("adapter_billing")
        && (matches!(
            projection.state.as_str(),
            "conflicting_charge" | "ambiguous_charge"
        ) || amount.is_some())
        && matches!(common, AdapterResult::Absent)
    {
        evidence = projection.evidence.clone();
        state = projection.state.as_str();
    }
    let evidence_digest = evidence.as_ref().map(|value| digest(value.to_string()));
    if let (Some(amount), Some(evidence_ref)) = (provider_charge, evidence_digest.as_deref()) {
        // The settlement trigger advances the generation. This transaction still owns
        // the case row, so it can publish the posting and its projection together.
        let request = GatewayRequestId::from_trusted(check.request_id.clone());
        let idempotency_digest = digest(format!("adapter_billing:{evidence_ref}"));
        settlements::append(
            &mut *tx,
            NewPosting {
                request: &request,
                revision: 1,
                amount_usd_nanos: amount,
                evidence_ref,
                idempotency_digest: &idempotency_digest,
            },
        )
        .await?;
    }
    let changed = projection.state != state
        || projection.evidence_digest != evidence_digest
        || projection.amount_usd_nanos != amount;
    let revision = if changed {
        projection.revision + 1
    } else {
        projection.revision
    };
    if changed {
        sqlx::query(
            "INSERT INTO gateway_cost_reconciliation_history
             (request_id, revision, state, amount_usd_nanos, evidence_digest, evidence)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&check.request_id)
        .bind(revision)
        .bind(state)
        .bind(amount)
        .bind(&evidence_digest)
        .bind(&evidence)
        .execute(&mut *tx)
        .await?;
        let quantity_only = evidence
            .as_ref()
            .and_then(|value| value.get("comparison"))
            .is_some_and(|comparison| {
                comparison.get("quantity_changed").and_then(Value::as_bool) == Some(true)
                    && comparison.get("unit_rate_changed").and_then(Value::as_bool) == Some(false)
                    && comparison
                        .get("net_adjustment_usd_nanos")
                        .and_then(Value::as_str)
                        == Some("0")
            });
        let disagrees = matches!(state, "conflicting_charge" | "ambiguous_charge")
            || (state == "variance" && !quantity_only);
        if disagrees && !current.tenant_credential {
            if let Some(scope) = rate_verification::scope_for_request(
                &current.account_id,
                &current.offer_id,
                binding,
                current.upstream_model.as_deref(),
                &current.quote,
            ) {
                rate_verification::flag_disagreement(&mut tx, &scope, &check.request_id, revision)
                    .await?;
            }
        }
    }
    let delay = if matches!(state, "pending" | "source_error") {
        60
    } else if (checked_fal || lookup_declared) && amount.is_none() {
        300
    } else if checked_fal || lookup_declared {
        3600
    } else {
        900
    };
    sqlx::query(
        "UPDATE gateway_cost_reconciliation
         SET state = $2, revision = $3, amount_usd_nanos = $4, evidence_digest = $5, evidence = $6,
             review_status = CASE WHEN $7 THEN 'open' ELSE review_status END,
             alert_sequence = CASE WHEN $7 AND $2 NOT IN ('pending', 'matched')
                 THEN nextval('gateway_cost_alert_sequence') ELSE alert_sequence END,
             supplier_receipt = coalesce($9::text, supplier_receipt),
             receipt_binding_digest = CASE WHEN $9 IS NULL THEN receipt_binding_digest ELSE $10 END,
             receipt_connector_handle = CASE WHEN $9 IS NULL THEN receipt_connector_handle ELSE $11 END,
             checked_at = clock_timestamp(), next_check_at = clock_timestamp() + $8::integer * interval '1 second'
         WHERE request_id = $1",
    ).bind(&check.request_id).bind(state).bind(revision).bind(amount).bind(&evidence_digest)
        .bind(&evidence).bind(changed).bind(delay).bind(retained_receipt)
        .bind(binding).bind(&check.upstream_handle).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn read_adapter_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    check: &Check,
) -> sqlx::Result<Vec<adapter::Observation>> {
    if check.adapter == "openai_compatible_chat" {
        let (Some(handle), Some(endpoint)) = (&check.upstream_handle, &check.upstream_model) else {
            return Ok(Vec::new());
        };
        let usage: Option<(String, DateTime<Utc>, Option<i64>, Option<i32>, Option<i32>)> =
            sqlx::query_as(
                "SELECT source, reported_at, amount_usd_nanos, input_tokens, output_tokens
             FROM gateway_usage_observations
             WHERE request_id = $1 AND source IN ('local_chat_report', 'local_chat_stream_partial')
             ORDER BY reported_at DESC LIMIT 1",
            )
            .bind(&check.request_id)
            .fetch_optional(&mut **tx)
            .await?;
        let Some((source, observed_at, amount, input, output)) = usage else {
            return Ok(Vec::new());
        };
        let measurement = if let Some(amount) = amount {
            adapter::Measurement::Charge {
                amount_usd_nanos: amount.to_string(),
                finality: if source == "local_chat_report" {
                    adapter::Finality::Final
                } else {
                    adapter::Finality::Provisional
                },
            }
        } else {
            let meters = [("input_tokens", input), ("output_tokens", output)]
                .into_iter()
                .filter_map(|(unit, count)| {
                    count.map(|count| adapter::Meter {
                        unit: unit.to_owned(),
                        quantity: count.to_string(),
                    })
                })
                .collect::<Vec<_>>();
            if meters.is_empty() {
                return Ok(Vec::new());
            }
            adapter::Measurement::Usage { meters }
        };
        let report = adapter::Receipt {
            supplier_request_id: handle.clone(),
            endpoint_id: endpoint.clone(),
            evidence_id: digest(format!("{source}:{handle}")),
            observed_at,
            measurement,
        };
        return Ok(vec![if report.valid(endpoint) {
            adapter::Observation::Report(report)
        } else {
            adapter::Observation::Invalid
        }]);
    }
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT evidence FROM gateway_adapter_billing_observations
         WHERE request_id = $1 AND binding_digest = $2 AND connector_handle = $3
         ORDER BY recorded_at, observation_digest LIMIT 9",
    )
    .bind(&check.request_id)
    .bind(&check.binding_digest)
    .bind(&check.upstream_handle)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| serde_json::from_value(row).unwrap_or(adapter::Observation::Invalid))
        .collect())
}

#[derive(Clone, Copy)]
enum AdapterResult<'a> {
    Absent,
    Invalid,
    Conflict,
    Report(&'a adapter::Receipt),
}

impl AdapterResult<'_> {
    fn receipt(&self) -> Option<&str> {
        match self {
            Self::Report(report) => Some(&report.supplier_request_id),
            _ => None,
        }
    }
}

fn adapter_result<'a>(reports: &'a [adapter::Observation], check: &Check) -> AdapterResult<'a> {
    let mut latest: Option<&adapter::Receipt> = None;
    let mut confirmed: Option<&adapter::Receipt> = None;
    for observation in reports {
        let adapter::Observation::Report(report) = observation else {
            return AdapterResult::Invalid;
        };
        if Some(report.endpoint_id.as_str()) != check.upstream_model.as_deref()
            || report.observed_at < check.created_at - TimeDelta::minutes(1)
        {
            return AdapterResult::Invalid;
        }
        if latest.is_some_and(|previous| previous.supplier_request_id != report.supplier_request_id)
        {
            return AdapterResult::Conflict;
        }
        if let Some(amount) = report.final_amount() {
            if confirmed.is_some_and(|previous| previous.final_amount() != Some(amount)) {
                return AdapterResult::Conflict;
            }
            confirmed = Some(report);
        }
        if latest.is_none_or(|previous| report.observed_at >= previous.observed_at) {
            latest = Some(report);
        }
    }
    confirmed
        .or(latest)
        .map_or(AdapterResult::Absent, AdapterResult::Report)
}

fn compare_image_meter(count: Option<i64>, estimate: i64, charge: &fal::Charge) -> Value {
    let comparable = || {
        let configured_count = count.filter(|count| *count > 0 && charge.unit == "image")?;
        let billed_quantity = json_number_with_scale(&charge.output_units.parse().ok()?, 0)?;
        let billed_rate = json_number_with_scale(&charge.unit_price_usd.parse().ok()?, 9)?;
        if estimate % configured_count != 0 {
            return None;
        }
        let configured_rate = estimate / configured_count;
        let repriced = configured_rate.checked_mul(billed_quantity)?;
        let gross_billed = billed_rate.checked_mul(billed_quantity)?;
        Some(json!({
            "basis": "configured_flat_image_rate",
            "quoted_quantity": configured_count,
            "billed_quantity": billed_quantity.to_string(),
            "configured_unit_usd_nanos": configured_rate.to_string(),
            "billed_unit_usd_nanos": billed_rate.to_string(),
            "repriced_at_billed_quantity_usd_nanos": repriced.to_string(),
            "quantity_changed": configured_count != billed_quantity,
            "unit_rate_changed": billed_quantity > 0 && configured_rate != billed_rate,
            "net_adjustment_usd_nanos": (charge.amount_usd_nanos - gross_billed).to_string(),
        }))
    };
    comparable().unwrap_or_else(|| json!({"basis": "incomparable_meter"}))
}

fn compare(estimated: i64, observed: i64) -> &'static str {
    if estimated == observed {
        "matched"
    } else {
        "variance"
    }
}

fn overdue(check: &Check, now: DateTime<Utc>) -> bool {
    check
        .terminal_at
        .is_some_and(|terminal| now - terminal >= MISSING_AFTER)
}
