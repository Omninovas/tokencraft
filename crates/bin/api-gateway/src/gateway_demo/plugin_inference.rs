//! Connector operations reuse the admitted request, provider queue, and result records.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use db_queries::gateway_requests::RequestScope;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::access::{self, Access, GatewayCaller, Permission, ScopeQuery};
use super::capabilities::{
    AssetReference, AssetSource, InputKind, InputMetadata, OperationInput, OperationKind, OutputFormat,
};
use super::catalog::{Provider, valid_identifier};
use super::catalog_refresh::CatalogStore;
use super::data_handling::DataRequirements;
use super::handlers::{idempotency_key, receipt, single_header};
use super::operation_assets::WorkflowAsset;
use super::providers::ProviderRuntime;
use super::quote::{QuoteInput, Workload};
use super::quote_seals::QuoteSeals;
use super::requests::{self, AdmissionInput, QuoteSelection};
use super::webhooks::WebhookConfig;
use super::{CLIENT_REF, WEBHOOK_SUBSCRIPTION_ID};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

const MAX_TEXT_BYTES: usize = 128 * 1024;
pub(super) const MAX_AUDIO_INPUT: usize = 3 * 1024 * 1024;

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PluginInput {
    SpeechSynthesis {
        text: String,
        voice: String,
    },
    Transcription {
        audio: AssetSource,
        byte_length: u32,
        language: Option<String>,
    },
    Embeddings {
        input: Vec<String>,
        dimensions: Option<u16>,
    },
    Rerank {
        query: String,
        documents: Vec<String>,
        top_n: Option<u16>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MeteringUnit {
    Characters,
    AudioBytes,
    TextBytes,
    Documents,
}

pub(super) fn unit(operation: OperationKind) -> Option<MeteringUnit> {
    Some(match operation {
        OperationKind::SpeechSynthesis => MeteringUnit::Characters,
        OperationKind::Transcription => MeteringUnit::AudioBytes,
        OperationKind::Embeddings => MeteringUnit::TextBytes,
        OperationKind::Rerank => MeteringUnit::Documents,
        _ => return None,
    })
}

pub(super) struct Terms {
    pub(super) operation: OperationInput,
    pub(super) workload: Workload,
}

pub(super) enum AdmissionInference {
    Native(PluginInput),
    WorkflowTranscription { asset: WorkflowAsset, language: Option<String> },
}

impl From<PluginInput> for AdmissionInference {
    fn from(input: PluginInput) -> Self {
        Self::Native(input)
    }
}

impl AdmissionInference {
    pub(super) fn terms(&self) -> ApiResult<Terms> {
        let (asset, language) = match self {
            Self::Native(input) => return input.terms(),
            Self::WorkflowTranscription { asset, language } => (asset, language),
        };
        let byte_length = u32::try_from(asset.bytes.len()).map_err(|_| invalid_input())?;
        let units = transcription_units(byte_length, language.as_deref())?;
        if asset.role != InputKind::ReferenceAudio || !asset.role.accepts(&asset.media_type) {
            return Err(invalid_input());
        }
        let mut operation = OperationInput::new(OperationKind::Transcription);
        operation.output.format = Some(OutputFormat::Json);
        operation.verified_inputs.push(InputMetadata {
            kind: InputKind::ReferenceAudio,
            media_type: asset.media_type.clone(),
            byte_length,
            dimensions: None,
        });
        Ok(Terms {
            operation,
            workload: Workload::Inference {
                operation: OperationKind::Transcription,
                units: units as u32,
                results: None,
                dimensions: None,
            },
        })
    }

    pub(super) fn intent(&self) -> serde_json::Result<Vec<u8>> {
        match self {
            Self::Native(input) => serde_json::to_vec(&("plugin_inference_v1", input)),
            Self::WorkflowTranscription { asset, language } => serde_json::to_vec(&(
                "workflow_transcription_v1", &asset.origin, &asset.media_type, &asset.sha256, language,
            )),
        }
    }

    pub(super) fn retained_reference(&self) -> serde_json::Result<Option<Vec<u8>>> {
        match self {
            Self::Native(input @ PluginInput::Transcription { .. }) => serde_json::to_vec(input).map(Some),
            Self::Native(_) => Ok(None),
            Self::WorkflowTranscription { asset, language } => serde_json::to_vec(&serde_json::json!({
                "type": "transcription",
                "audio": asset.origin,
                "byte_length": asset.bytes.len(),
                "language": language,
            })).map(Some),
        }
    }

    pub(super) async fn materialize(
        &self,
        pool: &db::PgPool,
        scope: RequestScope<'_>,
        access: &Access,
        providers: Option<&ProviderRuntime>,
    ) -> ApiResult<Payload> {
        match self {
            Self::Native(input) => input.materialize(pool, scope, access, providers).await,
            Self::WorkflowTranscription { asset, language } => Ok(transcription_payload(
                asset.media_type.clone(), &asset.bytes, language.clone(),
            )),
        }
    }
}

fn invalid_input() -> ApiError {
    ApiError::BadRequest("invalid connector inference input".into())
}

fn transcription_units(byte_length: u32, language: Option<&str>) -> ApiResult<usize> {
    if language.is_some_and(|lang| !valid_identifier(lang) || lang.len() > 24)
        || !(1..=MAX_AUDIO_INPUT).contains(&(byte_length as usize))
    {
        return Err(invalid_input());
    }
    Ok(byte_length as usize)
}

fn transcription_payload(media_type: String, bytes: &[u8], language: Option<String>) -> Payload {
    Payload::Transcription {
        audio: AudioAsset { media_type, data_base64: STANDARD.encode(bytes) },
        language,
    }
}

impl PluginInput {
    fn operation(&self) -> OperationKind {
        match self {
            Self::SpeechSynthesis { .. } => OperationKind::SpeechSynthesis,
            Self::Transcription { .. } => OperationKind::Transcription,
            Self::Embeddings { .. } => OperationKind::Embeddings,
            Self::Rerank { .. } => OperationKind::Rerank,
        }
    }

    pub(super) fn terms(&self) -> ApiResult<Terms> {
        let kind = self.operation();
        let mut operation = OperationInput::new(kind);
        operation.output.format = Some(if kind == OperationKind::SpeechSynthesis {
            OutputFormat::Wav
        } else {
            OutputFormat::Json
        });
        let invalid = invalid_input;
        let (units, results, dimensions) = match self {
            Self::SpeechSynthesis { text, voice } => {
                if !valid_text(text) || text.chars().count() > 10_000 || !valid_identifier(voice) {
                    return Err(invalid());
                }
                (text.chars().count(), None, None)
            }
            Self::Transcription {
                audio,
                byte_length,
                language,
            } => {
                let units = transcription_units(*byte_length, language.as_deref())?;
                operation.assets.push(AssetReference {
                    kind: InputKind::ReferenceAudio,
                    source: audio.clone(),
                });
                (units, None, None)
            }
            Self::Embeddings { input, dimensions } => {
                if !(1..=64).contains(&input.len())
                    || input.iter().any(|text| !valid_text(text))
                    || dimensions.is_some_and(|value| !(1..=4096).contains(&value))
                {
                    return Err(invalid());
                }
                (
                    input.iter().map(String::len).sum::<usize>(),
                    Some(input.len() as u16),
                    *dimensions,
                )
            }
            Self::Rerank {
                query,
                documents,
                top_n,
            } => {
                if !(1..=64).contains(&documents.len())
                    || !valid_text(query)
                    || documents.iter().any(|text| !valid_text(text))
                    || documents.iter().map(String::len).sum::<usize>() + query.len()
                        > MAX_TEXT_BYTES
                {
                    return Err(invalid());
                }
                let top_n = top_n.unwrap_or(documents.len().min(10) as u16);
                if !(1..=documents.len() as u16).contains(&top_n) {
                    return Err(invalid());
                }
                (documents.len(), Some(top_n), None)
            }
        };
        if units == 0 || (kind != OperationKind::Transcription && units > MAX_TEXT_BYTES) {
            return Err(invalid());
        }
        Ok(Terms {
            operation,
            workload: Workload::Inference {
                operation: kind,
                units: units as u32,
                results,
                dimensions,
            },
        })
    }

    pub(super) async fn materialize(
        &self,
        pool: &db::PgPool,
        scope: RequestScope<'_>,
        access: &Access,
        providers: Option<&ProviderRuntime>,
    ) -> ApiResult<Payload> {
        Ok(match self.clone() {
            Self::SpeechSynthesis { text, voice } => Payload::SpeechSynthesis { text, voice },
            Self::Transcription {
                audio,
                byte_length,
                language,
            } => {
                let (bytes, media_type, _) = super::operation_assets::read_asset(
                    pool,
                    scope,
                    access,
                    providers,
                    &AssetReference {
                        kind: InputKind::ReferenceAudio,
                        source: audio,
                    },
                )
                .await?;
                if bytes.len() != byte_length as usize
                    || !InputKind::ReferenceAudio.accepts(&media_type)
                {
                    return Err(ApiError::BadRequest(
                        "audio asset type or size does not match the inference quote".into(),
                    ));
                }
                transcription_payload(media_type, &bytes, language)
            }
            Self::Embeddings { input, dimensions } => Payload::Embeddings { input, dimensions },
            Self::Rerank {
                query,
                documents,
                top_n,
            } => {
                let top_n = top_n.unwrap_or(documents.len().min(10) as u16);
                Payload::Rerank {
                    query,
                    documents,
                    top_n,
                }
            }
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Payload {
    SpeechSynthesis {
        text: String,
        voice: String,
    },
    Transcription {
        audio: AudioAsset,
        language: Option<String>,
    },
    Embeddings {
        input: Vec<String>,
        dimensions: Option<u16>,
    },
    Rerank {
        query: String,
        documents: Vec<String>,
        top_n: u16,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AudioAsset {
    media_type: String,
    data_base64: String,
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_TEXT_BYTES && !text.contains('\0')
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum StructuredResult {
    Transcription {
        text: String,
    },
    Embeddings {
        #[serde(deserialize_with = "embedding_vectors")]
        embeddings: Vec<Vec<f32>>,
    },
    Rerank {
        ranking: Vec<Ranking>,
    },
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ranking {
    index: u16,
    #[serde(deserialize_with = "ranking_score")]
    score: f64,
}

// The JSON precision feature buffers decimal tokens as numbers in tagged results.
fn embedding_vectors<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<Vec<Vec<f32>>, D::Error> {
    Vec::<Vec<serde_json::Number>>::deserialize(decoder)?
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|number| {
                    number
                        .as_f64()
                        .map(|value| value as f32)
                        .ok_or_else(|| serde::de::Error::custom("invalid embedding element"))
                })
                .collect()
        })
        .collect()
}

fn ranking_score<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<f64, D::Error> {
    serde_json::Number::deserialize(decoder)?
        .as_f64()
        .ok_or_else(|| serde::de::Error::custom("invalid ranking score"))
}

impl StructuredResult {
    pub(super) fn validate(&self, terms: &Workload) -> bool {
        match (self, terms) {
            (
                Self::Transcription { text },
                Workload::Inference {
                    operation: OperationKind::Transcription,
                    ..
                },
            ) => !text.contains('\0') && text.len() <= MAX_TEXT_BYTES,
            (
                Self::Embeddings { embeddings },
                Workload::Inference {
                    operation: OperationKind::Embeddings,
                    results: Some(count),
                    dimensions,
                    ..
                },
            ) => {
                let size = embeddings.first().map(Vec::len).unwrap_or_default();
                embeddings.len() == usize::from(*count)
                    && (1..=4096).contains(&size)
                    && dimensions.is_none_or(|expected| size == usize::from(expected))
                    && embeddings
                        .iter()
                        .all(|row| row.len() == size && row.iter().all(|item| item.is_finite()))
            }
            (
                Self::Rerank { ranking },
                Workload::Inference {
                    operation: OperationKind::Rerank,
                    units,
                    results: Some(count),
                    ..
                },
            ) => {
                let mut seen = std::collections::BTreeSet::new();
                ranking.len() == usize::from(*count)
                    && ranking
                        .windows(2)
                        .all(|items| items[0].score >= items[1].score)
                    && ranking.iter().all(|item| {
                        u32::from(item.index) < *units
                            && item.score.is_finite()
                            && seen.insert(item.index)
                    })
            }
            _ => false,
        }
    }
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InferenceRequest {
    model: String,
    input: PluginInput,
    quote_id: Option<String>,
    pinned_offer_id: Option<String>,
    max_total_usd_nanos: Option<i64>,
    preferred_providers: Option<Vec<Provider>>,
    data_requirements: Option<DataRequirements>,
}

pub(super) struct Gateway<'a> {
    pub(super) state: &'a AppState,
    pub(super) catalog: &'a CatalogStore,
    pub(super) providers: Option<&'a ProviderRuntime>,
    pub(super) webhooks: Option<&'a WebhookConfig>,
    pub(super) seals: &'a QuoteSeals,
}

impl Gateway<'_> {
    pub(super) async fn enqueue(
        &self,
        body: InferenceRequest,
        access: &Access,
        headers: &HeaderMap,
        key: &str,
    ) -> ApiResult<(requests::AcceptedRequest, bool)> {
        let client = single_header(headers, CLIENT_REF)?;
        let terms = body.input.terms()?;
        let selection = body
            .quote_id
            .map_or(QuoteSelection::Automatic, QuoteSelection::Declared);
        let admission = AdmissionInput {
            selection,
            pinned_offer_id: body.pinned_offer_id,
            input: QuoteInput {
                model: body.model,
                workload: terms.workload,
                provider: None,
                preferred_providers: body.preferred_providers,
                fallback_offer_ids: Vec::new(),
                offer_thresholds: None,
                max_total_usd_nanos: body.max_total_usd_nanos,
                data_requirements: body.data_requirements,
                operation: Some(terms.operation),
                min_quality: None,
                min_usage_accounts: None,
            },
            client_ref: client.map(str::to_owned),
            app_ref: single_header(headers, requests::APP_REF)?.map(str::to_owned),
            webhook_subscription_id: single_header(headers, WEBHOOK_SUBSCRIPTION_ID)?
                .map(str::to_owned),
            messages: None,
            chat_options: Default::default(),
            chat_parameters: Default::default(),
            image_prompt: None,
            video_prompt: None,
            audio_prompt: None,
            mesh_prompt: None,
            inference: Some(body.input.into()),
            stream: false,
        };
        requests::submit(
            &self.state.pool,
            self.catalog,
            self.webhooks,
            self.providers,
            Some(self.seals),
            access,
            key,
            admission,
        )
        .await
    }
}

/// Enqueue a speech, transcription, embeddings, or reranking operation.
#[utoipa::path(
    post, path = "/v1/inference", operation_id = "createConnectorInference",
    tag = "native", request_body = InferenceRequest,
    security(("api_key" = []), ("project_api_key" = [])),
    params(("Idempotency-Key" = String, Header, description = "Stable key for the request intent.")),
    responses(
        (status = 202, description = "The inference job was admitted.", body = requests::AcceptedRequest),
        (status = 200, description = "The original admitted job.", body = requests::AcceptedRequest),
        (status = 503, description = "Input asset storage is busy or admission is temporarily unavailable.", body = crate::error::GatewayError,
            headers(("Retry-After" = u32, description = "Wait before retrying the same intent and idempotency key, in seconds."))),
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
    Json(body): Json<InferenceRequest>,
) -> ApiResult<Response> {
    let access = access::resolve(&state, caller, query, Permission::SubmitRequests).await?;
    let gateway = Gateway {
        state: &state,
        catalog: &catalog,
        providers: providers.as_deref(),
        webhooks: webhooks.as_deref(),
        seals: &seals,
    };
    let (accepted, replay) = gateway
        .enqueue(body, &access, &headers, idempotency_key(&headers)?)
        .await?;
    Ok(receipt(accepted, replay)?.into_response())
}
