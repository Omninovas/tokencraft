use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use db_queries::gateway_requests::chat_streams;
use reqwest::header;
use serde::{de::IgnoredAny, Deserialize};
use serde_json::Value;

use crate::gateway_demo::chat_input::{
    valid_tool_label, AudioOutput, ChatDelta, ChatParameters, FunctionCall, ImageOutput,
    OutputModality, ToolCall, ToolCallDelta, ToolType,
};
use super::super::payloads::Payloads;
use super::{
    provider_label, response_limit, safe_label, ChatCall, ChatClient, ChatDispatch, ChatInput,
    ChatResult, Completion, SubmitOutcome, Usage, MAX_MEDIA_RESULT, MAX_RESULT,
};

const MAX_FRAME: usize = 64 * 1024;
const MAX_MEDIA_FRAME: usize = MAX_MEDIA_RESULT + MAX_FRAME;
// Allow space for the typed delta marker and authenticated encryption.
const MAX_ENCRYPTED_DELTA_BYTES: usize = MAX_MEDIA_FRAME + 64;
const MAX_CHUNKS: i16 = 512;

pub(in crate::gateway_demo::providers) struct StreamSink<'a> {
    pub pool: &'a db::PgPool,
    pub request: &'a str,
    pub trace_id: Option<&'a str>,
    pub lease: DateTime<Utc>,
    pub payloads: &'a Payloads,
}

impl ChatClient {
    pub(in crate::gateway_demo::providers) async fn stream(
        &self,
        model: &str,
        input: ChatInput,
        sink: StreamSink<'_>,
        tenant_key: Option<&header::HeaderValue>,
    ) -> sqlx::Result<SubmitOutcome> {
        let mut response = match self
            .send(&ChatCall {
                model,
                input: &input,
                stream: true,
                tenant_key,
                dispatch: Some(ChatDispatch {
                    pool: Some(sink.pool),
                    request_id: sink.request,
                    trace_id: sink.trace_id,
                    lease: sink.lease,
                }),
            })
            .await
        {
            Ok(response) => response,
            Err(outcome) => return Ok(outcome),
        };
        let is_sse = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"));
        if !is_sse {
            return Ok(SubmitOutcome::Uncertain("provider_response_unrecognized"));
        }

        let mut state = Accumulator::default();
        let mut buffer = Vec::new();
        let mut data = Vec::new();
        let mut received = 0;
        let mut first_line = true;
        let mut skip_lf = false;
        let max_body = response_limit(&input.parameters);
        let max_frame = if max_body > super::DEFAULT_MAX_BODY { MAX_MEDIA_FRAME } else { MAX_FRAME };
        while let Ok(Some(chunk)) = response.chunk().await {
            received += chunk.len();
            if received > max_body {
                break;
            }
            buffer.extend_from_slice(&chunk);
            let mut remaining = buffer.as_slice();
            while let Some(mut line) = next_line(&mut remaining, &mut skip_lf) {
                if first_line {
                    line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
                    first_line = false;
                }
                if line.is_empty() && !data.is_empty() {
                    if data == b"[DONE]" {
                        return Ok(state.outcome(true, &input.parameters, self.reports_billed_usd, model));
                    }
                    if !state.accept(&data, &sink, &input.parameters).await? {
                        return Ok(state.outcome(false, &input.parameters, self.reports_billed_usd, model));
                    }
                    data.clear();
                } else if let Some(field) = line.strip_prefix(b"data:") {
                    if !data.is_empty() {
                        data.push(b'\n');
                    }
                    data.extend_from_slice(field.strip_prefix(b" ").unwrap_or(field));
                    if data.len() > max_frame {
                        return Ok(state.outcome(false, &input.parameters, self.reports_billed_usd, model));
                    }
                }
            }
            let consumed = buffer.len() - remaining.len();
            buffer.drain(..consumed);
            if buffer.len() > max_frame {
                break;
            }
        }
        Ok(state.outcome(false, &input.parameters, self.reports_billed_usd, model))
    }
}

