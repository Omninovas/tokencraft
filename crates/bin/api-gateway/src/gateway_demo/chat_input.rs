use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use super::access::Access;
use super::capabilities::{AssetReference, Dimensions, Feature, InputKind, InputMetadata, OperationInput, OperationKind};
use super::operation_assets::WorkflowAsset;
use super::providers::ProviderRuntime;
use super::quote::{QuoteInput, Workload};
use crate::error::{ApiError, ApiResult};
use db_queries::gateway_requests::RequestScope;

#[derive(Clone, Copy, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
#[schema(as = ChatMessageRole)]
pub(super) enum Role {
    Developer,
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatMessage)]
pub struct Message {
    role: Role,
    content: Option<Content>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(untagged)]
#[schema(as = ChatMessageContent)]
enum Content {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = ChatContentPart)]
pub(super) enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
    InputAudio { input_audio: InputAudio },
    VideoUrl { video_url: VideoUrl },
    File { file: FileInput },
    Asset { asset: AssetReference },
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatImageUrl)]
pub(super) struct ImageUrl {
    pub(super) url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<ImageDetail>,
}

#[derive(Clone, Copy, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChatImageDetail)]
pub(super) enum ImageDetail {
    Auto,
    Low,
    High,
}

impl ImageUrl {
    fn input_bound(&self) -> Option<usize> {
        // Direct media URLs are never fetched by the gateway or forwarded as network locations.
        // Scoped reusable files enter through the asset contract.
        let (mime, length) = inline_media(&self.url, "image/", MAX_INLINE_INPUT)?;
        media_input_bound(InputKind::ReferenceImage, mime, length)
    }
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatAudioInput)]
pub(super) struct InputAudio {
    pub(super) data: String,
    pub(super) format: AudioFormat,
}

#[derive(Clone, Copy, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChatAudioFormat)]
pub(super) enum AudioFormat {
    Wav,
    Mp3,
    Ogg,
    Flac,
    Opus,
    Pcm16,
}

impl AudioFormat {
    fn mime(self) -> &'static str {
        match self {
            Self::Wav => "audio/wav",
            Self::Mp3 => "audio/mpeg",
            Self::Ogg | Self::Opus => "audio/ogg",
            Self::Flac => "audio/flac",
            Self::Pcm16 => "audio/pcm",
        }
    }

    fn from_mime(mime: &str) -> Option<Self> {
        Some(match mime {
            "audio/wav" => Self::Wav,
            "audio/mpeg" => Self::Mp3,
            "audio/ogg" => Self::Ogg,
            "audio/flac" => Self::Flac,
            "audio/pcm" => Self::Pcm16,
            _ => return None,
        })
    }
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatVideoUrl)]
pub(super) struct VideoUrl {
    pub(super) url: String,
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatFileInput)]
pub(super) struct FileInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) filename: Option<String>,
    pub(super) file_data: String,
}

const MAX_INLINE_INPUT: usize = 512 * 1024;
pub(super) const MAX_CHAT_ASSET_BYTES: usize = MAX_INLINE_INPUT / 4 * 3;
const MESSAGE_INPUT_OVERHEAD: usize = 8;
const MAX_TOOL_CALLS_PER_MESSAGE: usize = 16;
const MAX_MULTIMODAL_INPUT_BOUND: usize = 96_000;

fn media_input_bound(role: InputKind, mime: &str, byte_length: usize) -> Option<usize> {
    if !accepts_media_role(role, mime) {
        return None;
    }
    Some(match role {
        InputKind::ReferenceImage | InputKind::ReferenceAudio => byte_length.div_ceil(512).max(4096),
        InputKind::ReferenceVideo => byte_length.div_ceil(512).max(8192),
        InputKind::Document if mime == "application/pdf" => byte_length.div_ceil(16).max(8192),
        InputKind::Document => byte_length,
        _ => return None,
    })
}

fn inline_media<'a>(url: &'a str, prefix: &str, max_encoded: usize) -> Option<(&'a str, usize)> {
    let (mime, encoded) = url.strip_prefix("data:")?.split_once(";base64,")?;
    mime.starts_with(prefix).then_some((mime, encoded))
        .and_then(|(mime, data)| validated_base64(mime, data, max_encoded).map(|size| (mime, size)))
}

