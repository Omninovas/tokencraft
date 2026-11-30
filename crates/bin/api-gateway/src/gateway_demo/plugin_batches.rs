use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use db_queries::gateway_inference_batches::{self as batches, Batch, BatchIntent};
use db_queries::gateway_requests::RequestScope;
use ids::{GatewayBatchId, GatewayRequestId};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::access::{self, Access, GatewayCaller, Permission, ScopeQuery};
use super::catalog::digest;
use super::catalog_refresh::CatalogStore;
use super::handlers::{idempotency_key, single_header};
use super::plugin_inference::{Gateway, InferenceRequest};
use super::providers::ProviderRuntime;
use super::quote_seals::QuoteSeals;
use super::requests;
use super::webhooks::WebhookConfig;
use super::{CLIENT_REF, WEBHOOK_SUBSCRIPTION_ID};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchRequest {
    #[schema(min_items = 1, max_items = 32)]
    requests: Vec<InferenceRequest>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct BatchView {
    #[schema(value_type = String)]
    id: GatewayBatchId,
    created_at: DateTime<Utc>,
    item_count: i16,
    status: BatchStatus,
    status_url: String,
    items: Vec<ItemView>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum BatchStatus {
    Submitting,
    InProgress,
    Completed,
}

#[derive(Serialize, ToSchema)]
struct ItemView {
    ordinal: i16,
    #[schema(value_type = Option<String>)]
    request_id: Option<GatewayRequestId>,
    status: Option<String>,
    error_code: Option<String>,
}

/// Admit a collection of connector operations using the shared request scheduler.
#[utoipa::path(
    post, path = "/v1/inference/batches", operation_id = "createConnectorInferenceBatch",
    tag = "native", request_body = BatchRequest,
    params(("Idempotency-Key" = String, Header, description = "Replay this key with the same request list to recover admission.")),
    security(("api_key" = []), ("project_api_key" = [])),
    responses(
        (status = 202, description = "Batch admission started.", body = BatchView),
        (status = 200, description = "The original batch.", body = BatchView),
        (status = "default", response = super::RequestErrorResponse),
    )
)]
pub(in crate::gateway_demo) async fn create(
    State(state): State<AppState>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    Extension(webhooks): Extension<Option<Arc<WebhookConfig>>>,
    Extension(seals): Extension<Arc<QuoteSeals>>,
    caller: GatewayCaller,
    Query(query): Query<ScopeQuery>,
    headers: HeaderMap,
    Json(body): Json<BatchRequest>,
) -> ApiResult<Response> {
    let access = access::resolve(&state, caller, query, Permission::SubmitRequests).await?;
    let scope = access.for_client(single_header(&headers, CLIENT_REF)?)?;
    let key = idempotency_key(&headers)?;
    if !requests::valid_idempotency_key(key) || !(1..=32).contains(&body.requests.len()) {
        return Err(ApiError::BadRequest(
            "supply a valid idempotency key and between one and 32 batch items".into(),
        ));
    }
    let runtime = providers
        .ok_or_else(|| ApiError::ServiceUnavailable("connector inference is unavailable".into()))?;
    let bytes = serde_json::to_vec(&(
        "connector_inference_batch_v1",
        scope.client_ref,
        single_header(&headers, requests::APP_REF)?,
        single_header(&headers, WEBHOOK_SUBSCRIPTION_ID)?,
        &body.requests,
    ))
    .map_err(|_| ApiError::Internal("could not encode batch intent".into()))?;
    let intent = runtime.payloads.fingerprint(&bytes);
    let proposed = GatewayBatchId::generate();
    let batch = batches::begin_batch(
        &state.pool,
        BatchIntent {
            id: &proposed,
            scope,
            actor: &access.actor_id,
            key_digest: &digest(key),
            intent_digest: &intent,
            item_count: body.requests.len() as i16,
        },
    )
    .await?;
    if batch.intent_digest != intent {
        return Err(ApiError::Conflict(
            "this idempotency key already identifies a different batch".into(),
        ));
    }
    let status = if batch.id == proposed {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    if batch.closed_at.is_none() {
        let gateway = Gateway {
            state: &state,
            catalog: &catalog,
            providers: Some(&runtime),
            webhooks: webhooks.as_deref(),
            seals: &seals,
        };
        let driver = GatewayBatchId::generate();
        if batches::claim_batch(&state.pool, &batch.id, &driver).await? {
            let result = enqueue_items(
                &gateway,
                &access,
                &headers,
                &batch.id,
                &driver,
                body.requests,
            )
            .await;
            batches::finish_batch_attempt(&state.pool, &batch.id, &driver).await?;
            result?;
        }
    }
    let batch = get(&state, scope, &batch.id).await?;
    Ok((status, Json(batch)).into_response())
}

async fn enqueue_items(
    gateway: &Gateway<'_>,
    access: &Access,
    headers: &HeaderMap,
    batch: &GatewayBatchId,
    driver: &GatewayBatchId,
    requests: Vec<InferenceRequest>,
) -> ApiResult<()> {
    let pool = &gateway.state.pool;
    let admitted = batches::list_batch_items(pool, batch)
        .await?
        .into_iter()
        .map(|item| item.ordinal)
        .collect::<BTreeSet<_>>();
    for (index, request) in requests.into_iter().enumerate() {
        let ordinal = index as i16;
        if admitted.contains(&ordinal) {
            continue;
        }
        if !batches::claim_batch(pool, batch, driver).await? {
            return Ok(());
        }
        let child_key = format!("batch.{}.{}", batch.as_str(), index);
        let (request, failure) = match gateway.enqueue(request, access, headers, &child_key).await {
            Ok((accepted, _)) => (Some(accepted.id), None),
            Err(ApiError::BadRequest(_)) => (None, Some("invalid_request")),
            Err(ApiError::Forbidden(_)) => (None, Some("insufficient_permissions")),
            Err(ApiError::NotFound(_)) => (None, Some("input_unavailable")),
            Err(ApiError::Conflict(_)) => (None, Some("conflict")),
            Err(ApiError::QuoteStale) => (None, Some("quote_stale")),
            Err(ApiError::BudgetExceeded) => (None, Some("monthly_budget_exceeded")),
            Err(ApiError::ProviderCredentialUnavailable) => {
                (None, Some("provider_credential_unavailable"))
            }
            Err(error) => return Err(error),
        };
        if !batches::record_batch_item(pool, batch, driver, ordinal, request.as_ref(), failure)
            .await?
        {
            return Ok(());
        }
    }
    Ok(())
}

/// Read batch admission and child status within the request's project and client scope.
#[utoipa::path(
    get, path = "/v1/inference/batches/{id}", operation_id = "getConnectorInferenceBatch",
    tag = "native", params(("id" = String, Path, description = "Batch ID")),
    security(("api_key" = []), ("project_api_key" = [])),
    responses(
        (status = 200, description = "Batch and child request status.", body = BatchView),
        (status = "default", response = super::RequestErrorResponse),
    )
)]
pub(in crate::gateway_demo) async fn detail(
    State(state): State<AppState>,
    caller: GatewayCaller,
    Query(query): Query<ScopeQuery>,
    Path(raw): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<BatchView>> {
    let access = access::resolve(&state, caller, query, Permission::ReadRequests).await?;
    let scope = access.for_client(single_header(&headers, CLIENT_REF)?)?;
    let id: GatewayBatchId = access::parse_id(&raw, "batch_id")?;
    Ok(Json(get(&state, scope, &id).await?))
}

async fn get(
    state: &AppState,
    scope: RequestScope<'_>,
    id: &GatewayBatchId,
) -> ApiResult<BatchView> {
    let Batch {
        id,
        item_count,
        created_at,
        closed_at,
        ..
    } = batches::get_batch(&state.pool, scope, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("batch not found".into()))?;
    let items = batches::list_batch_items(&state.pool, &id).await?;
    let status = if closed_at.is_none() {
        BatchStatus::Submitting
    } else if items.iter().any(|item| {
        matches!(
            item.status.as_deref(),
            Some("queued" | "running" | "awaiting_reconciliation")
        )
    }) {
        BatchStatus::InProgress
    } else {
        BatchStatus::Completed
    };
    Ok(BatchView {
        status_url: format!("/v1/inference/batches/{id}"),
        id,
        created_at,
        item_count,
        status,
        items: items
            .into_iter()
            .map(|item| ItemView {
                ordinal: item.ordinal,
                request_id: item.request_id,
                status: item.status,
                error_code: item.error_code,
            })
            .collect(),
    })
}
