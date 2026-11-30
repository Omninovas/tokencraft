use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

use super::super::access;
use super::super::handlers::parse_request_id;
use crate::error::{ApiError, ApiResult};
use crate::middleware::AuthContext;
use crate::state::AppState;

const LIMIT: i64 = 25;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum View {
    #[default]
    Open,
    Pending,
    All,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct ListQuery {
    after: Option<String>,
    #[serde(default)]
    view: View,
}

#[derive(Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub(in super::super) struct Case {
    #[serde(skip_serializing)]
    cursor_key: i64,
    request_id: String,
    provider: String,
    model: String,
    offer_id: String,
    upstream_model: Option<String>,
    catalog_revision: Option<String>,
    estimated_usd_nanos: String,
    amount_usd_nanos: Option<String>,
    state: String,
    revision: i32,
    review_version: i32,
    review_status: String,
    checked_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    workload: Option<Value>,
    output_size: Option<Value>,
    applied_aspect_ratio: Option<String>,
    evidence: Option<Value>,
}

#[derive(Serialize, sqlx::FromRow, utoipa::ToSchema)]
struct WorkerHealth {
    worker_seen_at: Option<DateTime<Utc>>,
    fal_checked_at: Option<DateTime<Utc>>,
    fal_healthy: Option<bool>,
    backfill_complete: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(in super::super) struct Page {
    cases: Vec<Case>,
    next_after: Option<String>,
    worker: WorkerHealth,
    as_of: DateTime<Utc>,
}

#[utoipa::path(get, path = "/v1/admin/cost-reconciliation",
    params(("after" = Option<String>, Query, description = "Cursor from the prior page"),
           ("view" = Option<String>, Query, description = "open, pending, or all")),
    responses((status = 200, body = Page), (status = 403, description = "Staff session required")))]
pub(in super::super) async fn list(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Page>> {
    require_staff(&auth)?;
    let after = query
        .after
        .as_deref()
        .map(|value| {
            value
                .parse::<i64>()
                .ok()
                .filter(|sid| *sid > 0 && value == sid.to_string())
                .ok_or_else(|| ApiError::BadRequest("invalid reconciliation cursor".into()))
        })
        .transpose()?;
    let (filter, sort) = match query.view {
        View::Open => (
            "c.state NOT IN ('pending', 'matched') AND c.review_status <> 'closed'",
            "c.alert_sequence",
        ),
        View::Pending => ("c.state = 'pending'", "c.request_sid"),
        View::All => ("true", "c.request_sid"),
    };
    // The filter is chosen from static expressions. The cursor is always a bound parameter.
    let sql = format!(
        "WITH page AS MATERIALIZED (
            SELECT c.*, {sort} AS cursor_key FROM gateway_cost_reconciliation c
            WHERE {filter} AND {sort} < $1
            ORDER BY {sort} DESC LIMIT $2
         )
         SELECT c.cursor_key, r.id AS request_id, r.provider, r.model, r.offer_id, p.upstream_model,
             r.quote ->> 'catalog_revision' AS catalog_revision, r.estimated_usd_nanos::text,
             c.amount_usd_nanos::text, c.state, c.revision, c.review_version, c.review_status,
             c.checked_at, r.created_at, r.quote #> '{{input,workload}}' AS workload,
             selected.value -> 'output_size' AS output_size,
             selected.value ->> 'applied_aspect_ratio' AS applied_aspect_ratio, c.evidence
         FROM page c JOIN gateway_requests r ON r.id = c.request_id
         LEFT JOIN gateway_provider_runs p ON p.request_id = r.id
         LEFT JOIN LATERAL (
             SELECT value FROM jsonb_array_elements(CASE WHEN jsonb_typeof(r.quote -> 'candidates') = 'array'
                 THEN r.quote -> 'candidates' ELSE '[]'::jsonb END)
             WHERE value ->> 'offer_id' = r.offer_id LIMIT 1
         ) selected ON true
         ORDER BY c.cursor_key DESC",
    );
    let mut cases: Vec<Case> = sqlx::query_as(&sql)
        .bind(after.unwrap_or(i64::MAX))
        .bind(LIMIT + 1)
        .fetch_all(&state.pool)
        .await?;
    let next_after = if cases.len() > LIMIT as usize {
        cases.pop();
        cases.last().map(|case| case.cursor_key.to_string())
    } else {
        None
    };
    let worker = sqlx::query_as(
        "SELECT worker_seen_at, fal_checked_at, fal_healthy, after_sid = through_sid AS backfill_complete
         FROM gateway_cost_reconciliation_backfill",
    ).fetch_one(&state.pool).await?;
    recheck_staff(&state.pool, &auth).await?;
    Ok(Json(Page {
        cases,
        next_after,
        worker,
        as_of: Utc::now(),
    }))
}

