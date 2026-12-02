use std::{
    collections::BTreeMap,
    future::Future,
    io::{Cursor, Read},
    time::{Duration, SystemTime},
};

use anyhow::{ensure, Context};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{codecs::png::PngDecoder, ImageDecoder, Limits};
use reqwest::{header, Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

use db_queries::gateway_requests::workflow_frames;

use super::super::{
    artifacts::{self, FetchedImage, FetchedMedia},
    capabilities::{Dimensions, InputKind, InputMetadata, OperationKind},
    catalog::{digest, valid_identifier, Adapter, Catalog, Offer},
    cost_reconciliation::adapter as billing,
    quote::Workload,
    retry_after,
};
use super::{
    audio_format, mesh_format,
    completion::{CompletionGrant, CompletionTokens},
    payloads::Payloads,
    queue::{read_body, Observation, RateLimit, ResponseError, Submission},
    video,
};
use db_queries::gateway_requests::{queued_runs::{ClaimedQueuePoll, ProviderCharge}, ClaimedProviderRun};

use crate::middleware::trace_context::attach_provider_trace;

const CONFIG: &str = "TOKENCRAFT_CONNECTORS";
const VERSION: u8 = 1;
const MAX_SUBMISSION_BACKOFF_MS: i32 = 60_000;
pub(in crate::gateway_demo) const MAX_CONFIG_BYTES: u64 = 32 * 1024;
pub(in crate::gateway_demo) const MAX_BINDINGS: usize = 64;

// Asset payloads and output settings supported by the bundled Fal model mappers.
// Generic queue connectors can use their own inputs and output settings.
pub(in crate::gateway_demo) fn validate_fal_asset_capability(offer: &Offer) -> anyhow::Result<()> {
    if offer.adapter != Adapter::ConnectorQueue || offer.provider.as_str() != "fal" {
        return Ok(());
    }
    use InputKind::{FirstFrame, LastFrame, Mask, SourceImage};
    let (operation, roles, fixed_dimensions): (_, &[InputKind], _) = match offer.upstream_model.as_deref() {
        Some("fal-ai/flux/dev") => (OperationKind::TextToImage, &[], None),
        Some("fal-ai/flux-general/image-to-image") => (OperationKind::ImageEdit, &[SourceImage], None),
        Some("fal-ai/flux-pro/v1/fill") => (
            OperationKind::ImageEdit, &[SourceImage, Mask], Some(Dimensions { width: 1024, height: 1024 }),
        ),
        Some("fal-ai/pixverse/v6/text-to-video") => (OperationKind::TextToVideo, &[], None),
        Some("fal-ai/pixverse/v6/image-to-video") => (OperationKind::ImageToVideo, &[FirstFrame], None),
        Some("fal-ai/pixverse/v6/transition") => (OperationKind::ImageToVideo, &[FirstFrame, LastFrame], None),
        _ => return Ok(()),
    };
    let capability = offer.capability(operation)
        .with_context(|| format!("offer {} must declare the operation supported by its Fal model", offer.id))?;
    ensure!(offer.capabilities.len() <= 1 && capability.inputs.len() == roles.len(),
        "offer {} declares input roles or operations unsupported by its Fal model", offer.id);
    for role in roles {
        ensure!(capability.inputs.get(role).is_some_and(|input| {
            input.min_count == 1 && input.max_count == 1
                && (24..=artifacts::MAX_BYTES as u32).contains(&input.max_bytes)
                && input.media_types.len() == 1 && input.media_types.contains(artifacts::PNG)
                && fixed_dimensions.is_none_or(|size| {
                    !input.dimensions.is_empty() && input.dimensions.iter().all(|&value| value == size)
                })
        }), "offer {} must declare one PNG within the Fal limits for {role:?}", offer.id);
    }
    let output = &capability.output;
    let supports_dimensions = match operation {
        OperationKind::TextToImage | OperationKind::ImageEdit =>
            fixed_dimensions.is_none_or(|size| output.dimensions.iter().all(|&value| value == size)),
        _ => output.dimensions.is_empty(),
    };
    let supports_styles = if operation == OperationKind::ImageToVideo {
        output.styles.iter().all(|style| {
            matches!(style.as_str(), "anime" | "3d_animation" | "clay" | "comic" | "cyberpunk")
        })
    } else {
        output.styles.is_empty()
    };
    ensure!(output.qualities.is_empty() && supports_dimensions && supports_styles,
        "offer {} declares output settings unsupported by its Fal model", offer.id);
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct Config {
    version: u8,
    bindings: Vec<ConfigBinding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigBinding {
    name: String,
    revision: String,
    origin: String,
    token_env: String,
    #[serde(default)]
    receipt_lookup: bool,
    #[serde(default)]
    completion_webhooks: bool,
    #[serde(default)]
    drain_only: bool,
    #[serde(default)]
    tenant_keys: bool,
    consumer_byok: Option<super::super::consumer_funding::Integration>,
    #[serde(default)]
    accepts_workflow_frames: bool,
    #[serde(default)]
    accepts_image_edits: bool,
    #[serde(default)]
    billing_evidence: billing::Capabilities,
}

#[derive(Default)]
pub(super) struct Connectors {
    bindings: BTreeMap<String, Connector>,
}

#[derive(Clone)]
pub(in crate::gateway_demo) struct Connector {
    pub digest: String,
    origin: Url,
    client: Client,
    authorization: header::HeaderValue,
    receipt_lookup: bool,
    completion_webhooks: bool,
    drain_only: bool,
    pub(super) tenant_keys: bool,
    pub(super) consumer_byok: Option<super::super::consumer_funding::Integration>,
    pub(super) accepts_workflow_frames: bool,
    pub(super) accepts_image_edits: bool,
    pub(in crate::gateway_demo) billing_evidence: billing::Capabilities,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::gateway_demo) enum MediaInput {
    Image {
        prompt: String,
        count: u16,
        aspect_ratio: String,
        #[serde(default, skip_serializing_if = "super::super::capabilities::OutputOptions::is_empty")]
        output: super::super::capabilities::OutputOptions,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assets: Vec<ConnectorAsset>,
    },
    ImageEdit {
        prompt: String,
        count: u16,
        aspect_ratio: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_image: Option<WorkflowFrame>,
        #[serde(default, skip_serializing_if = "super::super::capabilities::OutputOptions::is_empty")]
        output: super::super::capabilities::OutputOptions,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assets: Vec<ConnectorAsset>,
    },
    Video {
        prompt: String,
        duration_seconds: u16,
        aspect_ratio: String,
        resolution: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_frame: Option<WorkflowFrame>,
        #[serde(default, skip_serializing_if = "super::super::capabilities::OutputOptions::is_empty")]
        output: super::super::capabilities::OutputOptions,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assets: Vec<ConnectorAsset>,
    },
    Audio {
        prompt: String,
        duration_seconds: u16,
        format: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assets: Vec<ConnectorAsset>,
    },
    Mesh {
        prompt: String,
        format: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assets: Vec<ConnectorAsset>,
    },
    Inference {
        operation: super::super::plugin_inference::Payload,
    },
}

impl MediaInput {
    fn append_assets(&mut self, additional: Vec<ConnectorAsset>) -> bool {
        let assets = match self {
            Self::Image { assets, .. } | Self::ImageEdit { assets, .. } | Self::Video { assets, .. }
            | Self::Audio { assets, .. } | Self::Mesh { assets, .. } => assets,
            Self::Inference { .. } => return false,
        };
        assets.extend(additional);
        true
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct ConnectorAsset {
    kind: InputKind,
    media_type: String,
    data_base64: String,
}

impl ConnectorAsset {
    pub(in crate::gateway_demo) fn from_bytes(kind: InputKind, media_type: String, bytes: &[u8]) -> Self {
        Self { kind, media_type, data_base64: STANDARD.encode(bytes) }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct WorkflowFrame {
    pub media_type: String,
    pub data_base64: String,
}

impl WorkflowFrame {
    pub(in crate::gateway_demo) fn png(bytes: &[u8]) -> Self {
        Self { media_type: artifacts::PNG.into(), data_base64: STANDARD.encode(bytes) }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(in crate::gateway_demo) enum StoredInput {
    StagedFrame {
        frame_input: MediaInput,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        verified_inputs: Vec<InputMetadata>,
    },
    StagedAssets {
        operation_input: MediaInput,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        verified_inputs: Vec<InputMetadata>,
    },
    Inline(MediaInput),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway_demo) struct StagedAttachments {
    pub primary: Option<WorkflowFrame>,
    pub additional: Vec<ConnectorAsset>,
}

pub(in crate::gateway_demo) const STAGED_ATTACHMENTS_FIELD: &str = "operation-assets";

pub(super) fn verified_inputs(
    payloads: &Payloads,
    run: &ClaimedProviderRun,
) -> Option<Vec<InputMetadata>> {
    let bytes = payloads.open(&run.request_id, "input", &run.request_payload)?;
    if let Some(verified_inputs) = Payloads::staged_input_metadata(&bytes) {
        return Some(verified_inputs);
    }
    match serde_json::from_slice::<StoredInput>(&bytes).ok()? {
        StoredInput::StagedFrame { verified_inputs, .. }
        | StoredInput::StagedAssets { verified_inputs, .. } => Some(verified_inputs),
        StoredInput::Inline(_) => None,
    }
}

pub(super) async fn open_input(
    pool: &db::PgPool,
    payloads: &Payloads,
    run: &ClaimedProviderRun,
) -> sqlx::Result<Option<MediaInput>> {
    let id = run.request_id.as_str();
    let Some(input) = payloads.open_dispatch(pool, run, super::DispatchInputKind::ConnectorInference).await?
        .and_then(|bytes| serde_json::from_slice::<StoredInput>(&bytes).ok())
    else {
        return Ok(None);
    };
    let mut input = match input {
        StoredInput::Inline(input) => return Ok(Some(input)),
        StoredInput::StagedFrame { mut frame_input, .. } => {
            let (attachment, purpose) = match &mut frame_input {
                MediaInput::Video { first_frame, .. } => (first_frame, "workflow-frame"),
                MediaInput::ImageEdit { source_image, .. } => (source_image, "source-image"),
                _ => return Ok(None),
            };
            let bytes = workflow_frames::read_for_submit(
                pool, id, run.lease, workflow_frames::MAX_ATTACHMENT_BYTES,
            )
                .await?
                .and_then(|bytes| payloads.open(id, purpose, &bytes));
            let Some(png) = bytes else { return Ok(None) };
            *attachment = Some(WorkflowFrame::png(&png));
            return Ok(Some(frame_input));
        }
        StoredInput::StagedAssets { operation_input, .. } => operation_input,
    };
    let attachments = workflow_frames::read_for_submit(
        pool, id, run.lease, workflow_frames::MAX_ATTACHMENT_BYTES,
    )
        .await?
        .and_then(|bytes| payloads.open(id, STAGED_ATTACHMENTS_FIELD, &bytes))
        .and_then(|bytes| serde_json::from_slice::<StagedAttachments>(&bytes).ok());
    let Some(attachments) = attachments else { return Ok(None) };
    if let Some(primary) = attachments.primary {
        match &mut input {
            MediaInput::Video { first_frame, .. } => *first_frame = Some(primary),
            MediaInput::ImageEdit { source_image, .. } => *source_image = Some(primary),
            _ => return Ok(None),
        }
    }
    Ok(input.append_assets(attachments.additional).then_some(input))
}

#[derive(Serialize)]
struct Submit<'a> {
    version: u8,
    request_id: &'a str,
    model: &'a str,
    input: MediaInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    completion: Option<CompletionGrant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitReply {
    version: u8,
    request_id: String,
    outcome: SubmitState,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum SubmitState {
    Accepted { handle: String },
    Rejected,
    Unavailable { retry_after_ms: Option<u16> },
    Uncertain,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupReply {
    version: u8,
    request_id: String,
    handle: String,
    provider_request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PollReply {
    version: u8,
    handle: String,
    status: PollState,
    provider_charge: Option<serde_json::Value>,
    billing_evidence: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BillingReply {
    version: u8,
    handle: String,
    billing_evidence: serde_json::Value,
}

fn provider_charge(value: Option<serde_json::Value>) -> Option<ProviderCharge> {
    let charge: ProviderCharge = serde_json::from_value(value?).ok()?;
    let unit = charge.unit.as_bytes();
    let (whole, fraction) = charge.quantity.split_once('.').map_or((charge.quantity.as_str(), None),
        |(whole, fraction)| (whole, Some(fraction)));
    let valid = unit.len() <= 32 && unit.first().is_some_and(u8::is_ascii_lowercase)
        && unit.iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
        && (1..=15).contains(&whole.len()) && whole.bytes().all(|byte| byte.is_ascii_digit())
        && (whole.len() == 1 || !whole.starts_with('0'))
        && fraction.is_none_or(|digits| (1..=9).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()));
    valid.then_some(charge)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PollState {
    Queued,
    Running,
    Succeeded,
    Failed,
}

impl Connectors {
    pub(super) fn load(catalog: &Catalog) -> anyhow::Result<Self> {
        let offers = catalog
            .offers
            .iter()
            .filter(|offer| offer.adapter == Adapter::ConnectorQueue);
        let Some(path) = std::env::var_os(CONFIG) else {
            ensure!(
                offers.count() == 0,
                "set TOKENCRAFT_CONNECTORS for connector offers"
            );
            return Ok(Self::default());
        };
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .context("open connector configuration")?
            .take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_CONFIG_BYTES,
            "connector configuration exceeds 32 KiB"
        );
        let config: Config = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid connector configuration"))?;
        ensure!(
            config.version == VERSION && (1..=MAX_BINDINGS).contains(&config.bindings.len()),
            "connectors require version 1 and one to 64 bindings"
        );

        let mut bindings = BTreeMap::new();
        for binding in config.bindings {
            ensure!(
                !bindings.contains_key(&binding.name),
                "duplicate connector binding name"
            );
            let name = binding.name.clone();
            bindings.insert(name, binding.build()?);
        }
        let registry = Self { bindings };
        for offer in offers {
            let name = offer.local_binding.as_deref().context("connector offer requires a binding name")?;
            ensure!(
                registry.for_offer(name).is_some(),
                "offer {} requires active queue binding {name}", offer.id
            );
        }
        Ok(registry)
    }

    pub(super) fn for_offer(&self, name: &str) -> Option<&Connector> {
        self.bindings.get(name).filter(|entry| !entry.drain_only)
    }

    pub(super) fn is_loopback_binding(&self, name: &str) -> bool {
        self.for_offer(name).and_then(|connector| connector.origin.host_str())
            .and_then(|host| host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
            .is_some_and(|address| address.is_loopback())
    }

    pub(super) fn binding_names(&self) -> impl Iterator<Item = &str> {
        self.bindings.keys().map(String::as_str)
    }

    pub(super) fn name_by_digest(&self, digest: &str) -> Option<&str> {
        self.bindings.iter().find(|(_, connector)| connector.digest == digest)
            .map(|(name, _)| name.as_str())
    }

    pub(super) fn by_digest(&self, digest: &str) -> Option<&Connector> {
        self.bindings.values().find(|entry| entry.digest == digest)
    }

    pub(super) fn digests(&self) -> impl Iterator<Item = &str> {
        self.bindings.values().map(|entry| entry.digest.as_str())
    }

    pub(super) fn worker_destinations(&self) -> impl Iterator<Item = (&str, String)> {
        self.bindings.values().map(|entry| {
            (entry.digest.as_str(), entry.origin.origin().ascii_serialization())
        })
    }

    pub(super) fn recovery_digests(&self) -> impl Iterator<Item = &str> {
        self.bindings.values()
            .filter(|entry| entry.receipt_lookup)
            .map(|entry| entry.digest.as_str())
    }

    pub(super) fn active_digests(&self) -> impl Iterator<Item = &str> {
        self.bindings
            .values()
            .filter(|entry| !entry.drain_only)
            .map(|entry| entry.digest.as_str())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    pub(super) fn has_tenant_keys(&self) -> bool {
        self.bindings.values().any(|entry| entry.tenant_keys)
    }
}

impl ConfigBinding {
    fn build(self) -> anyhow::Result<Connector> {
        if let Some(byok) = &self.consumer_byok {
            byok.validate(self.tenant_keys)?;
        }
        let origin = Url::parse(&self.origin)
            .map_err(|_| anyhow::anyhow!("invalid connector origin"))?;
        ensure!(
            valid_identifier(&self.name)
                && valid_identifier(&self.revision)
                && valid_origin(&origin),
            "invalid connector name, revision, or origin"
        );
        validate_token_env(&self.token_env)?;
        let secret = std::env::var(&self.token_env)
            .map_err(|_| anyhow::anyhow!("set {} for queue binding {}", self.token_env, self.name))?;
        ensure!(
            (24..=128).contains(&secret.len()) && valid_handle(&secret)
                && (!self.tenant_keys || secret.len() >= 32),
            "invalid service token for queue binding {}", self.name
        );
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {secret}"))?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(4))
            .build()?;
        let completion = if self.completion_webhooks { "/completion-v1" } else { "" };
        let credential = if self.tenant_keys { "/tenant-keys-v1" } else { "" };
        let frame = if self.accepts_workflow_frames { "/workflow-frame-v1" } else { "" };
        let edit = if self.accepts_image_edits { "/image-edit-v1" } else { "" };
        ensure!(!self.tenant_keys || !self.billing_evidence.enabled(),
            "managed billing evidence requires a managed connector binding");
        let inline = if self.billing_evidence.inline { "/billing-inline-v1" } else { "" };
        let lookup = if self.billing_evidence.lookup { "/billing-lookup-v1" } else { "" };
        let digest = digest(format!(
            "connector_queue/{VERSION}/{}/{}/{}{completion}{credential}{frame}{edit}{inline}{lookup}",
            self.name, self.revision, origin
        ));
        Ok(Connector {
            digest,
            origin,
            client,
            authorization,
            receipt_lookup: self.receipt_lookup || self.completion_webhooks,
            completion_webhooks: self.completion_webhooks,
            drain_only: self.drain_only,
            tenant_keys: self.tenant_keys,
            consumer_byok: self.consumer_byok,
            accepts_workflow_frames: self.accepts_workflow_frames,
            accepts_image_edits: self.accepts_image_edits,
            billing_evidence: self.billing_evidence,
        })
    }
}

pub(in crate::gateway_demo) fn validate_token_env(name: &str) -> anyhow::Result<()> {
    ensure!(
        name.len() <= 96 && name.strip_prefix("TOKENCRAFT_CONNECTOR_TOKEN_").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte|
                byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        }),
        "use a TOKENCRAFT_CONNECTOR_TOKEN_ environment variable name"
    );
    Ok(())
}

pub(in crate::gateway_demo) fn valid_origin(origin: &Url) -> bool {
    let transport_allowed = match (origin.scheme(), origin.host()) {
        ("https", Some(_)) => true,
        ("http", Some(_)) => origin
            .host_str()
            .and_then(|host| {
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|ip| ip.is_loopback()),
        _ => false,
    };
    transport_allowed
        && origin.path() == "/"
        && origin.username().is_empty()
        && origin.password().is_none()
        && origin.query().is_none()
        && origin.fragment().is_none()
}

fn valid_handle(handle: &str) -> bool {
    (1..=128).contains(&handle.len())
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

impl Connector {
    fn authorize(&self, request: reqwest::RequestBuilder, key: Option<&header::HeaderValue>)
        -> reqwest::RequestBuilder
    {
        let request = request.header(header::AUTHORIZATION, self.authorization.clone());
        match key {
            Some(key) => request.header("x-tokencraft-upstream-key", key.clone()),
            None => request,
        }
    }

    fn endpoint(&self, segments: &[&str]) -> Url {
        let mut endpoint = self.origin.clone();
        endpoint
            .path_segments_mut()
            .expect("validated connector origin")
            .pop_if_empty()
            .extend(segments);
        endpoint
    }

    pub(super) async fn submit(
        &self, run: &ClaimedProviderRun, input: MediaInput, tokens: &CompletionTokens,
        key: Option<&header::HeaderValue>,
    ) -> Submission {
        let request_id = run.request_id.as_str();
        let request = attach_provider_trace(
            self.authorize(self.client.post(self.endpoint(&["v1", "jobs"])), key),
            run.trace_id.as_deref(),
        )
        .header("idempotency-key", request_id)
        .json(&Submit {
            version: VERSION,
            request_id,
            model: &run.upstream_model,
            input,
            completion: self.completion_webhooks.then(|| tokens.issue(
                request_id, run.fallback_requested.then_some(run.binding_digest.as_str()),
            )),
        });
        let unconfirmed = || Submission::Uncertain("connector_submission_unconfirmed");
        let Ok(response) = request.send().await else {
            return unconfirmed();
        };
        let header_delay = retry_after::delay_ms(response.headers(), SystemTime::now());
        let Some(reply) = decode_json::<SubmitReply>(response)
            .await
            .ok()
            .filter(|reply| reply.version == VERSION && reply.request_id == request_id)
        else {
            return unconfirmed();
        };
        match reply.outcome {
            SubmitState::Accepted { handle } if valid_handle(&handle) => {
                Submission::Accepted(handle)
            }
            SubmitState::Rejected => Submission::Rejected("connector_rejected"),
            SubmitState::Unavailable { retry_after_ms } => {
                let requested = retry_after_ms.map(i32::from);
                let default_delay = if header_delay > 0 { header_delay } else { 2_000 };
                let cooldown_ms = requested.unwrap_or(default_delay)
                    .max(header_delay).clamp(50, MAX_SUBMISSION_BACKOFF_MS);
                Submission::Unavailable(RateLimit {
                    retry_after_ms: requested.filter(|delay| *delay <= MAX_SUBMISSION_BACKOFF_MS)
                        .map(|_| cooldown_ms),
                    cooldown_ms,
                })
            }
            _ => unconfirmed(),
        }
    }

    pub(super) async fn lookup(&self, request_id: &str, trace_id: Option<&str>) -> Result<String, ReadError> {
        Ok(self.lookup_receipt(request_id, trace_id, false).await?.handle)
    }

    pub(in crate::gateway_demo) async fn billing_receipt(
        &self, request_id: &str, connector_handle: &str,
    ) -> Option<String> {
        let reply = self.lookup_receipt(request_id, None, true).await.ok()?;
        (reply.handle == connector_handle).then_some(reply.provider_request_id).flatten()
            .filter(|id| id != request_id && valid_handle(id))
    }

    async fn lookup_receipt(
        &self, request_id: &str, trace_id: Option<&str>, billing: bool,
    ) -> Result<LookupReply, ReadError> {
        let url = self.endpoint(&["v1", "jobs", "by-request", request_id]);
        let mut request = attach_provider_trace(self.authorize(self.client.get(url), None), trace_id);
        if billing {
            request = request.header("x-tokencraft-billing-receipt", "1");
        }
        let reply: LookupReply = json(request).await?;
        (reply.version == VERSION && reply.request_id == request_id && valid_handle(&reply.handle))
            .then_some(reply)
            .ok_or(ReadError::Unavailable)
    }

    pub(in crate::gateway_demo) async fn lookup_billing(
        &self, handle: &str, endpoint: &str,
    ) -> Result<Option<billing::Observation>, ()> {
        if !valid_handle(handle) || self.tenant_keys || !self.billing_evidence.lookup {
            return Err(());
        }
        let url = self.endpoint(&["v1", "jobs", handle, "billing"]);
        let response = self.authorize(self.client.get(url), None).send().await.map_err(|_| ())?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if response.status() != StatusCode::OK {
            return Err(());
        }
        let Ok(reply) = decode_json::<BillingReply>(response).await else {
            return Ok(Some(billing::Observation::Invalid));
        };
        if reply.version != VERSION || reply.handle != handle {
            return Ok(Some(billing::Observation::Invalid));
        }
        Ok(Some(billing::decode(reply.billing_evidence, endpoint)))
    }

    pub(super) async fn poll(
        &self, pool: &db::PgPool, task: &ClaimedQueuePoll, key: Option<&header::HeaderValue>,
    ) -> sqlx::Result<Observation<Option<ProviderCharge>>> {
        let handle = task.handle.as_str();
        if !valid_handle(handle) {
            return Ok(Observation::Retry);
        }
        let mut request = attach_provider_trace(
            self.authorize(self.client.get(self.endpoint(&["v1", "jobs", handle])), key),
            task.trace_id.as_deref(),
        )
        .header("x-tokencraft-provider-charge", "1");
        if self.billing_evidence.inline {
            request = request.header("x-tokencraft-billing-evidence", "1");
        }
        let reply = match json::<PollReply>(request).await {
            Ok(reply) if reply.version == VERSION && reply.handle == handle => reply,
            Err(ReadError::RetryAfter(delay)) => return Ok(Observation::RetryAfter(delay)),
            _ => return Ok(Observation::Retry),
        };
        if self.billing_evidence.inline {
            if let Some(raw) = reply.billing_evidence {
                billing::retain(pool, task, &billing::decode(raw, &task.upstream_model)).await?;
            }
        }
        Ok(match reply.status {
            PollState::Queued => Observation::StillRunning("in_queue"),
            PollState::Running => Observation::StillRunning("in_progress"),
            PollState::Succeeded => Observation::Ready(provider_charge(reply.provider_charge)),
            PollState::Failed => Observation::Rejected("connector_job_failed"),
        })
    }

    pub(super) async fn fetch<F>(
        &self,
        task: &ClaimedQueuePoll,
        fresh_key: &(impl Fn() -> F + Sync),
    ) -> Result<FetchedMedia, FetchError>
    where
        F: Future<Output = sqlx::Result<Option<header::HeaderValue>>> + Send,
    {
        tokio::time::timeout(Duration::from_secs(11), self.fetch_media(task, fresh_key))
            .await
            .unwrap_or(Err(FetchError::Unavailable))
    }

    async fn fetch_media<F>(
        &self,
        task: &ClaimedQueuePoll,
        fresh_key: &(impl Fn() -> F + Sync),
    ) -> Result<FetchedMedia, FetchError>
    where
        F: Future<Output = sqlx::Result<Option<header::HeaderValue>>> + Send,
    {
        use FetchError::{InvalidArtifact, Unavailable};
        let workload: Workload = serde_json::from_value(task.workload.clone().ok_or(Unavailable)?)
            .map_err(|_| Unavailable)?;
        let handle = &task.handle;
        if !valid_handle(handle) {
            return Err(Unavailable);
        }
        match workload {
            Workload::Image { count, .. } if (1..=8).contains(&count) => {
                let ratio = task
                    .applied_aspect_ratio
                    .as_deref()
                    .and_then(parse_ratio)
                    .ok_or(Unavailable)?;
                let mut images = Vec::with_capacity(usize::from(count));
                let expected = task.image_width.zip(task.image_height)
                    .and_then(|(width, height)| Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?)));
                for slot in 0..i16::try_from(count).map_err(|_| Unavailable)? {
                    let bytes = self.artifact(task, slot, ArtifactSpec::Png, fresh_key).await?;
                    let image = tokio::task::spawn_blocking(move || png(bytes, slot, ratio))
                        .await.map_err(|_| Unavailable)?.ok_or(InvalidArtifact)?;
                    if expected.is_some_and(|size| size != (image.width, image.height)) {
                        return Err(InvalidArtifact);
                    }
                    images.push(image);
                }
                Ok(FetchedMedia::Images(images))
            }
            Workload::Video {
                duration_seconds,
                resolution,
                ..
            } => {
                let expected_size = task
                    .applied_aspect_ratio
                    .as_deref()
                    .and_then(|ratio| video_dimensions(ratio, &resolution))
                    .ok_or(Unavailable)?;
                let bytes = self.artifact(task, 0, ArtifactSpec::Mp4, fresh_key).await?;
                video::parse(bytes, duration_seconds, expected_size)
                    .map(FetchedMedia::Video)
                    .ok_or(InvalidArtifact)
            }
            Workload::Audio {
                duration_seconds,
                format,
            } if format == "wav" => {
                let bytes = self.artifact(task, 0, ArtifactSpec::Wav, fresh_key).await?;
                audio_format::parse(bytes, duration_seconds)
                    .map(FetchedMedia::Audio)
                    .ok_or(InvalidArtifact)
            }
            Workload::Mesh { format } if format == "glb" => {
                let bytes = self.artifact(task, 0, ArtifactSpec::Glb, fresh_key).await?;
                mesh_format::parse(bytes)
                    .map(FetchedMedia::Mesh)
                    .ok_or(InvalidArtifact)
            }
            Workload::Inference { operation: super::super::capabilities::OperationKind::SpeechSynthesis, .. } => {
                let bytes = self.artifact(task, 0, ArtifactSpec::Wav, fresh_key).await?;
                audio_format::parse_speech(bytes).map(FetchedMedia::Audio).ok_or(InvalidArtifact)
            }
            Workload::Inference { .. } => {
                let bytes = self.artifact(task, 0, ArtifactSpec::Json, fresh_key).await?;
                let output = serde_json::from_slice::<super::super::plugin_inference::StructuredResult>(&bytes)
                    .map_err(|_| InvalidArtifact)?;
                output.validate(&workload).then_some(FetchedMedia::Structured(output)).ok_or(InvalidArtifact)
            }
            _ => Err(Unavailable),
        }
    }

    async fn artifact<F>(
        &self,
        task: &ClaimedQueuePoll,
        slot: i16,
        spec: ArtifactSpec,
        fresh_key: &(impl Fn() -> F + Sync),
    ) -> Result<Vec<u8>, FetchError>
    where
        F: Future<Output = sqlx::Result<Option<header::HeaderValue>>> + Send,
    {
        let key = fresh_key().await.map_err(FetchError::Database)?;
        if self.tenant_keys != key.is_some() {
            return Err(FetchError::CredentialUnavailable);
        }
        let url = self.endpoint(&["v1", "jobs", &task.handle, "artifacts", &slot.to_string()]);
        let response = attach_provider_trace(
            self.authorize(self.client.get(url), key.as_ref()),
            task.trace_id.as_deref(),
        )
        .send()
        .await
        .map_err(|_| FetchError::Unavailable)?;
        let (media_type, limit) = spec.contents();
        if response.status() == StatusCode::GONE && has_media_type(&response, "application/json") {
            let expired = read_body(response, 1024).await.ok()
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
                .is_some_and(|body| body["error"].as_str() == Some("provider_artifact_expired"));
            return Err(if expired { FetchError::Expired } else { FetchError::Unavailable });
        }
        if response.status() != StatusCode::OK {
            return Err(overload_delay(&response).map_or(FetchError::Unavailable, FetchError::RetryAfter));
        }
        if !has_media_type(&response, media_type) {
            return Err(FetchError::InvalidArtifact);
        }
        read_body(response, limit).await.map_err(|error| match error {
            ResponseError::Invalid => FetchError::InvalidArtifact,
            ResponseError::Transport => FetchError::Unavailable,
        })
    }
}

pub(super) enum FetchError {
    Unavailable,
    RetryAfter(i32),
    InvalidArtifact,
    Expired,
    CredentialUnavailable,
    Database(sqlx::Error),
}

enum ArtifactSpec {
    Png,
    Mp4,
    Wav,
    Glb,
    Json,
}

impl ArtifactSpec {
    fn contents(self) -> (&'static str, usize) {
        match self {
            Self::Png => (artifacts::PNG, artifacts::MAX_BYTES),
            Self::Mp4 => (artifacts::MP4, artifacts::MAX_VIDEO_BYTES),
            Self::Wav => (artifacts::WAV, artifacts::MAX_AUDIO_BYTES),
            Self::Glb => (artifacts::GLB, artifacts::MAX_MESH_BYTES),
            Self::Json => ("application/json", 4 * 1024 * 1024),
        }
    }
}

fn has_media_type(response: &reqwest::Response, expected: &str) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok()?.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case(expected))
}

pub(super) enum ReadError {
    Unavailable,
    RetryAfter(i32),
}

fn overload_delay(response: &reqwest::Response) -> Option<i32> {
    if !matches!(response.status(), StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE) {
        return None;
    }
    let delay = retry_after::delay_ms(response.headers(), SystemTime::now());
    (delay > 0).then_some(delay)
}

async fn json<T: serde::de::DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T, ReadError> {
    let response = request.send().await.map_err(|_| ReadError::Unavailable)?;
    decode_json(response).await
}

async fn decode_json<T: serde::de::DeserializeOwned>(response: reqwest::Response) -> Result<T, ReadError> {
    if response.status() != StatusCode::OK {
        return Err(overload_delay(&response).map_or(ReadError::Unavailable, ReadError::RetryAfter));
    }
    if !has_media_type(&response, "application/json") {
        return Err(ReadError::Unavailable);
    }
    let bytes = read_body(response, 16 * 1024).await.map_err(|_| ReadError::Unavailable)?;
    serde_json::from_slice(&bytes).map_err(|_| ReadError::Unavailable)
}

fn parse_ratio(ratio: &str) -> Option<(u32, u32)> {
    let (width, height) = ratio.split_once(':')?;
    let (width, height): (u32, u32) = (width.parse().ok()?, height.parse().ok()?);
    ((1..=100).contains(&width) && (1..=100).contains(&height)).then_some((width, height))
}

pub(in crate::gateway_demo) fn video_dimensions(ratio: &str, resolution: &str) -> Option<(u32, u32)> {
    video_size(parse_ratio(ratio)?, resolution)
}

fn video_size((width, height): (u32, u32), label: &str) -> Option<(u32, u32)> {
    let short: u32 = label.strip_suffix('p')?.parse().ok()?;
    if !(240..=2160).contains(&short) || width == 0 || height == 0 {
        return None;
    }
    let long = short * width.max(height) / width.min(height);
    let long = long - long % 2;
    if long > 4096 {
        return None;
    }
    Some(if width >= height {
        (long, short)
    } else {
        (short, long)
    })
}

fn png(bytes: Vec<u8>, slot: i16, (ratio_width, ratio_height): (u32, u32)) -> Option<FetchedImage> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    let decoder = PngDecoder::with_limits(Cursor::new(&bytes), limits).ok()?;
    let (width, height) = decoder.dimensions();
    if width.checked_mul(ratio_height)? != height.checked_mul(ratio_width)? {
        return None;
    }
    let mut pixels = vec![0; usize::try_from(decoder.total_bytes()).ok()?];
    decoder.read_image(&mut pixels).ok()?;
    Some(FetchedImage {
        slot,
        width,
        height,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_checks_asset_declarations_for_pinned_fal_models() {
        let mut file = serde_json::json!({
            "version": 1,
            "offers": [{
                "id": "fixture_fal_frame",
                "provider": "fal",
                "model": "fixture_video",
                "adapter": "connector_queue",
                "local_binding": "test_connector",
                "upstream_model": "fal-ai/pixverse/v6/image-to-video",
                "pricing": {
                    "kind": "video", "usd_nanos_per_second": 0,
                    "durations_seconds": [5], "aspect_ratios": ["16:9"], "resolution": "720p"
                },
                "capabilities": [{
                    "kind": "image_to_video",
                    "inputs": {
                        "first_frame": { "media_types": ["image/png"], "min_count": 1, "max_count": 1, "max_bytes": 2097152 }
                    },
                    "output": { "formats": ["mp4"] }
                }]
            }]
        });
        let parse = |file: &serde_json::Value| Catalog::parse(&serde_json::to_vec(file).unwrap());
        assert!(parse(&file).is_ok());

        let mut styled = file.clone();
        styled["offers"][0]["capabilities"][0]["output"]["styles"] = serde_json::json!(["anime"]);
        assert!(parse(&styled).is_ok());
        for (key, value) in [
            ("qualities", serde_json::json!(["high"])),
            ("dimensions", serde_json::json!([{"width": 1280, "height": 720}])),
            ("styles", serde_json::json!(["invented_style"])),
        ] {
            let mut invalid = styled.clone();
            invalid["offers"][0]["capabilities"][0]["output"][key] = value;
            let error = parse(&invalid).err().expect("Fal must reject unsupported output settings");
            assert!(error.to_string().contains("declares output settings unsupported"));
            invalid["offers"][0]["provider"] = serde_json::json!("generic_connector");
            assert!(parse(&invalid).is_ok());
        }

        let mut transition = file.clone();
        transition["offers"][0]["upstream_model"] = serde_json::json!("fal-ai/pixverse/v6/transition");
        assert!(parse(&transition).is_err());
        let inputs = &mut transition["offers"][0]["capabilities"][0]["inputs"];
        let first_frame = inputs["first_frame"].clone();
        inputs["last_frame"] = first_frame;
        assert!(parse(&transition).is_ok());

        let types = &mut file["offers"][0]["capabilities"][0]["inputs"]["first_frame"]["media_types"];
        *types = serde_json::json!(["image/png", "image/jpeg"]);
        let error = parse(&file).err().expect("Fal must reject unsupported JPEG declarations");
        assert!(error.to_string().contains("must declare one PNG"));
        file["offers"][0]["provider"] = serde_json::json!("generic_connector");
        assert!(parse(&file).is_ok());
    }

    #[test]
    fn endpoint_requires_https_or_literal_loopback_and_no_credentials() {
        for origin in [
            "https://connector.example/",
            "http://127.0.0.1:9999/",
            "http://[::1]:9999/",
        ] {
            assert!(valid_origin(&Url::parse(origin).unwrap()), "{origin}");
        }
        for origin in [
            "http://connector.example/",
            "http://localhost:9999/",
            "https://user@connector.example/",
            "https://connector.example/path",
            "https://connector.example/?port=1",
            "https://connector.example/#fragment",
        ] {
            assert!(!valid_origin(&Url::parse(origin).unwrap()), "{origin}");
        }
        for handle in ["../../jobs", "a%2Fb", "a/b", ""] {
            assert!(!valid_handle(handle));
        }
    }

    #[test]
    fn wire_requires_correlation_fields_and_known_status() {
        let reply: SubmitReply = serde_json::from_str(
            r#"{"version":1,"request_id":"req_example","outcome":{"status":"accepted","handle":"job_1"}}"#
        ).unwrap();
        assert!(matches!(reply.outcome, SubmitState::Accepted { handle } if handle == "job_1"));
        assert!(serde_json::from_str::<SubmitReply>(
            r#"{"version":1,"outcome":{"status":"accepted","handle":"job_1"}}"#
        )
        .is_err());
        assert!(serde_json::from_str::<PollReply>(
            r#"{"version":1,"handle":"job_1","status":"other"}"#
        )
        .is_err());
    }

    #[test]
    fn staged_frames_and_legacy_inline_frames_have_distinct_queue_payloads() {
        let legacy = r#"{"kind":"video","prompt":"clip","duration_seconds":5,"aspect_ratio":"4:3","resolution":"540p","first_frame":{"media_type":"image/png","data_base64":"AQID"}}"#;
        let input: StoredInput = serde_json::from_str(legacy).unwrap();
        assert!(matches!(input, StoredInput::Inline(MediaInput::Video {
            first_frame: Some(frame), ..
        }) if frame.data_base64 == "AQID"));

        let pending = StoredInput::StagedFrame { frame_input: MediaInput::Video {
            prompt: "clip".into(), duration_seconds: 5, aspect_ratio: "4:3".into(),
            resolution: "540p".into(), first_frame: None, output: Default::default(), assets: Vec::new(),
        }, verified_inputs: Vec::new() };
        let encoded = serde_json::to_vec(&pending).unwrap();
        assert!(serde_json::from_slice::<MediaInput>(&encoded).is_err());
        assert!(matches!(serde_json::from_slice::<StoredInput>(&encoded).unwrap(),
            StoredInput::StagedFrame { frame_input: MediaInput::Video { first_frame: None, .. }, verified_inputs }
                if verified_inputs.is_empty()
        ));
    }

    #[test]
    fn video_size_uses_short_edge_in_both_orientations() {
        assert_eq!(video_size((16, 9), "720p"), Some((1280, 720)));
        assert_eq!(video_size((9, 16), "720p"), Some((720, 1280)));
        assert_eq!(video_size((100, 1), "720p"), None);
    }
}