fn validated_base64(mime: &str, encoded: &str, max_encoded: usize) -> Option<usize> {
    if encoded.len() > max_encoded {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    let signature_matches = match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "audio/wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "audio/mpeg" => bytes.starts_with(b"ID3") || bytes.starts_with(b"\xff\xfb"),
        "audio/ogg" => bytes.starts_with(b"OggS"),
        "audio/flac" => bytes.starts_with(b"fLaC"),
        "audio/pcm" => !bytes.is_empty() && bytes.len() % 2 == 0,
        "video/mp4" => bytes.get(4..8) == Some(b"ftyp"),
        "video/webm" => bytes.starts_with(b"\x1a\x45\xdf\xa3"),
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        "text/plain" => !bytes.is_empty() && std::str::from_utf8(&bytes).is_ok(),
        _ => false,
    };
    signature_matches.then_some(bytes.len())
}

impl Message {
    pub(super) fn plain(role: Role, content: String) -> Self {
        Self {
            role,
            content: Some(Content::Text(content)),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub(super) fn parts(role: Role, parts: Vec<ContentPart>) -> Self {
        Self::with_calls(role, parts, Vec::new())
    }

    pub(super) fn with_calls(role: Role, parts: Vec<ContentPart>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role,
            content: (!parts.is_empty()).then_some(Content::Parts(parts)),
            tool_calls,
            tool_call_id: None,
        }
    }

    pub(super) fn called(tool_call: ToolCall) -> Self {
        Self {
            role: Role::Assistant,
            content: None,
            tool_calls: vec![tool_call],
            tool_call_id: None,
        }
    }

    pub(super) fn tool_result(id: String, text: String) -> Self {
        Self {
            role: Role::Tool,
            content: Some(Content::Text(text)),
            tool_calls: Vec::new(),
            tool_call_id: Some(id),
        }
    }

    pub(super) fn tool_result_parts(id: String, parts: Vec<ContentPart>) -> Self {
        if parts.is_empty() {
            return Self::tool_result(id, String::new());
        }
        let mut message = Self::parts(Role::Tool, parts);
        message.tool_call_id = Some(id);
        message
    }

    fn is_call_only(&self) -> bool {
        matches!(self.role, Role::Assistant) && self.content.is_none() && !self.tool_calls.is_empty()
    }

    fn input_bound(&self) -> Option<(usize, bool)> {
        let tool_result = matches!(self.role, Role::Tool);
        if self.tool_call_id.is_some() != tool_result
            || self.tool_call_id.as_deref().is_some_and(|id| !valid_tool_label(id))
            || (!self.tool_calls.is_empty() && !matches!(self.role, Role::Assistant))
            || self.tool_calls.len() > MAX_TOOL_CALLS_PER_MESSAGE
            || self.tool_calls.iter().any(|call| !call.valid())
        {
            return None;
        }
        let mut has_media = false;
        let content = match &self.content {
            Some(Content::Text(text)) if tool_result || !text.trim().is_empty() => text.len(),
            Some(Content::Parts(parts)) if (1..=16).contains(&parts.len()) => {
                parts.iter().try_fold(0usize, |total, part| {
                    Some(total + match part {
                        ContentPart::Text { text } if tool_result || !text.trim().is_empty() => text.len(),
                        ContentPart::ImageUrl { image_url } if matches!(self.role, Role::User) => {
                            has_media = true;
                            image_url.input_bound()?
                        }
                        ContentPart::InputAudio { input_audio } if matches!(self.role, Role::User) => {
                            has_media = true;
                            let mime = input_audio.format.mime();
                            let length = validated_base64(mime, &input_audio.data, MAX_INLINE_INPUT)?;
                            media_input_bound(InputKind::ReferenceAudio, mime, length)?
                        }
                        ContentPart::VideoUrl { video_url } if matches!(self.role, Role::User) => {
                            has_media = true;
                            let (mime, length) = inline_media(&video_url.url, "video/", MAX_INLINE_INPUT)?;
                            media_input_bound(InputKind::ReferenceVideo, mime, length)?
                        }
                        ContentPart::File { file } if matches!(self.role, Role::User)
                            && file.filename.as_ref().is_none_or(|name| {
                                name.len() <= 255 && !name.chars().any(char::is_control)
                            }) =>
                        {
                            has_media = true;
                            let (mime, length) = inline_media(&file.file_data, "", MAX_INLINE_INPUT)?;
                            media_input_bound(InputKind::Document, mime, length)?
                        }
                        ContentPart::Asset { asset } if matches!(self.role, Role::User) => {
                            has_media = true;
                            match asset.kind {
                                InputKind::ReferenceImage | InputKind::ReferenceAudio => 4096,
                                InputKind::ReferenceVideo | InputKind::Document => 8192,
                                _ => return None,
                            }
                        }
                        _ => return None,
                    })
                })?
            }
            None | Some(Content::Text(_)) if !self.tool_calls.is_empty() => 0,
            _ => return None,
        };
        Some((content + self.tool_call_id.as_ref().map_or(0, String::len)
            + self.tool_calls.iter().map(ToolCall::input_bound).sum::<usize>(), has_media))
    }
}

pub fn validate_messages(messages: &[Message], input_budget: u32) -> bool {
    message_input_bound(messages).is_some_and(|bound| bound <= input_budget)
}

pub fn message_input_bound(messages: &[Message]) -> Option<u32> {
    if !(1..=16).contains(&messages.len())
        || !messages
            .iter()
            .any(|message| matches!(message.role, Role::User))
    {
        return None;
    }
    let mut media = false;
    let bound = messages.iter().try_fold(0usize, |total, message| {
        let (length, message_has_media) = message.input_bound()?;
        media |= message_has_media;
        Some(total + length + MESSAGE_INPUT_OVERHEAD)
    })?;
    (bound <= if media { MAX_MULTIMODAL_INPUT_BOUND } else { 6000 }).then_some(bound as u32)
}

pub(super) fn input_bound_from_message_lengths(lengths: impl IntoIterator<Item = usize>) -> Option<u32> {
    let bound = lengths.into_iter().map(|length| length + MESSAGE_INPUT_OVERHEAD).sum::<usize>();
    (bound <= 6000).then_some(bound as u32)
}

pub(super) fn bind_operation(
    operation: &mut Option<OperationInput>,
    messages: &[Message],
    parameters: &ChatParameters,
) -> ApiResult<()> {
    let mut required = OperationInput::new(OperationKind::Chat);
    for message in messages {
        if matches!(message.role, Role::Tool) || !message.tool_calls.is_empty() {
            required.features.insert(Feature::ToolCalls);
        }
        if let Some(Content::Parts(parts)) = &message.content {
            for part in parts {
                if let ContentPart::Asset { asset } = part {
                    required.assets.push(asset.clone());
                    continue;
                }
                if let Some(input) = part.inline_metadata() {
                    required.verified_inputs.push(input);
                }
            }
        }
    }
    if !parameters.tools.is_empty() {
        required.features.insert(Feature::ToolCalls);
    }
    if matches!(parameters.response_format, Some(ResponseFormat::JsonObject | ResponseFormat::JsonSchema { .. })) {
        required.features.insert(Feature::StructuredOutput);
    }
    for modality in &parameters.modalities {
        required.features.insert(match modality {
            OutputModality::Text => Feature::TextOutput,
            OutputModality::Image => Feature::ImageOutput,
            OutputModality::Audio => Feature::AudioOutput,
        });
    }
    if required.features.is_empty() && required.assets.is_empty() && required.verified_inputs.is_empty()
        && operation.is_none()
    {
        return Ok(());
    }
    if parameters.modalities.is_empty() {
        required.features.insert(Feature::TextOutput);
    }
    if let Some(provided) = operation {
        if provided.kind != OperationKind::Chat || provided.assets != required.assets
            || !provided.features.is_superset(&required.features)
        {
            return Err(ApiError::BadRequest("chat content does not match the quoted operation".into()));
        }
        provided.verified_inputs = required.verified_inputs;
    } else {
        *operation = Some(required);
    }
    Ok(())
}

impl ContentPart {
    fn inline_metadata(&self) -> Option<InputMetadata> {
        let (kind, mime, length) = match self {
            Self::ImageUrl { image_url } => {
                let (mime, length) = inline_media(&image_url.url, "image/", MAX_INLINE_INPUT)?;
                (InputKind::ReferenceImage, mime, length)
            }
            Self::InputAudio { input_audio } => {
                let mime = input_audio.format.mime();
                let length = validated_base64(mime, &input_audio.data, MAX_INLINE_INPUT)?;
                (InputKind::ReferenceAudio, mime, length)
            }
            Self::VideoUrl { video_url } => {
                let (mime, length) = inline_media(&video_url.url, "video/", MAX_INLINE_INPUT)?;
                (InputKind::ReferenceVideo, mime, length)
            }
            Self::File { file } => {
                let (mime, length) = inline_media(&file.file_data, "", MAX_INLINE_INPUT)?;
                (InputKind::Document, mime, length)
            }
            Self::Text { .. } | Self::Asset { .. } => return None,
        };
        Some(InputMetadata {
            kind,
            media_type: mime.into(),
            byte_length: u32::try_from(length).ok()?,
            dimensions: None,
        })
    }
}

/// Check the minimum input budget of a native scoped quote after resolving its asset metadata.
pub(super) fn validate_scoped_asset_quote(input: &QuoteInput) -> ApiResult<()> {
    let Some(operation) = input.operation.as_ref().filter(|operation| {
        operation.kind == OperationKind::Chat && !operation.assets.is_empty()
    }) else {
        return Ok(());
    };
    let Workload::Text { max_input_tokens, .. } = &input.workload else {
        return Err(ApiError::BadRequest("chat assets require a text workload".into()));
    };
    validate_asset_sizes(&operation.verified_inputs)?;
    let minimum = operation.verified_inputs.iter().try_fold(MESSAGE_INPUT_OVERHEAD, |bound, asset| {
        media_input_bound(asset.kind, &asset.media_type, asset.byte_length as usize)
            .map(|cost| bound + cost)
    }).ok_or_else(|| ApiError::BadRequest("unsupported chat asset role or media type".into()))?;
    if minimum > MAX_MULTIMODAL_INPUT_BOUND {
        return Err(ApiError::BadRequest("scoped chat assets exceed the total input budget".into()));
    }
    if minimum > *max_input_tokens as usize {
        return Err(ApiError::BadRequest(
            format!("chat inputs require an input budget of at least {minimum} for the scoped assets"),
        ));
    }
    Ok(())
}

fn validate_asset_sizes(inputs: &[InputMetadata]) -> ApiResult<()> {
    if inputs.iter().any(|input| input.byte_length as usize > MAX_CHAT_ASSET_BYTES)
        || inputs.iter().map(|input| input.byte_length as usize).sum::<usize>() > 2 * MAX_CHAT_ASSET_BYTES
    {
        return Err(ApiError::BadRequest("chat assets exceed size limits".into()));
    }
    Ok(())
}

pub(super) async fn materialize_assets(
    pool: &db::PgPool,
    scope: RequestScope<'_>,
    access: &Access,
    providers: Option<&ProviderRuntime>,
    operation: Option<&OperationInput>,
    messages: &mut [Message],
) -> ApiResult<()> {
    if let Some(operation) = operation {
        validate_asset_sizes(&operation.verified_inputs)?;
    }
    let mut total = 0usize;
    for message in messages {
        let Some(Content::Parts(parts)) = &mut message.content else { continue };
        for part in parts {
            let ContentPart::Asset { asset } = part else { continue };
            let (bytes, mime, _) = super::operation_assets::read_asset(pool, scope, access, providers, asset).await?;
            total += bytes.len();
            if bytes.len() > MAX_CHAT_ASSET_BYTES || total > 2 * MAX_CHAT_ASSET_BYTES
                || !asset.kind.accepts(&mime)
            {
                return Err(ApiError::BadRequest("chat asset exceeds size or media type limits".into()));
            }
            *part = media_part(asset.kind, &mime, bytes)?;
        }
    }
    Ok(())
}

pub(super) fn accepts_media_role(role: InputKind, media_type: &str) -> bool {
    matches!(role, InputKind::ReferenceImage | InputKind::ReferenceAudio | InputKind::ReferenceVideo | InputKind::Document)
        && role.accepts(media_type)
}

fn media_part(role: InputKind, mime: &str, bytes: Vec<u8>) -> ApiResult<ContentPart> {
    if !accepts_media_role(role, mime) {
        return Err(ApiError::BadRequest("unsupported chat asset role or media type".into()));
    }
    let data = STANDARD.encode(bytes);
    let url = || format!("data:{mime};base64,{data}");
    Ok(match role {
        InputKind::ReferenceImage =>
            ContentPart::ImageUrl { image_url: ImageUrl { url: url(), detail: None } },
        InputKind::ReferenceAudio =>
            ContentPart::InputAudio { input_audio: InputAudio {
                data: data.clone(), format: AudioFormat::from_mime(mime).ok_or_else(|| {
                    ApiError::BadRequest("unsupported chat audio asset format".into())
                })?,
            } },
        InputKind::ReferenceVideo => ContentPart::VideoUrl { video_url: VideoUrl { url: url() } },
        InputKind::Document => ContentPart::File { file: FileInput { file_data: url(), filename: None } },
        _ => return Err(ApiError::BadRequest("unsupported chat asset role".into())),
    })
}

pub(super) async fn attach_workflow_assets(
    messages: &mut [Message],
    assets: Vec<WorkflowAsset>,
) -> ApiResult<OperationInput> {
    if assets.iter().any(|asset| asset.bytes.len() > MAX_CHAT_ASSET_BYTES)
        || assets.iter().map(|asset| asset.bytes.len()).sum::<usize>() > 2 * MAX_CHAT_ASSET_BYTES
    {
        return Err(ApiError::BadRequest("chat assets exceed size limits".into()));
    }
    let Some(message) = messages.last_mut().filter(|message| matches!(message.role, Role::User)) else {
        return Err(ApiError::Internal("missing workflow user message".into()));
    };
    let Some(Content::Text(text)) = message.content.take() else {
        return Err(ApiError::Internal("missing workflow prompt".into()));
    };
    let mut parts = vec![ContentPart::Text { text }];
    let mut operation = OperationInput::new(OperationKind::Chat);
    operation.features.insert(Feature::TextOutput);
    for asset in assets {
        let dimensions = if asset.role == InputKind::ReferenceImage {
            let image = axum::body::Bytes::from(asset.bytes.clone());
            Some(crate::image_input::process(image, Some(asset.media_type.clone()), |_, image| {
                Ok(Dimensions { width: image.width(), height: image.height() })
            }).await?)
        } else {
            None
        };
        let byte_length = asset.bytes.len() as u32;
        parts.push(media_part(asset.role, &asset.media_type, asset.bytes)?);
        operation.verified_inputs.push(InputMetadata {
            kind: asset.role, media_type: asset.media_type, byte_length, dimensions,
        });
    }
    message.content = Some(Content::Parts(parts));
    Ok(operation)
}

#[derive(Clone, Copy, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChatToolType)]
pub(super) enum ToolType {
    Function,
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatToolCall)]
pub struct ToolCall {
    pub(super) id: String,
    #[serde(rename = "type")]
    pub(super) kind: ToolType,
    pub(super) function: FunctionCall,
}