fn next_line<'a>(input: &mut &'a [u8], skip_lf: &mut bool) -> Option<&'a [u8]> {
    // A CR ends the line immediately. Its optional LF can arrive in the next chunk.
    if !input.is_empty() && std::mem::take(skip_lf) {
        *input = input.strip_prefix(b"\n").unwrap_or(*input);
    }
    let bytes = *input;
    let end = bytes.iter().position(|byte| matches!(*byte, b'\r' | b'\n'))?;
    *skip_lf = bytes[end] == b'\r';
    *input = &bytes[end + 1..];
    Some(&bytes[..end])
}

#[derive(Deserialize)]
struct Frame {
    id: String,
    model: Option<String>,
    provider: Option<Value>,
    choices: Vec<Choice>,
    usage: Option<Usage>,
    error: Option<IgnoredAny>,
}

impl Frame {
    fn is_usage_footer(&self, finished: Option<&str>) -> bool {
        if finished.is_none() || self.error.is_some() || self.usage.is_none() {
            return false;
        }
        // Some compatible endpoints repeat the finish marker in their usage footer.
        match self.choices.as_slice() {
            [] => true,
            [choice] => {
                let delta = &choice.delta.chat;
                choice.index == 0
                    && choice.finish_reason.as_deref() == finished
                    && choice.delta.function_call.is_none()
                    && delta.content.as_deref().is_none_or(str::is_empty)
                    && delta.tool_calls.is_empty()
                    && delta.images.is_empty()
                    && delta.audio.is_none()
            }
            _ => false,
        }
    }
}

#[derive(Deserialize)]
struct Choice {
    index: u8,
    #[serde(default)]
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct Delta {
    #[serde(flatten)]
    chat: ChatDelta,
    function_call: Option<IgnoredAny>,
}

#[derive(Default)]
struct PendingToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl PendingToolCall {
    fn append(&mut self, delta: &ToolCallDelta) -> bool {
        if let Some(id) = &delta.id {
            if !valid_tool_label(id) || self.id.as_ref().is_some_and(|prior| prior != id) {
                return false;
            }
            self.id.get_or_insert_with(|| id.clone());
        }
        if let Some(function) = &delta.function {
            if let Some(name) = &function.name {
                if !valid_tool_label(name) || self.name.as_ref().is_some_and(|prior| prior != name) {
                    return false;
                }
                self.name.get_or_insert_with(|| name.clone());
            }
            if let Some(arguments) = &function.arguments {
                if self.arguments.len() + arguments.len() > 16 * 1024 {
                    return false;
                }
                self.arguments.push_str(arguments);
            }
        }
        true
    }

