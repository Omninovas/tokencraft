use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::catalog::{Adapter, Catalog, digest, valid_identifier};
use super::super::catalog_refresh::CatalogStore;
use super::super::handlers::parse_request_id;
use super::super::providers::ProviderRuntime;
use super::super::quote::{Quote, Reason};
use super::super::read_capacity::catalog_rate_read;
use super::super::access::{lock_staff, recheck_staff};
use super::admin::{require_console_staff, require_staff};
use crate::error::{ApiError, ApiResult};
use crate::middleware::AuthContext;
use crate::state::AppState;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::gateway_demo) enum CatalogRateStatus {
    Unverified,
    Verified,
}

pub(in crate::gateway_demo) fn warn_for_unverified(catalog: &Catalog, quote: &mut Quote) {
    for candidate in &mut quote.candidates {
        if candidate.estimated_usd_nanos.is_some()
            && catalog
                .offers
                .iter()
                .any(|offer| offer.id == candidate.offer_id && offer.adapter != Adapter::Mock)
        {
            candidate.catalog_rate_status = Some(CatalogRateStatus::Unverified);
        }
    }
}

pub(in crate::gateway_demo) async fn annotate(
    pool: &db::PgPool,
    account: &str,
    catalog: &Catalog,
    providers: Option<&ProviderRuntime>,
    quote: &mut Quote,
) {
    warn_for_unverified(catalog, quote);
    let Some(providers) = providers else { return };
    let Ok(document) = serde_json::to_value(&*quote) else {
        return;
    };
    let scopes = quote
        .candidates
        .iter()
        .map(|candidate| {
            if candidate.reason != Reason::Eligible {
                return None;
            }
            let offer = catalog
                .offers
                .iter()
                .find(|offer| offer.id == candidate.offer_id)?;
            scope_for_request(
                account,
                &offer.id,
                providers.managed_offer_billing_binding(offer),
                offer.upstream_model.as_deref(),
                &document,
            )
        })
        .collect::<Vec<_>>();
    let keys = scopes.iter().flatten().cloned().collect::<Vec<_>>();
    if keys.is_empty() {
        return;
    }
    // Advisory enrichment is independent of quote calculation and availability.
    let Ok(Some(active)) = catalog_rate_read(pool, async |connection| {
        sqlx::query_scalar::<_, String>(
            "SELECT v.scope_digest FROM gateway_catalog_rate_verifications v
             WHERE v.scope_digest = ANY($1) AND v.valid_until > clock_timestamp()
               AND NOT EXISTS (SELECT 1 FROM gateway_catalog_rate_conflicts c
                       WHERE c.scope_digest = v.scope_digest AND c.observed_at >= v.verified_at)
               AND NOT EXISTS (SELECT 1 FROM gateway_catalog_rate_verifications newer
                       WHERE newer.scope_digest = v.scope_digest AND newer.revision > v.revision)",
        )
        .bind(&keys)
        .fetch_all(connection)
        .await
    }).await
    else {
        return;
    };
    let active = active.into_iter().collect::<HashSet<_>>();
    for (candidate, scope) in quote.candidates.iter_mut().zip(scopes) {
        if scope.is_some_and(|scope| active.contains(&scope)) {
            candidate.catalog_rate_status = Some(CatalogRateStatus::Verified);
        }
    }
}

pub(super) fn scope_for_request(
    account: &str,
    offer: &str,
    binding: Option<&str>,
    endpoint: Option<&str>,
    quote: &Value,
) -> Option<String> {
    let candidate = quote
        .get("candidates")?
        .as_array()?
        .iter()
        .find(|value| value.get("offer_id").and_then(Value::as_str) == Some(offer))?;
    let price = candidate.get("estimated_usd_nanos")?.as_i64()?;
    let workload = quote.pointer("/input/workload")?.as_object()?;
    Some(digest(json!({
        "version": 1, "account": account, "offer": offer, "binding": binding?, "endpoint": endpoint?,
        "revision": quote.get("catalog_revision")?.as_str()?, "currency": quote.get("currency")?.as_str()?,
        "price": price, "workload": workload, "output_size": candidate.get("output_size"),
        "applied_aspect_ratio": candidate.get("applied_aspect_ratio"),
        "image_edit": quote.get("image_edit").and_then(Value::as_bool).unwrap_or_default(),
        "chat_options": quote.get("chat_options"),
    }).to_string()))
}

