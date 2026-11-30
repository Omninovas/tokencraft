use axum::{body::Bytes, http::HeaderMap};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, SemaphorePermit};
use utoipa::ToSchema;

use super::{
    artifacts,
    catalog::digest,
    handlers::single_header,
    quote::{Quote, QuoteInput, Workload},
};
use super::{
    requests::{AdmissionInput, QuoteSelection, APP_REF},
    CLIENT_REF, MAX_COST_NANOS, WEBHOOK_SUBSCRIPTION_ID,
};
use crate::{
    error::{ApiError, ApiResult},
    image_input,
};

pub(super) const PATH: &str = "/v1/image/edits";
// Leave room for JSON escaping of the prompt as well as the routing fields.
pub(super) const MAX_BODY_BYTES: usize = artifacts::MAX_BYTES.div_ceil(3) * 4 + 32 * 1024;
const MAX_IN_FLIGHT: usize = 8;
static EDIT_SLOTS: Semaphore = Semaphore::const_new(MAX_IN_FLIGHT);
pub(super) type EditSlot = SemaphorePermit<'static>;

pub(super) fn reserve_slot() -> ApiResult<EditSlot> {
    EDIT_SLOTS
        .try_acquire()
        .map_err(|_| ApiError::ImageCapacity)
}

pub(super) async fn parse(
    body: Bytes,
    headers: HeaderMap,
    slot: EditSlot,
) -> ApiResult<(AdmissionInput, bool, EditSlot)> {
    // The blocking task owns the slot until it returns, even if the caller disconnects.
    tokio::task::spawn_blocking(move || {
        let request: ImageEditRequest = serde_json::from_slice(&body).map_err(|_| {
            ApiError::BadRequest("invalid media request body or upload size".into())
        })?;
        let (admission, dry_run) = request.into_admission(&headers)?;
        Ok((admission, dry_run, slot))
    })
    .await
    .map_err(|error| ApiError::Internal(format!("image edit input worker failed: {error}")))?
}

#[derive(Serialize, ToSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum ImageEditPreviewOrReplay {
    Quote(super::catalog::ModelQuote),
    Replay(super::requests::AcceptedRequest),
}

