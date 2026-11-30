use std::collections::BTreeMap;

use axum::extract::{rejection::JsonRejection, FromRequestParts, State};
use axum::http::{header::AUTHORIZATION, request::Parts, HeaderMap, HeaderValue, StatusCode};
use axum::response::{sse::Event, Response};
use axum::{Extension, Json};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use serde_json::{json, Value};
use utoipa::ToSchema;

use super::super::capabilities::{AssetReference, AssetSource, InputKind};
use super::super::chat_input::{
    ChatDelta, ChatResult, ContentPart, FileInput, FunctionCall, FunctionDefinition, FunctionName, ImageUrl,
    Message, OutputSchema, ResponseFormat, Role, Tool, ToolCall, ToolChoice, ToolMode, ToolType,
};
use super::{ChatError, ChatRequest, Wire, WireRequest};

#[derive(Deserialize, ToSchema)]
pub(in crate::gateway_demo) struct CreateMessage {
    model: String,
    max_tokens: u32,
    messages: Vec<InputMessage>,
    system: Option<System>,
    stream: Option<bool>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    #[serde(default)]
    tools: Vec<ClientTool>,
    tool_choice: Option<ClientToolChoice>,
    output_config: Option<OutputConfig>,
    metadata: Option<ClientMetadata>,
    #[serde(flatten)]
    #[schema(ignore)]
    unsupported: BTreeMap<String, IgnoredAny>,
}

/// Client attribution accepted at the wire boundary and omitted from routed inference.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = AnthropicClientMetadata)]
struct ClientMetadata {
    #[schema(max_length = 512)]
    user_id: Option<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(untagged)]
#[schema(as = AnthropicSystem)]
enum System {
    Text(String),
    Parts(Vec<SystemText>),
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = AnthropicSystemText)]
enum SystemText {
    Text { text: String },
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = AnthropicInputMessage)]
struct InputMessage {
    role: InputRole,
    content: InputContent,
}

#[derive(Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = AnthropicInputRole)]
enum InputRole {
    User,
    Assistant,
}

#[derive(Deserialize, ToSchema)]
#[serde(untagged)]
#[schema(as = AnthropicInputContent)]
enum InputContent {
    Text(String),
    Parts(Vec<InputPart>),
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = AnthropicInputPart)]
enum InputPart {
    Text { text: String },
    Image { source: ImageSource },
    Document { source: DocumentSource, title: Option<String> },
    Asset { asset: AssetReference },
    ToolUse { id: String, name: String, #[schema(value_type = Object)] input: Value },
    ToolResult { tool_use_id: String, content: Option<System>, is_error: Option<bool> },
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = AnthropicImageSource)]
enum ImageSource {
    Base64 { media_type: String, data: String },
    Url { url: String },
    File { file_id: String },
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = AnthropicDocumentSource)]
enum DocumentSource {
    Base64 { media_type: String, data: String },
    File { file_id: String },
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = AnthropicClientTool)]
struct ClientTool {
    name: String,
    description: Option<String>,
    #[schema(value_type = Object)]
    input_schema: Value,
    strict: Option<bool>,
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = AnthropicClientToolChoice)]
enum ClientToolChoice {
    Auto { disable_parallel_tool_use: Option<bool> },
    Any { disable_parallel_tool_use: Option<bool> },
    Tool { name: String, disable_parallel_tool_use: Option<bool> },
    None,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = AnthropicOutputConfig)]
struct OutputConfig {
    format: Option<OutputFormat>,
    #[schema(ignore)]
    effort: Option<IgnoredAny>,
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = AnthropicOutputFormat)]
enum OutputFormat {
    JsonSchema { #[schema(value_type = Object)] schema: Value },
}

impl System {
    fn text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Parts(parts) => parts.into_iter().map(|SystemText::Text { text }| text)
                .collect::<Vec<_>>().join("\n"),
        }
    }
}