impl ToolCall {
    pub(super) fn valid(&self) -> bool {
        valid_tool_label(&self.id) && valid_tool_label(&self.function.name)
            && self.function.arguments.len() <= 16 * 1024
    }

    fn input_bound(&self) -> usize {
        self.id.len() + self.function.name.len() + self.function.arguments.len()
    }
}

pub(super) fn valid_tool_label(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatFunctionCall)]
pub(super) struct FunctionCall {
    pub(super) name: String,
    pub(super) arguments: String,
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatTool)]
pub(super) struct Tool {
    #[serde(rename = "type")]
    pub(super) kind: ToolType,
    pub(super) function: FunctionDefinition,
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatFunctionDefinition)]
pub(super) struct FunctionDefinition {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub(super) parameters: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) strict: Option<bool>,
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(untagged)]
#[schema(as = ChatToolChoice)]
pub(super) enum ToolChoice {
    Mode(ToolMode),
    Function {
        #[serde(rename = "type")]
        kind: ToolType,
        function: FunctionName,
    },
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChatToolChoiceMode)]
pub(super) enum ToolMode {
    Auto,
    None,
    Required,
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatFunctionName)]
pub(super) struct FunctionName {
    pub(super) name: String,
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = ChatResponseFormat)]
pub(super) enum ResponseFormat {
    Text,
    JsonObject,
    JsonSchema { json_schema: OutputSchema },
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatOutputSchema)]
pub(super) struct OutputSchema {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    #[schema(value_type = Object)]
    pub(super) schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) strict: Option<bool>,
}