pub(super) async fn flag_disagreement(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &str,
    request: &str,
    revision: i32,
) -> sqlx::Result<()> {
    lock_scope(tx, scope).await?;
    sqlx::query(
        "INSERT INTO gateway_catalog_rate_conflicts (scope_digest, request_id, evidence_revision)
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(scope)
    .bind(request)
    .bind(revision)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn lock_scope(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &str,
) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('gateway_rate_verification:' || $1::text, 0))")
        .bind(scope).execute(&mut **tx).await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Subject {
    account_id: String,
    offer_id: String,
    quote: Value,
    binding_digest: Option<String>,
    upstream_model: Option<String>,
    tenant_credential: bool,
    state: String,
    evidence_revision: i32,
}

impl Subject {
    fn scope(&self) -> Option<String> {
        if self.tenant_credential {
            return None;
        }
        scope_for_request(
            &self.account_id,
            &self.offer_id,
            self.binding_digest.as_deref(),
            self.upstream_model.as_deref(),
            &self.quote,
        )
    }

    fn can_verify(&self, catalog: &Catalog) -> bool {
        self.scope().is_some()
            && self.quote.get("catalog_revision").and_then(Value::as_str)
                == Some(catalog.revision.as_str())
            && !matches!(
                self.state.as_str(),
                "ambiguous_charge" | "conflicting_charge"
            )
    }
}

async fn subject(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    request: &str,
) -> ApiResult<Subject> {
    // Follow the worker's request -> case -> rate-scope lock order.
    sqlx::query_as(
        "SELECT r.account_id, r.offer_id, r.quote, p.binding_digest, p.upstream_model,
             r.provider_credential_version IS NOT NULL AS tenant_credential,
             c.state, c.revision AS evidence_revision
         FROM gateway_requests r JOIN gateway_cost_reconciliation c ON c.request_id = r.id
         LEFT JOIN gateway_provider_runs p ON p.request_id = r.id
         WHERE r.id = $1 FOR UPDATE OF r, c",
    )
    .bind(request)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| ApiError::NotFound("reconciliation case not found".into()))
}

#[derive(Serialize, sqlx::FromRow, utoipa::ToSchema)]
struct Verification {
    revision: i32,
    reviewer_id: String,
    evidence_ref: String,
    note: String,
    verified_at: DateTime<Utc>,
    valid_until: DateTime<Utc>,
    active: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(in crate::gateway_demo) struct RateVerificationView {
    verification: Option<Verification>,
    can_verify: bool,
    evidence_revision: i32,
}

async fn latest(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: Option<&str>,
) -> sqlx::Result<Option<Verification>> {
    let Some(scope) = scope else { return Ok(None) };
    sqlx::query_as(
        "SELECT v.revision, v.reviewer_id, v.evidence_ref, v.note, v.verified_at, v.valid_until,
             v.valid_until > clock_timestamp() AND NOT EXISTS (
                 SELECT 1 FROM gateway_catalog_rate_conflicts c
                 WHERE c.scope_digest = v.scope_digest AND c.observed_at >= v.verified_at
             ) AS active
         FROM gateway_catalog_rate_verifications v WHERE v.scope_digest = $1
         ORDER BY v.revision DESC LIMIT 1",
    )
    .bind(scope)
    .fetch_optional(&mut **tx)
    .await
}

#[utoipa::path(get, path = "/v1/admin/cost-reconciliation/{request}/rate-verification",
    params(("request" = String, Path, description = "Reconciliation case")),
    responses((status = 200, body = RateVerificationView), (status = 403, description = "Staff session required")))]