impl InputMessage {
    fn append(self, messages: &mut Vec<Message>) -> Result<(), ChatError> {
        let role = match self.role {
            InputRole::User => Role::User,
            InputRole::Assistant => Role::Assistant,
        };
        let InputContent::Parts(parts) = self.content else {
            let InputContent::Text(text) = self.content else { unreachable!() };
            messages.push(Message::plain(role, text));
            return Ok(());
        };
        let mut content = Vec::new();
        let mut calls = Vec::new();
        for part in parts {
            match part {
                InputPart::Text { text } => content.push(ContentPart::Text { text }),
                InputPart::Asset { asset } if matches!(role, Role::User) => {
                    content.push(ContentPart::Asset { asset });
                }
                InputPart::Image { source } if matches!(role, Role::User) => {
                    content.push(match source {
                        ImageSource::Base64 { media_type, data } => ContentPart::ImageUrl {
                            image_url: ImageUrl { url: format!("data:{media_type};base64,{data}"), detail: None },
                        },
                        ImageSource::Url { url } => ContentPart::ImageUrl { image_url: ImageUrl { url, detail: None } },
                        ImageSource::File { file_id } => ContentPart::Asset {
                            asset: AssetReference { kind: InputKind::ReferenceImage, source: AssetSource::Upload { id: file_id } },
                        },
                    });
                }
                InputPart::Document { source, title } if matches!(role, Role::User) => {
                    content.push(match source {
                        DocumentSource::Base64 { media_type, data } => ContentPart::File { file: FileInput {
                            filename: title, file_data: format!("data:{media_type};base64,{data}"),
                        }},
                        DocumentSource::File { file_id } => ContentPart::Asset {
                            asset: AssetReference { kind: InputKind::Document, source: AssetSource::Upload { id: file_id } },
                        },
                    });
                }
                InputPart::ToolUse { id, name, input }
                    if matches!(role, Role::Assistant) && input.is_object() =>
                {
                    calls.push(ToolCall {
                        id, kind: ToolType::Function,
                        function: FunctionCall { name, arguments: input.to_string() },
                    });
                }
                InputPart::ToolResult { tool_use_id, content: result, is_error }
                    if matches!(role, Role::User) && content.is_empty() =>
                {
                    let result = result.map(System::text).unwrap_or_default();
                    let text = if is_error == Some(true) {
                        format!("Tool execution failed.\n{result}")
                    } else {
                        result
                    };
                    messages.push(Message::tool_result(tool_use_id, text));
                }
                _ => return Err(ChatError::parameter(
                    "invalid_value", "The message role or block order does not support this content.", "messages",
                )),
            }
        }
        if !content.is_empty() || !calls.is_empty() {
            messages.push(Message::with_calls(role, content, calls));
        }
        Ok(())
    }
}

impl CreateMessage {
    pub(super) fn normalize(self) -> Result<(ChatRequest, Wire), ChatError> {
        if let Some(field) = self.unsupported.keys().next() {
            let message = match field.as_str() {
                "thinking" => "The Messages route does not support the thinking parameter. Omit thinking.",
                "context_management" => "The Messages route does not support provider context management. Omit context_management.",
                _ => return Err(super::unsupported(field)),
            };
            return Err(ChatError::parameter("unsupported_parameter", message, field));
        }
        if self.output_config.as_ref().is_some_and(|config| config.effort.is_some()) {
            return Err(ChatError::parameter(
                "unsupported_parameter",
                "The Messages route does not support output effort. Omit output_config.effort.",
                "output_config.effort",
            ));
        }
        if self.metadata.and_then(|metadata| metadata.user_id).is_some_and(|user_id| user_id.chars().count() > 512) {
            return Err(ChatError::parameter(
                "invalid_value", "metadata.user_id accepts at most 512 characters.", "metadata.user_id",
            ));
        }
        let mut messages = Vec::new();
        if let Some(mut system) = self.system {
            // Claude Code can embed its billing header in a standalone system block.
            let billing_only = if let System::Parts(parts) = &mut system {
                let had_blocks = !parts.is_empty();
                parts.retain(|SystemText::Text { text }|
                    !text.starts_with("x-anthropic-billing-header: ") || text.contains(['\r', '\n']));
                had_blocks && parts.is_empty()
            } else {
                false
            };
            if !billing_only {
                messages.push(Message::plain(Role::System, system.text()));
            }
        }
        for message in self.messages {
            message.append(&mut messages)?;
        }
        let (tool_choice, disable_parallel) = match self.tool_choice {
            Some(ClientToolChoice::Auto { disable_parallel_tool_use }) =>
                (Some(ToolChoice::Mode(ToolMode::Auto)), disable_parallel_tool_use),
            Some(ClientToolChoice::Any { disable_parallel_tool_use }) =>
                (Some(ToolChoice::Mode(ToolMode::Required)), disable_parallel_tool_use),
            Some(ClientToolChoice::Tool { name, disable_parallel_tool_use }) =>
                (Some(ToolChoice::Function { kind: ToolType::Function, function: FunctionName { name } }),
                disable_parallel_tool_use),
            Some(ClientToolChoice::None) => (Some(ToolChoice::Mode(ToolMode::None)), None),
            None => (None, None),
        };
        let response_format = self.output_config.and_then(|config| config.format).map(|format| {
            let OutputFormat::JsonSchema { schema } = format;
            ResponseFormat::JsonSchema {
                json_schema: OutputSchema {
                    name: "output".into(), description: None, schema, strict: Some(true),
                },
            }
        });
        Ok((ChatRequest {
            model: self.model,
            messages,
            stream: self.stream,
            stream_options: None,
            n: None,
            max_tokens: Some(self.max_tokens),
            max_completion_tokens: None,
            temperature: self.temperature,
            top_p: self.top_p,
            tools: self.tools.into_iter().map(|tool| Tool {
                kind: ToolType::Function,
                function: FunctionDefinition {
                    name: tool.name, description: tool.description,
                    parameters: Some(tool.input_schema), strict: tool.strict,
                },
            }).collect(),
            tool_choice,
            parallel_tool_calls: disable_parallel.map(|disabled| !disabled),
            response_format,
            modalities: Vec::new(),
            audio: None,
            unsupported: BTreeMap::new(),
        }, Wire::Anthropic))
    }
}