#[derive(Serialize, sqlx::FromRow, utoipa::ToSchema)]
struct EvidenceEntry {
    revision: i32,
    state: String,
    amount_usd_nanos: Option<String>,
    evidence: Option<Value>,
    recorded_at: DateTime<Utc>,
}

#[derive(Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub(in super::super) struct ReviewEntry {
    review_version: i32,
    evidence_revision: i32,
    actor_id: String,
    decision: String,
    note: String,
    recorded_at: DateTime<Utc>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(in super::super) struct History {
    evidence: Vec<EvidenceEntry>,
    reviews: Vec<ReviewEntry>,
}

#[utoipa::path(get, path = "/v1/admin/cost-reconciliation/{request}/reviews",
    params(("request" = String, Path, description = "TokenCraft request ID")),
    responses((status = 200, body = History), (status = 403, description = "Staff session required")))]
pub(in super::super) async fn history(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(raw): Path<String>,
) -> ApiResult<Json<History>> {
    require_staff(&auth)?;
    let request = parse_request_id(&raw)?;
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
        SELECT 1 FROM gateway_cost_reconciliation WHERE request_id = $1
    )",
    )
    .bind(request.as_str())
    .fetch_one(&state.pool)
    .await?
    {
        return Err(ApiError::NotFound("reconciliation case not found".into()));
    }
    let evidence = sqlx::query_as(
        "SELECT revision, state, amount_usd_nanos::text, evidence, recorded_at
         FROM gateway_cost_reconciliation_history WHERE request_id = $1 ORDER BY revision DESC LIMIT 25",
    ).bind(request.as_str()).fetch_all(&state.pool).await?;
    let reviews = sqlx::query_as(
        "SELECT review_version, evidence_revision, actor_id, decision, note, recorded_at
         FROM gateway_cost_reconciliation_reviews WHERE request_id = $1 ORDER BY review_version DESC LIMIT 25",
    ).bind(request.as_str()).fetch_all(&state.pool).await?;
    recheck_staff(&state.pool, &auth).await?;
    Ok(Json(History { evidence, reviews }))
}

#[derive(Clone, Copy, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Open,
    Acknowledged,
    PriceReview,
    Closed,
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Acknowledged => "acknowledged",
            Self::PriceReview => "price_review",
            Self::Closed => "closed",
        }
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct ReviewInput {
    evidence_revision: i32,
    review_version: i32,
    decision: Decision,
    note: String,
}

#[utoipa::path(post, path = "/v1/admin/cost-reconciliation/{request}/reviews",
    params(("request" = String, Path, description = "TokenCraft request ID")),
    request_body = ReviewInput,
    responses((status = 201, body = ReviewEntry), (status = 403, description = "Staff console origin required"),
              (status = 409, description = "Evidence or review version changed")))]
