use reqwest::{Response, header};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gateway_demo::compute_evidence::{ComputeSelection, valid_sha256};

use super::super::queue::read_body;

const BODY_LIMIT: usize = 128 * 1024;
const DISCOVERY_LIMIT: usize = 1024 * 1024;
pub(super) const OUTPUT_LIMIT: u32 = 32;

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Json,
    Sse,
}

impl Mode {
    pub(super) fn media_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Sse => "text/event-stream",
        }
    }

    pub(super) fn streaming(self) -> bool {
        matches!(self, Self::Sse)
    }
}

#[derive(Deserialize)]
pub(super) struct ModelList {
    pub data: Vec<Model>,
}

#[derive(Deserialize)]
pub(super) struct Model {
    pub id: String,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Usage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
}

impl Usage {
    fn parse(value: &Value) -> Option<Self> {
        let usage: Self = serde_json::from_value(value.clone()).ok()?;
        (usage.prompt_tokens > 0
            && (1..=OUTPUT_LIMIT).contains(&usage.completion_tokens)
            && usage.prompt_tokens.checked_add(usage.completion_tokens) == Some(usage.total_tokens))
        .then_some(usage)
    }
}

fn has_media_type(response: &Response, expected: &str) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case(expected))
}

pub(super) async fn model_list(response: Response) -> Result<ModelList, &'static str> {
    if !has_media_type(&response, "application/json") {
        return Err("model_list_invalid");
    }
    let bytes = read_body(response, DISCOVERY_LIMIT)
        .await
        .map_err(|_| "model_list_unreadable")?;
    serde_json::from_slice(&bytes).map_err(|_| "model_list_invalid")
}

pub(super) async fn completion(
    response: Response,
    id: &str,
    mode: Mode,
) -> Result<Usage, &'static str> {
    if !has_media_type(&response, mode.media_type()) {
        return Err("gateway_content_type_unexpected");
    }
    let bytes = read_body(response, BODY_LIMIT)
        .await
        .map_err(|_| "gateway_body_unreadable")?;
    match mode {
        Mode::Json => json_completion(&bytes, id),
        Mode::Sse => sse_completion(&bytes, id),
    }
}

fn json_completion(bytes: &[u8], id: &str) -> Result<Usage, &'static str> {
    let document: Value = serde_json::from_slice(bytes).map_err(|_| "json_invalid")?;
    let choice = &document["choices"][0];
    if document["id"].as_str() != Some(id)
        || !text(&choice["message"]["content"])
        || !finished(&choice["finish_reason"])
    {
        return Err("json_completion_incomplete");
    }
    Usage::parse(&document["usage"]).ok_or("json_usage_invalid")
}

fn sse_completion(bytes: &[u8], id: &str) -> Result<Usage, &'static str> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|_| "sse_invalid")?
        .replace("\r\n", "\n");
    let (mut delivered, mut finish, mut done) = (false, false, false);
    let mut usage = None;
    for event in raw.split_inclusive("\n\n") {
        let mut data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|value| value.strip_prefix(' ').unwrap_or(value))
            .peekable();
        if data.peek().is_none() {
            continue;
        }
        if done || !event.ends_with("\n\n") {
            return Err("sse_invalid");
        }
        let data = data.collect::<Vec<_>>().join("\n");
        if data == "[DONE]" {
            done = true;
            continue;
        }
        let document: Value = serde_json::from_str(&data).map_err(|_| "sse_invalid")?;
        if document.get("error").is_some() {
            return Err("sse_gateway_error");
        }
        if document["id"].as_str() != Some(id) {
            return Err("sse_receipt_mismatch");
        }
        let choices = document["choices"].as_array().ok_or("sse_invalid")?;
        if let [choice] = choices.as_slice() {
            if finish || usage.is_some() {
                return Err("sse_invalid");
            }
            delivered |= text(&choice["delta"]["content"]);
            finish = finished(&choice["finish_reason"]);
        } else if choices.is_empty() && finish && usage.is_none() {
            usage = Some(Usage::parse(&document["usage"]).ok_or("sse_usage_invalid")?);
        } else {
            return Err("sse_invalid");
        }
    }
    if !delivered || !finish || !done {
        return Err("sse_completion_incomplete");
    }
    usage.ok_or("sse_usage_missing")
}

fn text(value: &Value) -> bool {
    value.as_str().is_some_and(|value| !value.trim().is_empty())
}

fn finished(value: &Value) -> bool {
    matches!(value.as_str(), Some("stop" | "length"))
}

pub(super) async fn trace(
    response: Result<Response, reqwest::Error>,
    id: &str,
    offer: &str,
    expected: &ComputeSelection,
    require_runtime_identity: bool,
) -> Result<Option<String>, &'static str> {
    let response = response.map_err(|_| "trace_unavailable")?;
    if !response.status().is_success() || !has_media_type(&response, "application/json") {
        return Err("trace_unavailable");
    }
    let bytes = read_body(response, BODY_LIMIT)
        .await
        .map_err(|_| "trace_unavailable")?;
    verify_trace(&bytes, id, offer, expected, require_runtime_identity)
}

#[derive(Deserialize)]
struct Trace {
    evidence: Evidence,
    provider_path: ProviderPath,
}

#[derive(Deserialize)]
struct Evidence {
    request_id: String,
    status: String,
}

#[derive(Deserialize)]
struct ProviderPath {
    admitted_offer_id: Option<String>,
    attempts: Vec<ProviderAttempt>,
}

#[derive(Deserialize)]
struct ProviderAttempt {
    offer_id: String,
    state: String,
    compute_attempts: Option<Vec<Attempt>>,
}

#[derive(Deserialize)]
struct Attempt {
    selection: ComputeSelection,
    observed_manifest_sha256: Option<String>,
    #[serde(default)]
    runtime_manifest_mismatch: bool,
}

fn verify_trace(
    bytes: &[u8],
    id: &str,
    offer: &str,
    expected: &ComputeSelection,
    require_runtime_identity: bool,
) -> Result<Option<String>, &'static str> {
    let trace: Trace = serde_json::from_slice(bytes).map_err(|_| "trace_invalid")?;
    if trace.evidence.request_id != id || trace.evidence.status != "succeeded" {
        return Err("trace_completion_unconfirmed");
    }
    let [attempt] = trace.provider_path.attempts.as_slice() else {
        return Err("trace_route_mismatch");
    };
    if trace.provider_path.admitted_offer_id.as_deref() != Some(offer)
        || attempt.offer_id != offer
        || attempt.state != "succeeded"
    {
        return Err("trace_route_mismatch");
    }
    let [served] = attempt.compute_attempts.as_deref().unwrap_or_default() else {
        return Err("trace_target_unconfirmed");
    };
    let actual = &served.selection;
    if actual.home_cell != expected.home_cell
        || actual.stack != expected.stack
        || actual.target != expected.target
    {
        return Err("trace_target_mismatch");
    }
    if actual.binding_sha256 != expected.binding_sha256
        || actual.deployment_manifest_sha256 != expected.deployment_manifest_sha256
    {
        return Err("trace_deployment_mismatch");
    }
    if served.runtime_manifest_mismatch {
        return Err("runtime_manifest_mismatch");
    }
    match served.observed_manifest_sha256.as_deref() {
        Some(value)
            if !valid_sha256(value)
                || Some(value) != expected.deployment_manifest_sha256.as_deref() =>
        {
            Err("runtime_manifest_mismatch")
        }
        None if require_runtime_identity => Err("runtime_manifest_missing"),
        _ => Ok(served.observed_manifest_sha256.clone()),
    }
}