pub(in crate::gateway_demo) struct MessageAccess(super::ChatAccess);

#[axum::async_trait]
impl FromRequestParts<super::AppState> for MessageAccess {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &super::AppState) -> Result<Self, Response> {
        translate_authorization(&mut parts.headers).map_err(|error| error.anthropic_response())?;
        super::ChatAccess::from_request_parts(parts, state)
            .await
            .map(Self)
            .map_err(|error| error.anthropic_response())
    }
}

/// Run an Anthropic Messages request through TokenCraft's scoped inference gateway.
#[utoipa::path(
    post, path = "/v1/messages", operation_id = "createAnthropicMessage", tag = "chat",
    security(("project_api_key" = []), ("api_key" = [])),
    request_body = CreateMessage,
    params(
        ("x-api-key" = Option<String>, Header, description = "Alternative to the TokenCraft bearer key."),
        ("Idempotency-Key" = Option<String>, Header, description = "Stable key for the request intent."),
        ("X-TokenCraft-Client-Ref" = Option<String>, Header, description = "Authorized client reference."),
        ("X-TokenCraft-Max-Cost-Nanos" = Option<i64>, Header, description = "Estimated price cap in nano-USD."),
    ),
    responses(
        (status = 200, description = "Buffered message or Anthropic server-sent events.",
            content((Envelope = "application/json"), (String = "text/event-stream")),
            headers(
                ("Location" = String, description = "Native request status URL."),
                ("TokenCraft-Request-Id" = String, description = "Canonical request identifier.")
            )),
        (status = 503, description = "Input asset storage is busy or the gateway is temporarily unavailable.", body = Object,
            headers(("Retry-After" = u32, description = "Wait before retrying the same intent and idempotency key, in seconds."))),
        (status = "default", description = "Message request error.", body = Object)
    )
)]
pub(in crate::gateway_demo) async fn create(
    State(state): State<super::AppState>,
    Extension(catalog): Extension<std::sync::Arc<super::CatalogStore>>,
    Extension(webhooks): Extension<Option<std::sync::Arc<super::WebhookConfig>>>,
    Extension(providers): Extension<Option<std::sync::Arc<super::ProviderRuntime>>>,
    MessageAccess(access): MessageAccess,
    headers: HeaderMap,
    body: Result<Json<CreateMessage>, JsonRejection>,
) -> Response {
    match super::execute(state, catalog, webhooks, providers, access, headers, WireRequest::Anthropic(body)).await {
        Ok(response) => response,
        Err(error) => error.anthropic_response(),
    }
}