#[derive(Clone, Default, Deserialize, Serialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
#[schema(as = ChatParameters)]
pub struct ChatParameters {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) modalities: Vec<OutputModality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) audio: Option<AudioOptions>,
}

impl ChatParameters {
    pub(super) fn is_empty(&self) -> bool {
        self.tools.is_empty() && self.tool_choice.is_none()
            && self.parallel_tool_calls.is_none() && self.response_format.is_none()
            && self.modalities.is_empty() && self.audio.is_none()
    }

    pub(super) fn invalid_parameter(&self) -> Option<&'static str> {
        let mut names = std::collections::BTreeSet::new();
        if self.tools.len() > 32 || self.tools.iter().any(|tool| {
            let function = &tool.function;
            !valid_tool_label(&function.name)
                || !names.insert(function.name.as_str())
                || function.parameters.as_ref().is_some_and(|schema| !schema.is_object())
        }) {
            return Some("tools");
        }
        if match &self.tool_choice {
            Some(ToolChoice::Function { function, .. }) => !names.contains(function.name.as_str()),
            Some(ToolChoice::Mode(ToolMode::Required)) => names.is_empty(),
            _ => false,
        } {
            return Some("tool_choice");
        }
        if matches!(&self.response_format, Some(ResponseFormat::JsonSchema { json_schema })
            if !valid_tool_label(&json_schema.name) || !json_schema.schema.is_object())
        {
            return Some("response_format");
        }
        if self.input_bound().is_none() {
            return Some("tools");
        }
        let unique = self.modalities.iter().collect::<std::collections::BTreeSet<_>>();
        if unique.len() != self.modalities.len() || self.modalities.len() > 3 {
            return Some("modalities");
        }
        if let Some(audio) = &self.audio {
            if !self.modalities.contains(&OutputModality::Audio) || !valid_tool_label(&audio.voice) {
                return Some("audio");
            }
        }
        None
    }

    pub(super) fn input_bound(&self) -> Option<u32> {
        if self.is_empty() {
            return Some(0);
        }
        let size = serde_json::to_vec(self).ok()?.len();
        (size <= 16 * 1024).then_some(size as u32)
    }

    pub(super) fn allows_tool(&self, name: &str) -> bool {
        if let Some(ToolChoice::Function { function, .. }) = &self.tool_choice {
            return name == function.name;
        }
        !matches!(self.tool_choice, Some(ToolChoice::Mode(ToolMode::None)))
            && self.tools.iter().any(|tool| tool.function.name == name)
    }

    pub(super) fn requires_tool(&self) -> bool {
        matches!(self.tool_choice, Some(ToolChoice::Mode(ToolMode::Required) | ToolChoice::Function { .. }))
    }

    pub(super) fn valid_completion(&self, text: &str, tools: &[ToolCall], reason: Option<&str>) -> bool {
        if tools.len() > 1 && self.parallel_tool_calls == Some(false) {
            return false;
        }
        if tools.iter().any(|tool| !self.allows_tool(&tool.function.name)) {
            return false;
        }
        if reason != Some("stop") {
            return true;
        }
        match self.response_format {
            Some(ResponseFormat::JsonObject) =>
                serde_json::from_str::<Value>(text).is_ok_and(|json| json.is_object()),
            Some(ResponseFormat::JsonSchema { .. }) =>
                serde_json::from_str::<Value>(text).is_ok(),
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, ToSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChatOutputModality)]
pub(super) enum OutputModality {
    Text,
    Image,
    Audio,
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = ChatAudioOptions)]
pub(super) struct AudioOptions {
    pub(super) voice: String,
    pub(super) format: AudioFormat,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
}