#[utoipa::path(
    post, path = "/v1/image/edits", operation_id = "submitImageEdit", tag = "media",
    summary = "Quote or submit a private image edit",
    description = "Preview with dry_run and the source PNG's SHA-256. Submit with the sealed quote, the PNG, and an Idempotency-Key. Routes must explicitly support image edits.",
    request_body = ImageEditRequest,
    params(super::access::ScopeQuery,
        ("Idempotency-Key" = Option<String>, Header, description = "Required for submission."),
        ("x-tokencraft-client-ref" = Option<String>, Header, description = "Optional client scope."),
        ("x-tokencraft-max-cost-nanos" = Option<i64>, Header, description = "Cost cap in USD nanodollars. Alternatively set input.max_total_usd_nanos.")),
    responses(
        (status = 200, description = "Scoped quote preview or accepted receipt replay", body = ImageEditPreviewOrReplay),
        (status = 202, description = "Edit queued", body = super::requests::AcceptedRequest),
        (status = 409, description = "Quote changed or the idempotency key has another intent", body = crate::error::GatewayError),
        (status = 429, description = "Request or submission limit", body = crate::error::GatewayError,
          headers(("Retry-After" = u32, description = "Suggested retry delay in seconds."))),
        (status = 503, description = "Processing capacity or queue unavailable", body = crate::error::GatewayError,
          headers(("Retry-After" = u32, description = "Suggested retry delay in seconds when supplied."))),
        (status = "default", response = super::RequestErrorResponse),
    ),
    security(("project_api_key" = []), ("session_cookie" = []), ("api_key" = []))
)]
#[allow(dead_code)]
pub(super) fn submit() {}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageEditRequest {
    /// Image workload, output shape, and routing constraints.
    input: QuoteInput,
    prompt: String,
    /// Lowercase SHA-256 of the original PNG bytes.
    #[schema(min_length = 64, max_length = 64, pattern = "^[0-9a-f]{64}$")]
    source_sha256: String,
    /// Standard base64 of a PNG up to 2 MiB. Omit in a dry run.
    source_image_base64: Option<String>,
    /// Quote from a dry run with the same source SHA-256 and workload.
    quote_id: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

pub(super) struct Source {
    pub(super) sha256: String,
    pub(super) png: Option<Bytes>,
}

impl Source {
    pub(super) fn bind_quote(&self, quote: &mut Quote) {
        quote.id = format!(
            "quo_{}",
            digest(format!("image-edit-v1/{}/{}", quote.id, self.sha256))
        );
        quote.image_edit = true;
    }

    pub(super) async fn validate_png(&self) -> ApiResult<()> {
        let bytes = self.png.clone().ok_or_else(|| {
            ApiError::BadRequest("image edit admission requires a source PNG".into())
        })?;
        image_input::process(bytes, Some(artifacts::PNG.into()), |_, _| Ok(())).await
    }
}

impl ImageEditRequest {
    fn into_admission(mut self, headers: &HeaderMap) -> ApiResult<(AdmissionInput, bool)> {
        if self.input.operation.is_some() {
            return Err(ApiError::BadRequest(
                "use /v1/requests for typed image edit operations".into(),
            ));
        }
        if !matches!(self.input.workload, Workload::Image { count: 1..=4, .. }) {
            return Err(ApiError::BadRequest(
                "image edits require an image workload with one to four outputs".into(),
            ));
        }
        if self.source_sha256.len() != 64
            || !self
                .source_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ApiError::BadRequest(
                "source_sha256 must be a lowercase SHA-256 digest".into(),
            ));
        }
        if self.prompt.trim().is_empty() || self.prompt.len() > 4000 {
            return Err(ApiError::BadRequest(
                "supply a non-empty image edit prompt of up to 4000 bytes".into(),
            ));
        }
        if let Some(cap) = single_header(headers, MAX_COST_NANOS)? {
            if self.input.max_total_usd_nanos.is_some() {
                return Err(ApiError::BadRequest(
                    "supply only one estimated cost cap".into(),
                ));
            }
            self.input.max_total_usd_nanos = Some(
                cap.parse()
                    .map_err(|_| ApiError::BadRequest("invalid nano-USD cost cap".into()))?,
            );
        }
        let png = match (
            self.dry_run,
            self.quote_id.as_deref(),
            self.source_image_base64,
        ) {
            (true, None, None) => None,
            (true, _, _) => {
                return Err(ApiError::BadRequest(
                    "omit quote_id and image bytes in a preview".into(),
                ))
            }
            (false, Some(id), Some(encoded))
                if super::quote_seals::is_sealed(id) && super::quote_seals::valid_id(id) =>
            {
                let bytes = STANDARD
                    .decode(encoded)
                    .ok()
                    .filter(|bytes| (1..=artifacts::MAX_BYTES).contains(&bytes.len()))
                    .ok_or_else(|| {
                        ApiError::BadRequest("supply a base64 PNG up to 2 MiB".into())
                    })?;
                if digest(&bytes) != self.source_sha256 {
                    return Err(ApiError::BadRequest(
                        "source_sha256 does not match the image bytes".into(),
                    ));
                }
                Some(Bytes::from(bytes))
            }
            (false, _, _) => {
                return Err(ApiError::BadRequest(
                    "submit an image edit with its sealed quote and PNG".into(),
                ))
            }
        };
        Ok((
            AdmissionInput {
                selection: QuoteSelection::ImageEdit {
                    quote_id: self.quote_id,
                    source: Source {
                        sha256: self.source_sha256,
                        png,
                    },
                },
                pinned_offer_id: None,
                input: self.input,
                client_ref: single_header(headers, CLIENT_REF)?.map(str::to_owned),
                app_ref: single_header(headers, APP_REF)?.map(str::to_owned),
                webhook_subscription_id: single_header(headers, WEBHOOK_SUBSCRIPTION_ID)?
                    .map(str::to_owned),
                messages: None,
                image_prompt: Some(self.prompt),
                video_prompt: None,
                audio_prompt: None,
                mesh_prompt: None,
                chat_options: Default::default(),
                chat_parameters: Default::default(),
                inference: None,
                stream: false,
            },
            self.dry_run,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_slots_limit_buffered_requests_and_return_on_drop() {
        let mut slots = (0..MAX_IN_FLIGHT)
            .map(|_| reserve_slot().unwrap())
            .collect::<Vec<_>>();
        let error = reserve_slot().unwrap_err();
        let response = axum::response::IntoResponse::into_response(error);
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(response.headers()["retry-after"], "2");
        slots.pop();
        assert!(reserve_slot().is_ok());
    }
}