fn translate_authorization(headers: &mut HeaderMap) -> Result<(), ChatError> {
    super::ensure_single_key_header(headers)?;
    let Some(key) = super::header(headers, "x-api-key")? else { return Ok(()) };
    let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {key}")) else {
        return Err(ChatError::new(StatusCode::UNAUTHORIZED, "invalid_api_key", "Supply a TokenCraft API key."));
    };
    value.set_sensitive(true);
    headers.remove("x-api-key");
    headers.insert(AUTHORIZATION, value);
    Ok(())
}

#[derive(Serialize, ToSchema)]
#[schema(as = AnthropicMessage)]
pub(super) struct Envelope {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    model: String,
    content: Vec<OutputBlock>,
    stop_reason: Option<&'static str>,
    stop_sequence: Option<String>,
    usage: Usage,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schema(as = AnthropicOutputBlock)]
enum OutputBlock {
    Text { text: String },
    ToolUse { id: String, name: String, #[schema(value_type = Object)] input: Value },
}

#[derive(Serialize, ToSchema)]
#[schema(as = AnthropicUsage)]
struct Usage {
    input_tokens: i32,
    output_tokens: i32,
}

impl Envelope {
    fn start(request: &str, model: &str) -> Self {
        Self {
            id: format!("msg_{}", request.strip_prefix("req_").unwrap_or(request)),
            kind: "message", role: "assistant", model: model.into(), content: Vec::new(),
            stop_reason: None, stop_sequence: None, usage: Usage { input_tokens: 0, output_tokens: 0 },
        }
    }

    pub(super) fn terminal(
        request: &str, model: &str, result: ChatResult, reason: &str, token_counts: Option<(i32, i32)>,
    ) -> Result<Self, ChatError> {
        let mut message = Self::start(request, model);
        message.stop_reason = Some(stop_reason(reason));
        if let Some((input_tokens, output_tokens)) = token_counts {
            message.usage = Usage { input_tokens, output_tokens };
        }
        if !result.text.is_empty() {
            message.content.push(OutputBlock::Text { text: result.text });
        }
        for tool in result.tool_calls {
            let input = serde_json::from_str::<Value>(&tool.function.arguments).ok()
                .filter(Value::is_object).ok_or_else(|| ChatError::new(
                    StatusCode::BAD_GATEWAY, "malformed_tool_input", "The provider returned invalid tool arguments.",
                ))?;
            message.content.push(OutputBlock::ToolUse { id: tool.id, name: tool.function.name, input });
        }
        Ok(message)
    }
}

fn stop_reason(finish_reason: &str) -> &'static str {
    match finish_reason {
        "tool_calls" => "tool_use",
        "length" => "max_tokens",
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

#[derive(Default)]
pub(super) struct Stream {
    text_index: Option<usize>,
    tools: BTreeMap<u8, StreamingTool>,
    started: usize,
}

#[derive(Default)]
struct StreamingTool {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    index: Option<usize>,
}

impl Stream {
    pub(super) fn start(&self, request: &str, model: &str) -> Event {
        event("message_start", json!({"message": Envelope::start(request, model)}))
    }

    pub(super) fn delta(&mut self, delta: ChatDelta) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
            let index = *self.text_index.get_or_insert_with(|| {
                let index = self.started;
                self.started += 1;
                events.push(event("content_block_start", json!({
                    "index": index, "content_block": {"type":"text","text":""},
                })));
                index
            });
            events.push(event("content_block_delta", json!({
                "index":index,"delta":{"type":"text_delta","text":text},
            })));
        }
        for delta in delta.tool_calls {
            let tool = self.tools.entry(delta.index).or_default();
            if let Some(id) = delta.id { tool.id = Some(id); }
            let mut argument_delta = None;
            if let Some(function) = delta.function {
                if let Some(name) = function.name { tool.name = Some(name); }
                if let Some(arguments) = function.arguments {
                    if tool.index.is_none() { tool.arguments.push_str(&arguments); }
                    else { argument_delta = Some(arguments); }
                }
            }
            if let (None, Some(id), Some(name)) = (tool.index, tool.id.as_ref(), tool.name.as_ref()) {
                let index = self.started;
                self.started += 1;
                tool.index = Some(index);
                events.push(event("content_block_start", json!({
                    "index": index,
                    "content_block": {"type":"tool_use","id":id,"name":name,"input":{}},
                })));
                argument_delta = Some(std::mem::take(&mut tool.arguments));
            }
            if let (Some(index), Some(arguments)) = (tool.index, argument_delta.filter(|value| !value.is_empty())) {
                events.push(event("content_block_delta", json!({
                    "index": index, "delta": {"type":"input_json_delta","partial_json":arguments},
                })));
            }
        }
        events
    }

