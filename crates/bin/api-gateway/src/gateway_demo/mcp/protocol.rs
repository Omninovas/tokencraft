use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use db_queries::gateway_mcp::Grant;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use utoipa::{IntoParams, PartialSchema};

use super::{oauth, tools::Gateway, SharedSettings};
use super::super::{
    access::Permission, catalog::Provider, catalog_refresh::CatalogStore, handlers::HistoryQuery,
    providers::ProviderRuntime, quote_seals::QuoteSeals, read_capacity::ReadCapacity, usage::{GroupBy, UsageQuery},
};
use crate::{error::{ApiError, ApiResult}, state::AppState};

const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const SERVER: &str = "TokenCraft";
const INSTRUCTIONS: &str = "List TokenCraft models and inspect their capabilities. Quote a media generation before submitting. Show the estimate and adjustments and obtain the user's approval. Use the exact quoted intent and reuse the same key on any retry. Keep the returned request ID for status, results and traces. Amounts in USD nanos are estimates unless marked reported or settled.";

#[derive(Serialize)]
struct RpcResult<T> {
    jsonrpc: &'static str,
    id: ValueId,
    result: T,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum ValueId {
    Number(i64),
    Text(String),
}

#[derive(Serialize)]
struct RpcError {
    jsonrpc: &'static str,
    id: Option<ValueId>,
    error: ErrorBody,
}

#[derive(Serialize)]
struct ErrorBody {
    code: i32,
    message: &'static str,
}

pub(super) async fn handle(
    State(state): State<AppState>,
    Extension(settings): Extension<SharedSettings>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(quote_seals): Extension<Arc<QuoteSeals>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    Extension(read_capacity): Extension<ReadCapacity>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(origin) = headers.get(header::ORIGIN) {
        if origin.to_str().ok() != Some(settings.origin.as_str())
            || headers.get_all(header::ORIGIN).iter().count() != 1
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    if headers.get("mcp-protocol-version").is_some_and(|value| {
        !value.to_str().is_ok_and(|version| VERSIONS.contains(&version))
    }) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok());
    if !content_type.is_some_and(|value| value.split(';').next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json")))
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }

    let grant = match oauth::authenticate(&state, &settings, &headers).await {
        Ok(grant) => grant,
        Err(error) => return error,
    };
    let frame: Value = match serde_json::from_slice(&body) {
        Ok(frame) => frame,
        Err(_) => return error(None, -32700, "Parse error"),
    };
    let Some(method) = frame.get("method").and_then(Value::as_str) else {
        return error(None, -32600, "Invalid request");
    };
    if frame.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return error(None, -32600, "Invalid request");
    }
    let Some(id) = frame.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    let Ok(id) = ValueId::deserialize(id) else {
        return error(None, -32600, "Invalid request ID");
    };
    let params = frame.get("params").unwrap_or(&Value::Null);
    match method {
        "initialize" => {
            let Some(version) = params.get("protocolVersion").and_then(Value::as_str) else {
                return error(Some(id), -32602, "Invalid initialize parameters");
            };
            let version = if VERSIONS.contains(&version) { version } else { VERSIONS[0] };
            response(id, json!({
                "protocolVersion": version,
                "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"tools": {}},
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => response(id, json!({})),
        "tools/list" => {
            let tools: Vec<_> = Tool::ALL.iter().map(|tool| tool.descriptor()).collect();
            response(id, json!({"tools": tools}))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return error(Some(id), -32602, "A tool name is required");
            };
            let Some(tool) = Tool::ALL.into_iter().find(|tool| tool.name() == name) else {
                return error(Some(id), -32602, "Unknown tool");
            };
            if !grant.scopes.iter().any(|scope| scope == tool.permission().as_str()) {
                return oauth::challenge(&settings, Some(tool.permission().as_str()));
            }
            let empty = json!({});
            let args = params.get("arguments").unwrap_or(&empty);
            let gateway = Gateway { state, catalog, providers, quote_seals, read_capacity };
            tool.call(id, &gateway, &settings, &grant, &headers, args).await
        }
        _ => error(Some(id), -32601, "Method not found"),
    }
}

#[derive(Clone, Copy)]
enum Tool {
    ListModels,
    GetModelSchema,
    Quote,
    Submit,
    ListRequests,
    GetRequest,
    GetResult,
    GetTrace,
    Cancel,
    Usage,
}

impl Tool {
    const ALL: [Self; 10] = [
        Self::ListModels, Self::GetModelSchema, Self::Quote, Self::Submit, Self::ListRequests,
        Self::GetRequest, Self::GetResult, Self::GetTrace, Self::Cancel, Self::Usage,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::ListModels => "list_models",
            Self::GetModelSchema => "get_model_schema",
            Self::Quote => "quote_generation",
            Self::Submit => "submit_generation",
            Self::ListRequests => "list_requests",
            Self::GetRequest => "get_request",
            Self::GetResult => "get_result",
            Self::GetTrace => "get_request_trace",
            Self::Cancel => "cancel_request",
            Self::Usage => "get_usage",
        }
    }

    fn permission(self) -> Permission {
        match self {
            Self::Submit => Permission::SubmitRequests,
            Self::Cancel => Permission::CancelRequests,
            Self::Usage => Permission::ReadUsage,
            _ => Permission::ReadRequests,
        }
    }

    fn descriptor(self) -> Value {
        let request_schema = || object(json!({"request_id": {"type": "string"}}), &["request_id"]);
        let (title, description, schema, fields) = match self {
            Self::ListModels => (
                "List generation models", "Discover connected image, video, audio, and 3D mesh models and their accepted settings.",
                object(json!({}), &[]), &["catalog_revision", "models"][..],
            ),
            Self::GetModelSchema => (
                "Get model capabilities", "Read the generation settings available for a connected TokenCraft model.",
                object(json!({"model": {"type": "string"}}), &["model"]), &["id", "media"][..],
            ),
            Self::Quote => (
                "Quote a generation", "Estimate an exact media intent within a USD nano ceiling. Makes no inference call. Show the estimate, adjustments and expiry before obtaining approval.",
                generation_schema(), &["quote_handle", "estimated_usd_nanos", "currency", "expires_at"][..],
            ),
            Self::Submit => (
                "Submit an approved generation", "Starts billable inference. Use only after the user approves. Send the same intent, quote handle and idempotency key on retries.",
                object(json!({
                    "intent": generation_schema(),
                    "quote_handle": {"type": "string"},
                    "app_ref": {"type": "string", "minLength": 1, "maxLength": 64},
                    "idempotency_key": {"type": "string", "minLength": 8, "maxLength": 128,
                        "description": "Create a unique key for the intent and preserve it for all retries."}
                }), &["intent", "quote_handle", "idempotency_key"]), &["request_id", "dashboard_url", "duplicate"][..],
            ),
            Self::ListRequests => (
                "List requests", "Read recent authorized requests. Reuse the same filters with next_after to continue.",
                query_schema::<HistoryQuery>(), &["requests", "next_after"][..],
            ),
            Self::GetRequest => (
                "Read request status", "Get the state, costs and when to poll again. Awaiting reconciliation means provider acceptance is uncertain.",
                request_schema(), &["request_id", "status", "dashboard_url"][..],
            ),
            Self::GetResult => (
                "Read a completed result", "Get a completed result and its expiry. The dashboard link opens media for an authorized TokenCraft user.",
                request_schema(), &["request_id", "result", "dashboard_url", "expires_at"][..],
            ),
            Self::GetTrace => (
                "Read request trace", "Inspect scoped routing, execution, costs, and webhook evidence for an existing request.",
                request_schema(), &["dashboard_url", "revision", "evidence"][..],
            ),
            Self::Cancel => (
                "Cancel a request", "Cancel a request when its current state permits. Check the request before and after cancellation.",
                request_schema(), &["request_id", "status"][..],
            ),
            Self::Usage => (
                "Read project usage", "Read authorized usage for a UTC date window with estimates, provider-reported usage and settlements.",
                query_schema::<UsageQuery>(), &["project_id", "totals", "groups", "currency"][..],
            ),
        };
        let scope = self.permission().as_str();
        let scopes = if self.permission() == Permission::ReadRequests { vec![scope] } else { vec!["requests:read", scope] };
        let security = json!([{"type": "oauth2", "scopes": scopes}]);
        let write = matches!(self, Self::Submit | Self::Cancel);
        json!({
            "name": self.name(), "title": title, "description": description,
            "inputSchema": schema, "outputSchema": {"type":"object", "required":fields},
            "annotations": {
                "readOnlyHint": !write, "destructiveHint": write,
                "idempotentHint": write, "openWorldHint": false
            },
            "securitySchemes": security,
            "_meta": {"securitySchemes": security}
        })
    }

    async fn call(
        self, id: ValueId, gateway: &Gateway, settings: &super::Settings, grant: &Grant,
        headers: &HeaderMap, args: &Value,
    ) -> Response {
        macro_rules! scoped_read {
            ($load:ident) => { scoped_read!($load, "Invalid tool arguments") };
            ($load:ident, $invalid:literal $(, $context:expr)?) => {{
                let Ok(args) = decode(args) else {
                    return error(Some(id), -32602, $invalid);
                };
                let loaded = match gateway.$load($($context,)? grant, args).await {
                    Ok(loaded) => loaded,
                    Err(error) => return tool_result::<()>(id, Err(error)),
                };
                let current = match oauth::reauthenticate(
                    &gateway.state, settings, headers, grant, Permission::ReadRequests.as_str(),
                ).await {
                    Ok(current) => current,
                    Err(error) => return error,
                };
                let result = gateway.access(&current, Permission::ReadRequests).await
                    .and_then(|access| loaded.confirm(&access));
                tool_result(id, result)
            }};
        }
        match self {
            Self::ListModels => {
                if args.as_object().is_none_or(|args| !args.is_empty()) {
                    return error(Some(id), -32602, "Invalid tool arguments");
                }
                if let Err(error) = gateway.access(grant, Permission::ReadRequests).await {
                    return tool_result::<()>(id, Err(error));
                }
                tool_result(id, Ok(gateway.models(&gateway.catalog.current())))
            }
            Self::GetModelSchema => {
                let Ok(args) = decode(args) else {
                    return error(Some(id), -32602, "Invalid model arguments");
                };
                if let Err(error) = gateway.access(grant, Permission::ReadRequests).await {
                    return tool_result::<()>(id, Err(error));
                }
                tool_result(id, gateway.model(&gateway.catalog.current(), args))
            }
            Self::Quote => scoped_read!(load_quote, "Invalid generation arguments", settings),
            Self::Submit => {
                let Ok(args) = decode(args) else { return error(Some(id), -32602, "Invalid submission arguments") };
                // Keep the submission future off the RPC stack.
                let submitted = Box::pin(gateway.submit(settings, grant, args)).await;
                mutation_result(id, settings, submitted)
            }
            Self::ListRequests => scoped_read!(load_history),
            Self::GetRequest => scoped_read!(load_status),
            Self::GetResult => {
                let Ok(args) = decode(args) else {
                    return error(Some(id), -32602, "Invalid tool arguments");
                };
                let loaded = gateway.load_result(grant, &args).await;
                let current = match oauth::reauthenticate(
                    &gateway.state, settings, headers, grant, Permission::ReadRequests.as_str(),
                ).await {
                    Ok(current) => current,
                    Err(error) => return error,
                };
                let result = match loaded {
                    Ok(result) => gateway.finish_result(&current, result).await,
                    Err(error) => Err(error),
                };
                match result {
                    Err(ApiError::Unauthorized(_)) => oauth::challenge(settings, None),
                    result => tool_result(id, result),
                }
            }
            Self::GetTrace => scoped_read!(load_trace),
            Self::Cancel => {
                let Ok(args) = decode(args) else {
                    return error(Some(id), -32602, "Invalid tool arguments");
                };
                mutation_result(id, settings, gateway.cancel(grant, args).await)
            }
            Self::Usage => {
                let Ok(args) = decode(args) else {
                    return error(Some(id), -32602, "Invalid tool arguments");
                };
                let report = match gateway.usage(grant, args).await {
                    Ok(report) => report,
                    Err(error) => return tool_result::<()>(id, Err(error)),
                };
                let current = match oauth::reauthenticate(
                    &gateway.state, settings, headers, grant, Permission::ReadUsage.as_str(),
                ).await {
                    Ok(current) => current,
                    Err(error) => return error,
                };
                let result = gateway.access(&current, Permission::ReadUsage).await
                    .and_then(|access| report.confirm_scope(&access));
                tool_result(id, result)
            }
        }
    }
}

fn mutation_result<T: Serialize>(id: ValueId, settings: &super::Settings, result: ApiResult<T>) -> Response {
    if matches!(&result, Err(ApiError::Unauthorized(_))) {
        return oauth::challenge(settings, None);
    }
    tool_result(id, result)
}

fn generation_schema() -> Value {
    let ratio = json!({"type":"string","pattern":"^[0-9]{1,3}:[0-9]{1,3}$"});
    let tolerance = json!({"type":"integer","minimum":0,"maximum":super::super::routing_policy::MAX_TOLERANCE_BPS});
    let image = object(json!({
        "kind": {"const":"image"}, "count": {"type":"integer","minimum":1,"maximum":8},
        "aspect_ratio": ratio, "max_relative_error_bps":tolerance
    }), &["kind", "count", "aspect_ratio"]);
    let video = object(json!({
        "kind": {"const":"video"}, "duration_seconds":{"type":"integer","minimum":1,"maximum":120},
        "aspect_ratio":ratio, "resolution":{"type":"string"}, "max_relative_error_bps":tolerance
    }), &["kind", "duration_seconds", "aspect_ratio", "resolution"]);
    let audio = object(json!({
        "kind": {"const":"audio"}, "duration_seconds":{"type":"integer","minimum":1,"maximum":120},
        "format":{"type":"string"}
    }), &["kind", "duration_seconds", "format"]);
    let mesh = object(json!({"kind":{"const":"mesh"}, "format":{"type":"string"}}), &["kind", "format"]);
    object(json!({
        "model": {"type":"string"}, "prompt":{"type":"string","minLength":1,"maxLength":4000},
        "max_total_usd_nanos":{"type":"integer","minimum":0,"description":"Maximum estimate in one-billionths of a US dollar. USD 0.05 is 50000000."},
        "preferred_providers":{"type":"array","uniqueItems":true,"items":{"type":"string","pattern":"^[a-z][a-z0-9_-]{0,63}$"},"description":"Provider priority. Use an empty array to rank by estimated cost."},
        "media":{"oneOf":[image,video,audio,mesh]}
    }), &["model", "prompt", "max_total_usd_nanos", "media"])
}

fn query_schema<T: IntoParams>() -> Value {
    // OAuth binds the account and project. Share the remaining parameters with HTTP.
    let properties = T::into_params(|| None).into_iter().filter_map(|parameter| {
        let schema = match parameter.name.as_str() {
            "account_id" | "project_id" => return None,
            "provider" => Provider::schema(),
            "group_by" => GroupBy::schema(),
            _ => parameter.schema.expect("query parameter schema"),
        };
        let mut schema = serde_json::to_value(schema).expect("query schema serializes");
        if let Some(description) = parameter.description {
            schema["description"] = Value::String(description);
        }
        if matches!(parameter.name.as_str(), "app_ref" | "client_ref") {
            schema["minLength"] = json!(1);
            schema["maxLength"] = json!(64);
        }
        Some((parameter.name, schema))
    }).collect();
    object(Value::Object(properties), &[])
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
}

fn decode<T: DeserializeOwned>(args: &Value) -> Result<T, serde_json::Error> {
    T::deserialize(args)
}

fn response(id: ValueId, result: impl Serialize) -> Response {
    Json(RpcResult { jsonrpc: "2.0", id, result }).into_response()
}

fn error(id: Option<ValueId>, code: i32, message: &'static str) -> Response {
    Json(RpcError { jsonrpc: "2.0", id, error: ErrorBody { code, message } }).into_response()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolResult<T> {
    content: [Text; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_content: Option<T>,
    is_error: bool,
}

#[derive(Serialize)]
struct Text {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

fn tool_result<T: Serialize>(id: ValueId, outcome: ApiResult<T>) -> Response {
    let (value, text) = match outcome {
        Ok(value) => match serde_json::to_string(&value) {
            Ok(text) if text.len() <= 65_536 => (Some(value), text),
            _ => (None, "Result exceeds the connector response limit. Narrow the query or open TokenCraft.".into()),
        },
        Err(error) => {
            let text = match error {
                ApiError::BadRequest(text) | ApiError::Forbidden(text) | ApiError::NotFound(text) | ApiError::Conflict(text)
                | ApiError::ArchiveRetrievalRequired(text) | ApiError::NotImplemented(text)
                | ApiError::ServiceUnavailable(text) | ApiError::TooManyRequests { message: text, .. } => text,
                ApiError::QuoteStale => crate::error::QUOTE_STALE_MESSAGE.into(),
                ApiError::BudgetExceeded => crate::error::MONTHLY_BUDGET_MESSAGE.into(),
                ApiError::ManagedCreditsPaused | ApiError::InsufficientCredits => error.message().into(),
                ApiError::ActiveRequestLimit { .. } => crate::error::ACTIVE_REQUEST_LIMIT_MESSAGE.into(),
                ApiError::SubmissionRateLimit(seconds) => format!(
                    "{}. Retry after {seconds}s with the same idempotency key.",
                    crate::error::SUBMISSION_RATE_MESSAGE,
                ),
                ApiError::AdmissionsPaused => format!(
                    "{}. Retry after 5s with the same idempotency key.",
                    crate::error::ADMISSIONS_PAUSED_MESSAGE,
                ),
                ApiError::DatabaseBusy => "Database work is busy. Retry after 2 seconds with the same idempotency key.".into(),
                ApiError::ProviderCredentialUnavailable => crate::error::PROVIDER_CREDENTIAL_MESSAGE.into(),
                ApiError::UsageCapacity | ApiError::UsageReportTimeout
                | ApiError::RequestHistoryCapacity | ApiError::RequestHistoryTimeout
                | ApiError::RoutingEvidenceBusy | ApiError::ModelReviewsBusy | ApiError::InputAssetCapacity
                | ApiError::ReceiptRecoveryBusy | ApiError::StatusReadBusy | ApiError::ResultReadBusy
                | ApiError::CancellationBusy | ApiError::ContentMutationBusy | ApiError::ContentReadBusy => error.message().into(),
                ApiError::ExportCapacity => crate::error::EXPORT_CAPACITY_MESSAGE.into(),
                ApiError::ArtifactDownloadCapacity => crate::error::ARTIFACT_DOWNLOAD_CAPACITY_MESSAGE.into(),
                ApiError::PasswordCapacity => crate::error::PASSWORD_CAPACITY_MESSAGE.into(),
                ApiError::ImageCapacity => crate::error::IMAGE_CAPACITY_MESSAGE.into(),
                ApiError::Unauthorized(_) => "Reconnect TokenCraft.".into(),
                ApiError::DatabaseWait(_) | ApiError::Internal(_) => "TokenCraft could not complete this operation.".into(),
            };
            (None, text)
        }
    };
    response(id, ToolResult {
        content: [Text { kind: "text", text }],
        is_error: value.is_none(),
        structured_content: value,
    })
}