impl ChatOptions {
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none() && self.top_p.is_none()
    }

    pub fn invalid_parameter(self) -> Option<&'static str> {
        if self
            .temperature
            .is_some_and(|value| !(0.0..=2.0).contains(&value))
        {
            Some("temperature")
        } else if self
            .top_p
            .is_some_and(|value| !(0.0..=1.0).contains(&value))
        {
            Some("top_p")
        } else {
            None
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct ChatInput {
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    #[serde(default, skip_serializing_if = "ChatOptions::is_empty")]
    pub options: ChatOptions,
    #[serde(default, skip_serializing_if = "ChatParameters::is_empty")]
    pub parameters: ChatParameters,
    #[serde(default)]
    pub stream: bool,
}

impl ChatInput {
    pub(super) fn group_tool_calls_for_dispatch(&mut self) {
        // Responses stores each function call as an item. An OpenAI-compatible
        // provider expects adjacent calls in the same assistant message.
        self.messages.dedup_by(|next, previous| {
            if previous.is_call_only()
                && next.is_call_only()
                && previous.tool_calls.len() + next.tool_calls.len() <= MAX_TOOL_CALLS_PER_MESSAGE
            {
                previous.tool_calls.append(&mut next.tool_calls);
                true
            } else {
                false
            }
        });
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ChatResult {
    pub text: String,
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) images: Vec<ImageOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) audio: Option<AudioOutput>,
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct ChatDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) tool_calls: Vec<ToolCallDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) images: Vec<ImageOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) audio: Option<AudioOutput>,
}