pub(in super::super) async fn review(
    State(state): State<AppState>,
    auth: AuthContext,
    headers: HeaderMap,
    Path(raw): Path<String>,
    Json(input): Json<ReviewInput>,
) -> ApiResult<(StatusCode, Json<ReviewEntry>)> {
    require_console_staff(&state, &auth, &headers)?;
    let request = parse_request_id(&raw)?;
    let note = input.note.trim();
    if note.is_empty() || note.chars().count() > 500 || note.chars().any(char::is_control) {
        return Err(ApiError::BadRequest(
            "enter a single-line review note of 1–500 characters".into(),
        ));
    }
    let decision = input.decision.as_str();
    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let current: Option<(String, String, i32, i32)> = sqlx::query_as(
        "SELECT state, review_status, revision, review_version FROM gateway_cost_reconciliation
         WHERE request_id = $1 FOR UPDATE",
    )
    .bind(request.as_str())
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, current_decision, revision, review_version)) = current else {
        return Err(ApiError::NotFound("reconciliation case not found".into()));
    };
    if (revision, review_version) != (input.evidence_revision, input.review_version) {
        return Err(ApiError::Conflict(
            "the billing evidence or review changed; refresh the case".into(),
        ));
    }
    if matches!(status.as_str(), "pending" | "matched")
        || current_decision == decision
        || (decision == "price_review" && status != "variance")
        || (decision == "closed"
            && (status != "variance"
                || !matches!(current_decision.as_str(), "acknowledged" | "price_review")))
    {
        return Err(ApiError::Conflict(
            "this evidence does not support the requested review action".into(),
        ));
    }
    let next = review_version
        .checked_add(1)
        .ok_or_else(|| ApiError::Conflict("review version limit reached".into()))?;
    let entry = sqlx::query_as(
        "INSERT INTO gateway_cost_reconciliation_reviews
         (request_id, review_version, evidence_revision, actor_id, decision, note)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING review_version, evidence_revision, actor_id, decision, note, recorded_at",
    )
    .bind(request.as_str())
    .bind(next)
    .bind(revision)
    .bind(auth.user.id.as_str())
    .bind(decision)
    .bind(note)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE gateway_cost_reconciliation SET review_status = $2, review_version = $3,
         alert_sequence = CASE WHEN $2 = 'open' THEN nextval('gateway_cost_alert_sequence')
                             ELSE alert_sequence END WHERE request_id = $1",
    )
    .bind(request.as_str())
    .bind(decision)
    .bind(next)
    .execute(&mut *tx)
    .await?;
    lock_staff(&mut tx, &auth).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(entry)))
}

pub(super) fn require_console_staff(
    state: &AppState,
    auth: &AuthContext,
    headers: &HeaderMap,
) -> ApiResult<()> {
    require_staff(auth)?;
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if origins.next().and_then(|value| value.to_str().ok())
        != Some(state.app_base_url.trim_end_matches('/'))
        || origins.next().is_some()
    {
        return Err(ApiError::Forbidden("staff console origin required".into()));
    }
    Ok(())
}

pub(super) fn require_staff(auth: &AuthContext) -> ApiResult<()> {
    if auth.user.is_staff && !auth.is_impersonation() {
        Ok(())
    } else {
        Err(ApiError::Forbidden("staff session required".into()))
    }
}

pub(super) async fn lock_staff(
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthContext,
) -> ApiResult<()> {
    let current: Option<(bool, i32)> = sqlx::query_as(
        "SELECT is_staff, session_version FROM users WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(auth.user.id.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    let (is_staff, _) = current
        .filter(|(_, version)| *version == auth.user.session_version)
        .ok_or_else(|| ApiError::Unauthorized("invalid session".into()))?;
    access::lock_browser_session(tx, auth).await?;
    if !is_staff || auth.is_impersonation() {
        return Err(ApiError::Forbidden("staff session required".into()));
    }
    Ok(())
}

pub(super) async fn recheck_staff(pool: &PgPool, auth: &AuthContext) -> ApiResult<()> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    lock_staff(&mut tx, auth).await?;
    tx.commit().await?;
    Ok(())
}
