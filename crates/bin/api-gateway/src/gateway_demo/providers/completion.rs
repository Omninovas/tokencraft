use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    Json,
};
use db_queries::gateway_requests::connector_completions;
use ring::hmac;
use serde::{Deserialize, Serialize};

use super::{connector::ReadError, ProviderRuntime};
use crate::{
    error::{ApiError, ApiResult},
    gateway_demo::{handlers::parse_request_id, RequestErrorResponse},
    state::AppState,
};

pub(super) struct CompletionTokens(hmac::Key);

#[derive(Serialize)]
pub(super) struct CompletionGrant {
    path: String,
    token: String,
}

impl CompletionTokens {
    pub(super) fn new(root: &[u8; 32]) -> Self {
        let key = hmac::Key::new(hmac::HMAC_SHA256, root);
        let domain = hmac::sign(&key, b"tokencraft/connector-completion/hmac/v1");
        Self(hmac::Key::new(hmac::HMAC_SHA256, domain.as_ref()))
    }

    pub(super) fn issue(&self, id: &str, binding: Option<&str>) -> CompletionGrant {
        CompletionGrant {
            path: format!("/v1/connector-jobs/{id}/completion"),
            token: hex::encode(hmac::sign(&self.0, &Self::message(id, binding)).as_ref()),
        }
    }

    fn message(id: &str, binding: Option<&str>) -> Vec<u8> {
        let mut message = id.as_bytes().to_vec();
        if let Some(binding) = binding {
            message.push(0);
            message.extend_from_slice(binding.as_bytes());
        }
        message
    }

    fn verify(&self, id: &str, token: &str, binding: Option<&str>) -> bool {
        let mut digest = [0u8; 32];
        hex::decode_to_slice(token, &mut digest).is_ok()
            && hmac::verify(&self.0, &Self::message(id, binding), &digest).is_ok()
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompletionHint {
    version: u8,
}

#[utoipa::path(
    post, path = "/v1/connector-jobs/{id}/completion", operation_id = "notifyConnectorCompletion", tag = "native",
    summary = "Notify the gateway that a connector job has a terminal status",
    params(("id" = String, Path, description = "The request ID supplied to the connector.")),
    request_body = CompletionHint,
    security(("connector_completion_token" = [])),
    responses((status = 204, description = "The notification was accepted. Replays are safe."),
              (status = "default", response = RequestErrorResponse)),
)]
pub(crate) async fn receive(
    State(state): State<AppState>,
    Extension(runtime): Extension<Option<Arc<ProviderRuntime>>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    Json(hint): Json<CompletionHint>,
) -> ApiResult<StatusCode> {
    let id = parse_request_id(&raw)?;
    let denied = || ApiError::Unauthorized("invalid connector completion token".into());
    let mut authorization = headers.get_all(AUTHORIZATION).iter();
    let token = authorization.next().and_then(|header| header.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer ")).ok_or_else(denied)?;
    if authorization.next().is_some() || token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(denied());
    }
    let runtime = runtime.as_ref().ok_or_else(denied)?;
    let binding = if runtime.completion_tokens.verify(id.as_str(), token, None) {
        None
    } else {
        let active = connector_completions::active_binding(&state.pool, &id).await?
            .filter(|active| runtime.completion_tokens.verify(id.as_str(), token, Some(active)))
            .ok_or_else(denied)?;
        Some(active)
    };
    if hint.version != 1 {
        return Err(ApiError::BadRequest("unsupported completion notification version".into()));
    }
    connector_completions::receive(&state.pool, &id, binding.as_deref()).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn recover(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    lookup: &connector_completions::Lookup,
) -> sqlx::Result<()> {
    if let Some(connector) = runtime.connectors.by_digest(&lookup.binding_digest) {
        match connector.lookup(&lookup.request_id, lookup.trace_id.as_deref()).await {
            Ok(handle) => connector_completions::reconcile(pool, lookup, &handle).await?,
            Err(ReadError::RetryAfter(delay)) => connector_completions::defer_lookup(pool, lookup, delay).await?,
            Err(ReadError::Unavailable) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::CompletionTokens;

    #[test]
    fn a_completion_token_is_bound_to_its_request_and_gateway() {
        let signer = CompletionTokens::new(&[3; 32]);
        let grant = signer.issue("req_first", None);
        assert!(signer.verify("req_first", &grant.token, None));
        assert!(!signer.verify("req_second", &grant.token, None));
        assert!(!CompletionTokens::new(&[4; 32]).verify("req_first", &grant.token, None));
        assert!(!signer.verify("req_first", "bad", None));
        let bound = signer.issue("req_first", Some("first-binding"));
        assert_eq!(bound.token.len(), 64);
        assert!(signer.verify("req_first", &bound.token, Some("first-binding")));
        assert!(!signer.verify("req_first", &bound.token, Some("different-binding")));
        assert!(!signer.verify("req_first", &bound.token, None));
    }
}