    fn finish(self) -> Option<ToolCall> {
        Some(ToolCall {
            id: self.id?,
            kind: ToolType::Function,
            function: FunctionCall { name: self.name?, arguments: self.arguments },
        })
    }
}

#[derive(Default)]
struct Accumulator {
    handle: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    finish_reason: Option<String>,
    text: String,
    tools: BTreeMap<u8, PendingToolCall>,
    images: Vec<ImageOutput>,
    audio: Option<AudioOutput>,
    audio_bytes: Vec<u8>,
    usage: Usage,
    billed_usd_nanos: Option<i64>,
    cost_conflict: bool,
    ordinal: i16,
}

impl Accumulator {
    async fn accept(
        &mut self,
        data: &[u8],
        sink: &StreamSink<'_>,
        parameters: &ChatParameters,
    ) -> sqlx::Result<bool> {
        let Ok(frame) = serde_json::from_slice::<Frame>(data) else {
            return Ok(false);
        };
        let usage_footer = frame.is_usage_footer(self.finish_reason.as_deref());
        let Some(handle) = safe_label(frame.id, 160) else {
            return Ok(false);
        };
        if self
            .handle
            .as_ref()
            .is_some_and(|existing| existing != &handle)
        {
            return Ok(false);
        }
        self.handle.get_or_insert(handle);
        self.model = frame
            .model
            .and_then(|value| safe_label(value, 160))
            .or(self.model.take());
        if let Some(provider) = provider_label(frame.provider.as_ref().and_then(Value::as_str)) {
            self.provider = Some(provider.to_owned());
        }
        if let Some(usage) = frame.usage {
            if usage_footer && usage.cost.is_some() {
                match usage.billed_usd_nanos() {
                    Some(amount) if self.billed_usd_nanos.is_none_or(|previous| previous == amount) =>
                        self.billed_usd_nanos = Some(amount),
                    _ => self.cost_conflict = true,
                }
            }
            self.usage = usage;
        }
        if frame.error.is_some() {
            return Ok(false);
        }
        if usage_footer {
            return Ok(true);
        }
        let [choice] = frame.choices.as_slice() else {
            return Ok(frame.choices.is_empty());
        };
        if self.finish_reason.is_some()
            || choice.index != 0
            || choice.delta.function_call.is_some()
        {
            return Ok(false);
        }
        let delta = &choice.delta.chat;
        let content = delta.content.as_deref().unwrap_or_default();
        if !content.is_empty() || !delta.tool_calls.is_empty() || !delta.images.is_empty() || delta.audio.is_some() {
            if self.text.len() + content.len() > MAX_RESULT || self.ordinal == MAX_CHUNKS
                || delta.tool_calls.len() > 16
            {
                return Ok(false);
            }
            for tool in &delta.tool_calls {
                if tool.index >= 16 || (parameters.parallel_tool_calls == Some(false) && tool.index != 0)
                    || tool.function.as_ref().and_then(|function| function.name.as_deref())
                        .is_some_and(|name| !parameters.allows_tool(name))
                    || !self.tools.entry(tool.index).or_default().append(tool)
                {
                    return Ok(false);
                }
            }
            if !delta.images.is_empty() {
                if !parameters.modalities.contains(&OutputModality::Image)
                    || self.images.len() + delta.images.len() > 8
                    || delta.images.iter().any(|image| !image.valid(MAX_MEDIA_RESULT))
                {
                    return Ok(false);
                }
                self.images.extend(delta.images.iter().cloned());
            }
            if let Some(audio) = &delta.audio {
                if !parameters.modalities.contains(&OutputModality::Audio)
                    || !self.audio.get_or_insert_with(AudioOutput::default).append_metadata(audio)
                {
                    return Ok(false);
                }
                if let Some(fragment) = &audio.data {
                    let Ok(decoded) = STANDARD.decode(fragment) else {
                        return Ok(false);
                    };
                    if self.audio_bytes.len() + decoded.len() > MAX_MEDIA_RESULT * 3 / 4 {
                        return Ok(false);
                    }
                    self.audio_bytes.extend_from_slice(&decoded);
                }
            }
            let ordinal = self.ordinal + 1;
            let Some(payload) = delta.encode().and_then(|bytes| {
                sink.payloads.seal(sink.request, &purpose(ordinal), bytes)
            })
            else {
                return Ok(false);
            };
            if payload.len() > MAX_ENCRYPTED_DELTA_BYTES {
                return Ok(false);
            }
            if !chat_streams::append(
                sink.pool,
                sink.request,
                sink.lease,
                ordinal,
                &payload,
                self.handle.as_deref().expect("validated upstream handle"),
            )
            .await?
            {
                return Ok(false);
            }
            self.ordinal = ordinal;
            self.text.push_str(content);
        }
        if let Some(reason) = choice.finish_reason.as_deref() {
            if !matches!(reason, "stop" | "length" | "content_filter" | "tool_calls") {
                return Ok(false);
            }
            self.finish_reason = Some(reason.into());
        }
        Ok(true)
    }