    pub(super) fn finish(&self, envelope: Envelope) -> Vec<Event> {
        let mut events = (0..self.started).map(|index| event("content_block_stop", json!({"index":index})))
            .collect::<Vec<_>>();
        events.push(event("message_delta", json!({
            "delta": {"stop_reason":envelope.stop_reason,"stop_sequence":envelope.stop_sequence},
            "usage": envelope.usage,
        })));
        events.push(event("message_stop", json!({})));
        events
    }
}

fn event(kind: &str, mut body: Value) -> Event {
    body["type"] = json!(kind);
    Event::default().event(kind).data(body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_translate_exactly_one_credential_before_shared_authorization() {
        let key = format!("tc_project_{}", "a".repeat(64));
        let token = HeaderValue::from_str(&key).expect("fixture project key");
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", token.clone());
        assert!(translate_authorization(&mut headers).is_ok());
        let bearer = headers.get(AUTHORIZATION).expect("translated bearer");
        assert_eq!(bearer.to_str().unwrap(), format!("Bearer {key}"));
        assert!(bearer.is_sensitive());
        assert!(!headers.contains_key("x-api-key"));
        assert!(super::super::ensure_single_key_header(&headers).is_ok());
        assert!(translate_authorization(&mut headers).is_ok());

        headers.insert("x-api-key", token.clone());
        let error = translate_authorization(&mut headers).err().expect("mixed credentials");
        assert_eq!(error.anthropic_response().status(), StatusCode::UNAUTHORIZED);
        headers.remove(AUTHORIZATION);
        headers.append("x-api-key", token);
        let error = translate_authorization(&mut headers).err().expect("duplicate credentials");
        assert_eq!(error.anthropic_response().status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn claude_messages_omit_client_attribution_and_preserve_tool_failure() {
        let body: CreateMessage = serde_json::from_value(json!({
            "model": "claude-fixture",
            "max_tokens": 256,
            "metadata": {"user_id": "private-client-attribution"},
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.319;"},
                {"type": "text", "text": "Keep the real system instructions."}
            ],
            "messages": [
                {"role": "user", "content": "Read the fixture."},
                {"role": "assistant", "content": [
                    {"type":"tool_use", "id":"toolu_read", "name":"Read", "input":{"file_path":"note.txt"}}
                ]},
                {"role": "user", "content": [
                    {"type":"tool_result", "tool_use_id":"toolu_read", "is_error":true,
                     "content":[{"type":"text", "text":"The fixture file is unavailable."}]}
                ]}
            ]
        })).expect("Claude request");
        let (request, _) = body.normalize().ok().expect("normalized Claude request");
        let messages = serde_json::to_value(&request.messages).expect("canonical messages");
        assert_eq!(messages[0], json!({"role":"system","content":"Keep the real system instructions."}));
        assert_eq!(messages[3], json!({
            "role": "tool",
            "tool_call_id": "toolu_read",
            "content": "Tool execution failed.\nThe fixture file is unavailable."
        }));
        assert!(!messages.to_string().contains("private-client-attribution"));
    }

    #[test]
    fn claude_messages_report_requests_for_unavailable_vendor_controls() {
        for (field, value, expected) in [
            ("thinking", json!({"type":"adaptive"}), "Omit thinking"),
            ("context_management", json!({"edits":[]}), "Omit context_management"),
            ("output_config", json!({"effort":"high"}), "Omit output_config.effort"),
            ("metadata", json!({"user_id":"é".repeat(513)}), "at most 512 characters"),
        ] {
            let mut body = json!({
                "model": "claude-fixture", "max_tokens": 256,
                "messages": [{"role":"user", "content":"Read the fixture."}],
            });
            body[field] = value;
            let request: CreateMessage = serde_json::from_value(body).expect("parse the control");
            let error = request.normalize().err().expect("reject unavailable or invalid control");
            assert!(error.stream_data().contains(expected));
        }
    }
}