// Existing encrypted chunks contain raw UTF-8 text. The non-UTF-8 marker keeps
// legacy text that happens to contain serialized JSON unambiguous on replay.
const TYPED_DELTA: &[u8] = b"\xfftokencraft-chat-delta-v1\0";

impl ChatDelta {
    pub(super) fn encode(&self) -> Option<Vec<u8>> {
        if self.tool_calls.is_empty() && self.images.is_empty() && self.audio.is_none() {
            return self.content.as_ref().map(|text| text.as_bytes().to_vec());
        }
        let data = serde_json::to_vec(self).ok()?;
        let mut encoded = Vec::with_capacity(TYPED_DELTA.len() + data.len());
        encoded.extend_from_slice(TYPED_DELTA);
        encoded.extend_from_slice(&data);
        Some(encoded)
    }

    pub(super) fn decode(bytes: Vec<u8>) -> Option<Self> {
        if let Some(rest) = bytes.strip_prefix(TYPED_DELTA) {
            return serde_json::from_slice(rest).ok();
        }
        Some(Self {
            content: Some(String::from_utf8(bytes).ok()?),
            ..Default::default()
        })
    }
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schema(as = ChatImageOutput)]
pub(super) enum ImageOutput {
    ImageUrl {
        image_url: ImageOutputUrl,
        #[serde(skip_serializing_if = "Option::is_none")]
        index: Option<u8>,
    },
}