    fn outcome(mut self, done: bool, parameters: &ChatParameters, reports_billed_usd: bool, model: &str) -> SubmitOutcome {
        let Some(handle) = self.handle else {
            return SubmitOutcome::Uncertain("provider_stream_interrupted");
        };
        let tool_finished = self.finish_reason.as_deref() == Some("tool_calls");
        let has_tools = !self.tools.is_empty();
        let tools = self.tools.into_iter().enumerate().map(|(expected, (index, tool))| {
            (expected == usize::from(index)).then(|| tool.finish()).flatten()
        }).collect::<Option<Vec<_>>>();
        if let Some(audio) = &mut self.audio {
            audio.data = Some(STANDARD.encode(&self.audio_bytes));
        }
        let finished = done && self.finish_reason.is_some()
            && tool_finished == has_tools
            && tools.is_some()
            && self.audio.as_ref().is_none_or(|audio| audio.valid(
                parameters.audio.as_ref().map(|options| options.format), MAX_MEDIA_RESULT,
            ));
        let cost_usd_nanos = self.billed_usd_nanos.filter(|_| reports_billed_usd && !self.cost_conflict
            && self.model.as_deref() == Some(model));
        let completion = Completion {
            result: ChatResult {
                text: self.text,
                finish_reason: self.finish_reason,
                tool_calls: tools.unwrap_or_default(),
                images: self.images,
                audio: self.audio,
            },
            handle,
            model: self.model,
            provider: self.provider,
            input_tokens: self.usage.prompt_tokens.filter(|value| *value >= 0),
            output_tokens: self.usage.completion_tokens.filter(|value| *value >= 0),
            cost_usd_nanos,
        };
        if finished {
            completion.settle(parameters, SubmitOutcome::Interrupted)
        } else {
            SubmitOutcome::Interrupted(completion)
        }
    }
}

pub(in crate::gateway_demo) fn purpose(ordinal: i16) -> String {
    format!("stream/{ordinal}")
}

#[cfg(test)]
mod tests {
    use super::{next_line, Frame};
    use serde_json::json;

    #[test]
    fn accepts_only_a_matching_empty_finish_marker_in_a_usage_footer() {
        let mut footer = json!({
            "id": "fixture-stream",
            "choices": [{"index": 0, "finish_reason": "stop", "delta": {"role": "assistant", "content": null}}],
            "usage": {"prompt_tokens": 8, "completion_tokens": 3},
        });
        let accepts = |value, finish| {
            serde_json::from_value::<Frame>(value).unwrap().is_usage_footer(finish)
        };
        assert!(accepts(footer.clone(), Some("stop")));
        assert!(!accepts(footer.clone(), Some("length")));
        assert!(!accepts(footer.clone(), None));
        footer["choices"][0]["delta"]["content"] = json!("extra text");
        assert!(!accepts(footer.clone(), Some("stop")));
        footer["choices"] = json!([]);
        assert!(accepts(footer.clone(), Some("stop")));
        footer["error"] = json!({"message": "fixture"});
        assert!(!accepts(footer, Some("stop")));
    }


    #[test]
    fn accepts_cr_lf_and_crlf_split_across_chunks() {
        let mut skip_lf = false;
        let mut first = b"data: one\r".as_slice();
        assert_eq!(next_line(&mut first, &mut skip_lf), Some(b"data: one".as_slice()));
        assert_eq!(next_line(&mut first, &mut skip_lf), None);

        let mut second = b"\n\rdata: two\n\ndata: partial".as_slice();
        assert_eq!(next_line(&mut second, &mut skip_lf), Some(b"".as_slice()));
        assert_eq!(next_line(&mut second, &mut skip_lf), Some(b"data: two".as_slice()));
        assert_eq!(next_line(&mut second, &mut skip_lf), Some(b"".as_slice()));
        assert_eq!(next_line(&mut second, &mut skip_lf), None);
        assert_eq!(second, b"data: partial");
    }
}