pub(in crate::gateway_demo) async fn get(
    State(state): State<AppState>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    auth: AuthContext,
    Path(raw): Path<String>,
) -> ApiResult<Json<RateVerificationView>> {
    require_staff(&auth)?;
    let request = parse_request_id(&raw)?;
    let mut tx = state.pool.begin().await?;
    let subject = subject(&mut tx, request.as_str()).await?;
    let can_verify = subject.can_verify(&catalog.current());
    let mut verification = latest(&mut tx, subject.scope().as_deref()).await?;
    if !can_verify {
        if let Some(verification) = &mut verification {
            verification.active = false;
        }
    }
    tx.commit().await?;
    recheck_staff(&state.pool, &auth).await?;
    Ok(Json(RateVerificationView {
        verification,
        can_verify,
        evidence_revision: subject.evidence_revision,
    }))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct VerifyRateInput {
    evidence_revision: i32,
    expected_verification_revision: i32,
    evidence_ref: String,
    note: String,
    valid_days: u16,
}

#[utoipa::path(post, path = "/v1/admin/cost-reconciliation/{request}/rate-verification",
    params(("request" = String, Path, description = "Reconciliation case")), request_body = VerifyRateInput,
    responses((status = 201, body = RateVerificationView), (status = 403, description = "Staff console origin required"),
              (status = 409, description = "Billing evidence, catalog, or rate verification changed")))]
pub(in crate::gateway_demo) async fn verify(
    State(state): State<AppState>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    auth: AuthContext,
    headers: HeaderMap,
    Path(raw): Path<String>,
    Json(input): Json<VerifyRateInput>,
) -> ApiResult<(StatusCode, Json<RateVerificationView>)> {
    require_console_staff(&state, &auth, &headers)?;
    let request = parse_request_id(&raw)?;
    let note = input.note.trim();
    if !valid_identifier(&input.evidence_ref)
        || note.is_empty()
        || note.chars().count() > 500
        || note.chars().any(char::is_control)
        || !(1..=30).contains(&input.valid_days)
    {
        return Err(ApiError::BadRequest(
            "provide an opaque evidence reference, a single-line note, and 1–30 valid days".into(),
        ));
    }
    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let subject = subject(&mut tx, request.as_str()).await?;
    if subject.evidence_revision != input.evidence_revision
        || !subject.can_verify(&catalog.current())
    {
        return Err(ApiError::Conflict(
            "billing evidence or catalog has changed, or this rate is ineligible for verification"
                .into(),
        ));
    }
    let scope = subject
        .scope()
        .ok_or_else(|| ApiError::Conflict("rate scope is unavailable".into()))?;
    lock_scope(&mut tx, &scope).await?;
    let latest = latest(&mut tx, Some(&scope)).await?;
    let current_revision = latest.as_ref().map_or(0, |entry| entry.revision);
    if current_revision != input.expected_verification_revision {
        return Err(ApiError::Conflict(
            "rate verification has changed; reload the review".into(),
        ));
    }
    let next = current_revision
        .checked_add(1)
        .ok_or_else(|| ApiError::Conflict("verification revision limit reached".into()))?;
    let mut valid_until = Utc::now() + TimeDelta::days(i64::from(input.valid_days));
    if let Some(expiry) = subject
        .quote
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|candidate| candidate["offer_id"].as_str() == Some(&subject.offer_id))
        })
        .and_then(|candidate| candidate.pointer("/rate_evidence/valid_until"))
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<DateTime<Utc>>().ok())
    {
        valid_until = valid_until.min(expiry);
    }
    if valid_until <= Utc::now() || !subject.can_verify(&catalog.current()) {
        return Err(ApiError::Conflict(
            "the catalog rate has expired or changed".into(),
        ));
    }
    let verification = sqlx::query_as(
        "INSERT INTO gateway_catalog_rate_verifications
         (scope_digest, revision, request_id, evidence_revision, reviewer_id, evidence_ref, note, valid_until)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         RETURNING revision, reviewer_id, evidence_ref, note, verified_at, valid_until, true AS active",
    ).bind(&scope).bind(next).bind(request.as_str()).bind(subject.evidence_revision)
        .bind(auth.user.id.as_str()).bind(&input.evidence_ref).bind(note).bind(valid_until)
        .fetch_one(&mut *tx).await?;
    lock_staff(&mut tx, &auth).await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(RateVerificationView {
            verification: Some(verification),
            can_verify: true,
            evidence_revision: subject.evidence_revision,
        }),
    ))
}