impl ImageOutput {
    pub(super) fn valid(&self, max: usize) -> bool {
        let Self::ImageUrl { image_url, .. } = self;
        inline_media(&image_url.url, "image/", max).is_some()
    }
}

#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[schema(as = ChatImageOutputUrl)]
pub(super) struct ImageOutputUrl {
    url: String,
}

#[derive(Clone, Default, Deserialize, Serialize, ToSchema)]
#[schema(as = ChatAudioOutput)]
pub(super) struct AudioOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) transcript: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expires_at: Option<u64>,
}

impl AudioOutput {
    pub(super) fn append_metadata(&mut self, delta: &Self) -> bool {
        if let Some(id) = &delta.id {
            if !valid_tool_label(id) || self.id.as_ref().is_some_and(|prior| prior != id) {
                return false;
            }
            self.id.get_or_insert_with(|| id.clone());
        }
        if let Some(expires_at) = delta.expires_at {
            self.expires_at = Some(expires_at);
        }
        append_optional(&mut self.transcript, delta.transcript.as_deref(), 32 * 1024)
    }

    pub(super) fn valid(&self, format: Option<AudioFormat>, max: usize) -> bool {
        self.id.as_deref().is_none_or(valid_tool_label)
            && self.transcript.as_ref().is_none_or(|text| text.len() <= 32 * 1024)
            && self.data.as_deref().is_some_and(|data| match format {
                Some(format) => validated_base64(format.mime(), data, max).is_some(),
                None => !data.is_empty() && data.len() <= max && STANDARD.decode(data).is_ok(),
            })
    }
}

fn append_optional(target: &mut Option<String>, fragment: Option<&str>, max: usize) -> bool {
    if let Some(fragment) = fragment {
        let content = target.get_or_insert_with(String::new);
        if content.len() + fragment.len() > max {
            return false;
        }
        content.push_str(fragment);
    }
    true
}

#[derive(Deserialize, Serialize)]
pub(super) struct ToolCallDelta {
    pub(super) index: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub(super) kind: Option<ToolType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) function: Option<FunctionDelta>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct FunctionDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) arguments: Option<String>,
}
