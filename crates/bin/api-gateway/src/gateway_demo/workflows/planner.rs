use std::collections::{BTreeMap, BTreeSet};

use db_queries::gateway_requests::RequestScope;
use serde::{Deserialize, Serialize};

use super::super::availability::RouteAvailability;
use super::super::capabilities::{Feature, InputKind, InputMetadata, OperationCapability, OperationInput, OperationKind, OutputOptions};
use super::super::chat_input;
use super::super::catalog::{public_model_id, Adapter, Catalog, Offer, Pricing};
use super::super::providers::ProviderRuntime;
use super::super::quote::{QuoteInput, Workload};
use super::super::routing_policy::Policies;
use super::graph::{Binding, Graph, InputField, Kind, Node, Setting, Value, ValueType};

#[derive(Serialize)]
pub(super) struct Primitive {
    pub kind: Kind,
    pub label: &'static str,
    pub output: ValueType,
    pub settings: &'static [Setting],
}

pub(super) fn primitives() -> Vec<Primitive> {
    [
        (Kind::Text, "Generate text"),
        (Kind::Image, "Generate image"),
        (Kind::Video, "Generate video"),
        (Kind::SpeechSynthesis, "Synthesize speech"),
        (Kind::Transcription, "Transcribe audio"),
    ]
    .into_iter()
    .map(|(kind, label)| Primitive {
        kind,
        label,
        output: kind.output(),
        settings: kind.settings(),
    })
    .collect()
}

#[derive(Serialize)]
pub(super) struct Model {
    pub id: String,
    pub kind: Kind,
    pub providers: BTreeSet<String>,
    pub aspect_ratios: BTreeSet<String>,
    pub durations: BTreeSet<u16>,
    pub resolutions: BTreeSet<String>,
    pub accepts_first_frame: bool,
    pub asset_inputs: BTreeSet<Vec<InputKind>>,
    #[serde(skip)]
    accepts_speech_wav: bool,
}

pub(super) fn available_offers<'a>(
    catalog: &'a Catalog,
    scope: Option<(&'a Policies, RequestScope<'a>)>,
) -> impl Iterator<Item = &'a Offer> {
    catalog.offers.iter().filter(move |offer| match scope {
        Some((policies, scope)) => policies.allows_offer(catalog, offer, scope),
        None => catalog.visible_to(offer, None),
    })
}

pub(super) fn offer_kind(offer: &Offer) -> Option<Kind> {
    match (&offer.pricing, offer.adapter) {
        (Pricing::Text { .. }, adapter) if adapter.supports_chat() || adapter == Adapter::Mock => Some(Kind::Text),
        (Pricing::Image { .. }, Adapter::ConnectorQueue | Adapter::Mock) => Some(Kind::Image),
        (Pricing::Video { .. }, Adapter::ConnectorQueue | Adapter::Mock) => Some(Kind::Video),
        (Pricing::Inference { operation: OperationKind::SpeechSynthesis, .. }, Adapter::ConnectorQueue) =>
            Some(Kind::SpeechSynthesis),
        (Pricing::Inference { operation: OperationKind::Transcription, .. }, Adapter::ConnectorQueue) =>
            Some(Kind::Transcription),
        _ => None,
    }
}

pub(super) const IMAGE_ROLES: [(&str, InputKind); 4] = [
    ("source_image", InputKind::SourceImage), ("mask", InputKind::Mask),
    ("first_frame", InputKind::FirstFrame), ("last_frame", InputKind::LastFrame),
];

pub(super) const CHAT_ROLES: [(&str, InputKind, ValueType); 4] = [
    ("reference_image", InputKind::ReferenceImage, ValueType::Image),
    ("reference_audio", InputKind::ReferenceAudio, ValueType::Audio),
    ("reference_video", InputKind::ReferenceVideo, ValueType::Video),
    ("document", InputKind::Document, ValueType::Document),
];

pub(super) fn asset_roles(node: &Node) -> Vec<InputKind> {
    select_asset_roles(|name| node.settings.contains_key(name))
}

pub(super) fn select_asset_roles(has_field: impl Fn(&str) -> bool) -> Vec<InputKind> {
    IMAGE_ROLES.into_iter()
        .chain(CHAT_ROLES.map(|(name, role, _)| (name, role)))
        .filter_map(|(name, role)| has_field(name).then_some(role))
        .collect()
}

pub(super) fn accepts_role_media(operation: OperationKind, role: InputKind, mime: &str) -> bool {
    match operation {
        OperationKind::Chat => chat_input::accepts_media_role(role, mime) && super::tool_plugins::upload_kind(mime).is_some(),
        OperationKind::Transcription => role == InputKind::ReferenceAudio && role.accepts(mime)
            && super::tool_plugins::upload_kind(mime) == Some(ValueType::Audio),
        _ => mime == super::super::artifacts::PNG && role.accepts(mime),
    }
}

fn accepts_roles(capability: OperationCapability, roles: &[InputKind]) -> bool {
    let chat_supports_output = capability.kind != OperationKind::Chat || roles.is_empty()
        || capability.features.contains(&Feature::TextOutput);
    chat_supports_output && roles.iter().all(|role| capability.inputs.get(role).is_some_and(|input| {
        input.max_count > 0 && input.media_types.iter().any(|mime| accepts_role_media(capability.kind, *role, mime))
    })) && capability.inputs.iter().all(|(role, input)| {
        usize::from(input.min_count) <= roles.iter().filter(|item| *item == role).count()
    })
}

pub(super) fn media_roles_supported(offer: &Offer, roles: &[InputKind]) -> bool {
    let operation = if roles.contains(&InputKind::SourceImage) {
        OperationKind::ImageEdit
    } else if roles.contains(&InputKind::FirstFrame) {
        OperationKind::ImageToVideo
    } else {
        OperationKind::legacy(&offer.pricing)
    };
    if offer.image_edit != (operation == OperationKind::ImageEdit) {
        return false;
    }
    offer.capability(operation).or_else(|| {
        (offer.capabilities.is_empty() && operation == OperationKind::ImageToVideo)
            .then(|| OperationCapability::legacy_frame(&offer.pricing)).flatten()
    }).is_some_and(|capability| accepts_roles(capability, roles))
}

pub(super) fn transcription_accepts_speech_wav(offer: &Offer) -> bool {
    offer.capability(OperationKind::Transcription).is_some_and(|operation| {
        operation.inputs.get(&InputKind::ReferenceAudio).is_some_and(|input| {
            input.media_types.contains(super::super::artifacts::WAV)
        })
    })
}

fn asset_choices(offer: &Offer, kind: Kind, runtime: Option<&ProviderRuntime>) -> Vec<Vec<InputKind>> {
    if matches!(kind, Kind::SpeechSynthesis | Kind::Transcription) {
        let roles = if kind == Kind::Transcription { vec![InputKind::ReferenceAudio] } else { Vec::new() };
        return if runtime.is_some_and(|value| value.queue_offer_binding(offer).is_some())
            && media_roles_supported(offer, &roles)
        {
            vec![roles]
        } else {
            Vec::new()
        };
    }
    let mut choices = Vec::new();
    if media_roles_supported(offer, &[]) {
        choices.push(Vec::new());
    }
    if kind == Kind::Text && runtime.is_some_and(|value| value.chat_offer(offer).is_some()) {
        // Each of the four typed fields is a single optional graph binding.
        for subset in 1..(1usize << CHAT_ROLES.len()) {
            let roles: Vec<_> = CHAT_ROLES.iter().enumerate()
                .filter_map(|(index, (_, role, _))| (subset & (1 << index) != 0).then_some(*role))
                .collect();
            if media_roles_supported(offer, &roles) {
                choices.push(roles);
            }
        }
    }
    if kind == Kind::Image && runtime.is_some_and(|value| value.accepts_image_edit(offer)) {
        choices.extend([vec![InputKind::SourceImage], vec![InputKind::SourceImage, InputKind::Mask]]
            .into_iter().filter(|roles| media_roles_supported(offer, roles)));
    }
    if kind == Kind::Video && runtime.is_some_and(|value| value.accepts_workflow_frame(offer)) {
        choices.extend([vec![InputKind::FirstFrame], vec![InputKind::FirstFrame, InputKind::LastFrame]]
            .into_iter().filter(|roles| media_roles_supported(offer, roles)));
    }
    choices
}

pub(super) fn models(
    catalog: &Catalog,
    runtime: Option<&ProviderRuntime>,
    scope: Option<(&Policies, RequestScope<'_>)>,
) -> Vec<Model> {
    let mut entries = BTreeMap::new();
    for offer in available_offers(catalog, scope) {
        let Some(kind) = offer_kind(offer) else { continue };
        let choices = asset_choices(offer, kind, runtime);
        if choices.is_empty() {
            continue;
        }
        let id = public_model_id(&offer.model);
        let (entry, all_mock) = entries.entry((id, kind as u8)).or_insert_with(|| {
            (Model {
                id: id.to_owned(),
                kind,
                providers: BTreeSet::new(),
                aspect_ratios: BTreeSet::new(),
                durations: BTreeSet::new(),
                resolutions: BTreeSet::new(),
                accepts_first_frame: false,
                asset_inputs: BTreeSet::new(),
                accepts_speech_wav: false,
            }, true)
        });
        *all_mock &= offer.adapter == Adapter::Mock;
        entry.asset_inputs.extend(choices);
        entry.accepts_speech_wav |= transcription_accepts_speech_wav(offer);
        entry.providers.insert(offer.provider.as_str().to_owned());
        match &offer.pricing {
            Pricing::Image { aspect_ratios, .. } => {
                entry.aspect_ratios.extend(aspect_ratios.iter().cloned())
            }
            Pricing::Video {
                aspect_ratios,
                durations_seconds,
                resolution,
                ..
            } => {
                entry.aspect_ratios.extend(aspect_ratios.iter().cloned());
                entry.durations.extend(durations_seconds);
                entry.resolutions.insert(resolution.clone());
            }
            _ => {}
        }
    }
    entries.into_values()
        .map(|(mut model, all_mock)| {
            if model.kind == Kind::Video && all_mock {
                model.asset_inputs.insert(vec![InputKind::FirstFrame]);
            }
            model.accepts_first_frame = model.asset_inputs.iter().any(|roles| roles.contains(&InputKind::FirstFrame));
            model
        })
        .collect()
}

pub(super) fn visual_operation(kind: Kind, roles: &[InputKind]) -> Option<OperationKind> {
    match kind {
        Kind::Image if roles.contains(&InputKind::SourceImage) => Some(OperationKind::ImageEdit),
        Kind::Image => Some(OperationKind::TextToImage),
        Kind::Video if roles.contains(&InputKind::FirstFrame) => Some(OperationKind::ImageToVideo),
        Kind::Video => Some(OperationKind::TextToVideo),
        _ => None,
    }
}

// A preview checks that a usable route still exists. Admission verifies actual
// asset sizes and metadata once a node has its inputs.
pub(super) fn preview_operation(
    offer: &Offer, step: Kind, roles: &[InputKind], transcribes_speech_wav: bool, output: Option<&OutputOptions>,
) -> Option<OperationInput> {
    let kind = if matches!(step, Kind::SpeechSynthesis | Kind::Transcription) {
        OperationKind::legacy(&offer.pricing)
    } else if step == Kind::Text && !roles.is_empty() {
        OperationKind::Chat
    } else if output.is_some() || !roles.is_empty() {
        visual_operation(step, roles)?
    } else {
        return None;
    };
    let capability = offer.capability(kind);
    let mut operation = OperationInput::new(kind);
    if let Some(output) = output {
        operation.output.clone_from(output);
    }
    if kind == OperationKind::Chat {
        operation.features.insert(Feature::TextOutput);
    }
    operation.verified_inputs = roles.iter().map(|role| {
        let limits = capability.as_ref().and_then(|operation| operation.inputs.get(role));
        let media_type = limits.and_then(|input| input.media_types.iter().find(|mime| {
            accepts_role_media(kind, *role, mime)
                && (!transcribes_speech_wav || mime.as_str() == crate::gateway_demo::artifacts::WAV)
        })).map_or_else(|| "image/png".to_owned(), String::clone);
        InputMetadata {
            kind: *role, media_type, byte_length: 1,
            dimensions: limits.and_then(|input| input.dimensions.first().copied()),
        }
    }).collect();
    Some(operation)
}

pub(super) fn preview_workloads(
    pricing: &Pricing,
    ratio: Option<&str>,
    duration: Option<u16>,
    resolution: Option<&str>,
) -> Vec<Workload> {
    let ratios = |offered: &[String]| ratio.map_or_else(
        || offered.to_vec(),
        |ratio| vec![ratio.to_owned()],
    );
    match pricing {
        Pricing::Image { aspect_ratios, .. } => ratios(aspect_ratios).into_iter().map(|aspect_ratio| {
            Workload::Image { count: 1, aspect_ratio, max_relative_error_bps: None }
        }).collect(),
        Pricing::Video { durations_seconds, aspect_ratios, resolution: offered_resolution, .. } => {
            let Some(duration_seconds) = duration.or_else(|| durations_seconds.first().copied()) else {
                return Vec::new();
            };
            ratios(aspect_ratios).into_iter().map(|aspect_ratio| Workload::Video {
                duration_seconds,
                aspect_ratio,
                resolution: resolution.unwrap_or(offered_resolution).to_owned(),
                max_relative_error_bps: None,
            }).collect()
        }
        _ => Vec::new(),
    }
}

pub(super) fn validate_models(
    graph: &Graph,
    catalog: &Catalog,
    runtime: Option<&ProviderRuntime>,
    scope: RequestScope<'_>,
    policies: &Policies,
) -> Result<(), String> {
    let models = models(catalog, runtime, Some((policies, scope)));
    for node in &graph.nodes {
        if node.kind == Kind::Tool || node.kind.is_logic() {
            continue;
        }
        let model = models
            .iter()
            .find(|model| model.id == node.model && model.kind == node.kind)
            .ok_or_else(|| {
                format!(
                    "Choose an available {} model for {}.",
                    label(node.kind),
                    node.title
                )
            })?;
        let roles = asset_roles(node);
        if !model.asset_inputs.contains(&roles) {
            return Err(format!("{} needs a model configured for its connected media inputs.", node.title));
        }
        if node.kind == Kind::Transcription && !model.accepts_speech_wav
            && matches!(node.settings.get("reference_audio"), Some(Binding::Step { step })
                if may_select_speech(graph, step))
        {
            return Err(format!("{} needs a transcription model that accepts speech WAVs.", node.title));
        }
        if let Some(output) = node.output.as_ref().filter(|output| !output.is_empty()) {
            if !supports_workflow_output(node, output, &roles, catalog, runtime, scope, policies) {
                return Err(format!("{} has no offer for its output settings and workload.", node.title));
            }
        }
    }
    Ok(())
}

fn may_select_speech(graph: &Graph, step: &str) -> bool {
    let mut pending = vec![step];
    let mut visited = std::collections::BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        match graph.nodes.iter().find(|node| node.id == id) {
            Some(node) if node.kind == Kind::SpeechSynthesis => return true,
            Some(node) if node.kind == Kind::Select => {
                for slot in ["on_true", "on_false"] {
                    if let Some(Binding::Step { step }) = node.settings.get(slot) {
                        pending.push(step);
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn supports_workflow_output(
    node: &Node,
    output: &OutputOptions,
    roles: &[InputKind],
    catalog: &Catalog,
    runtime: Option<&ProviderRuntime>,
    scope: RequestScope<'_>,
    policies: &Policies,
) -> bool {
    let fixed_text = |name: &str| {
        let Some(Binding::Fixed { value: Value::Text(value) }) = node.settings.get(name) else { return None };
        Some(value.as_str())
    };
    let duration = match node.settings.get("duration_seconds") {
        Some(Binding::Fixed { value: Value::Integer(value) }) => u16::try_from(*value).ok(),
        _ => None,
    };
    let availability = RouteAvailability::default();
    available_offers(catalog, Some((policies, scope))).any(|offer| {
        if public_model_id(&offer.model) != node.model
            || offer_kind(offer) != Some(node.kind)
            || !runtime.is_some_and(|provider| provider.queue_offer_binding(offer).is_some())
            || !asset_choices(offer, node.kind, runtime).iter().any(|choice| choice == roles)
        {
            return false;
        }
        let operation = preview_operation(offer, node.kind, roles, false, Some(output));
        preview_workloads(&offer.pricing, fixed_text("aspect_ratio"), duration, fixed_text("resolution"))
            .into_iter().any(|workload| {
                let input = QuoteInput {
                    model: node.model.clone(), workload, provider: None, preferred_providers: None,
                    fallback_offer_ids: Vec::new(), offer_thresholds: None,
                    max_total_usd_nanos: Some(node.max_usd_nanos), min_quality: None,
                    min_usage_accounts: None, data_requirements: None, operation: operation.clone(),
                };
                let selected = |candidate: &Offer| candidate.id == offer.id;
                let quote = if roles.contains(&InputKind::FirstFrame) {
                    catalog.scoped_workflow_frame_quote(input, scope, policies, &availability, selected)
                } else {
                    catalog.scoped_media_quote(input, scope, policies, &availability, selected)
                };
                quote.is_ok_and(|quote| quote.selected_offer_id.is_some())
            })
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanInput {
    pub intent: String,
    pub primitives: Option<Vec<RequestedStep>>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RequestedStep {
    pub kind: Kind,
    pub title: String,
    #[serde(default)]
    pub animated_image: bool,
}

pub(super) fn plan(input: PlanInput, models: &[Model]) -> Graph {
    let requested = input
        .primitives
        .filter(|steps| {
            (1..=8).contains(&steps.len())
                && steps
                    .iter()
                    .all(|step| !step.kind.is_logic() && !step.title.trim().is_empty() && step.title.len() <= 80)
        })
        .unwrap_or_else(|| local_steps(&input.intent));
    let mut nodes: Vec<Node> = Vec::new();
    let mut exports = BTreeMap::new();
    for (index, step) in requested.into_iter().enumerate() {
        let id = format!("{}_{index}", label(step.kind));
        let first_frame = step
            .animated_image
            .then(|| nodes.iter().rev().find(|node| node.kind == Kind::Image))
            .flatten();
        let roles = if step.kind == Kind::Transcription {
            &[InputKind::ReferenceAudio][..]
        } else if first_frame.is_some() {
            &[InputKind::FirstFrame][..]
        } else {
            &[][..]
        };
        let selected = models.iter().find(|model| model.kind == step.kind && model.asset_inputs.contains(roles))
            .or_else(|| models.iter().find(|model| model.kind == step.kind && model.asset_inputs.contains(&[][..])));
        let first_frame = first_frame.filter(|_| selected.is_some_and(|model| model.asset_inputs.contains(roles)));
        let mut settings = BTreeMap::from([(
            "prompt".into(),
            nodes
                .iter()
                .rev()
                .find(|node| node.kind == Kind::Text)
                .map(|node| Binding::Step {
                    step: node.id.clone(),
                })
                .unwrap_or_else(|| Binding::Request {
                    field: "brief".into(),
                }),
        )]);
        let fixed = |value| Binding::Fixed { value };
        if step.kind == Kind::Text {
            settings.insert(
                "system".into(),
                fixed(Value::Text(input.intent.trim().to_owned())),
            );
            settings.insert("max_output_tokens".into(), fixed(Value::Integer(256)));
        } else if step.kind == Kind::SpeechSynthesis {
            settings.insert("voice".into(), fixed(Value::Text(String::new())));
        } else if step.kind == Kind::Transcription {
            settings.remove("prompt");
            if let Some(source) = nodes.iter().rev().find(|node| node.kind == Kind::SpeechSynthesis) {
                settings.insert("reference_audio".into(), Binding::Step { step: source.id.clone() });
            }
        } else {
            let aspect = selected
                .and_then(|model| model.aspect_ratios.first())
                .map(String::as_str)
                .unwrap_or("16:9");
            settings.insert("aspect_ratio".into(), fixed(Value::Text(aspect.into())));
        }
        if step.kind == Kind::Video {
            let duration = selected
                .and_then(|model| model.durations.first())
                .copied()
                .unwrap_or(5);
            let resolution = selected
                .and_then(|model| model.resolutions.first())
                .map(String::as_str)
                .unwrap_or("540p");
            settings.insert(
                "duration_seconds".into(),
                fixed(Value::Integer(i64::from(duration))),
            );
            settings.insert("resolution".into(), fixed(Value::Text(resolution.into())));
            if let Some(source) = first_frame {
                settings.insert(
                    "first_frame".into(),
                    Binding::Step {
                        step: source.id.clone(),
                    },
                );
            }
        }
        exports.insert(id.clone(), id.clone());
        nodes.push(Node {
            id,
            title: step.title,
            kind: step.kind,
            model: selected.map(|model| model.id.clone()).unwrap_or_default(),
            max_usd_nanos: match step.kind {
                Kind::Text | Kind::SpeechSynthesis | Kind::Transcription => 50_000_000,
                Kind::Image => 250_000_000,
                Kind::Video => 1_000_000_000,
                Kind::Tool | Kind::Condition | Kind::Select => 0,
            },
            settings,
            output: None,
            tool: None,
            when: None,
            condition: None,
            select_type: None,
        });
    }
    let title = if nodes.len() == 1 {
        nodes[0].title.clone()
    } else {
        "Untitled workflow".into()
    };
    Graph {
        schema: 1,
        title,
        inputs: BTreeMap::from([(
            "brief".into(),
            InputField {
                title: "Brief".into(),
                kind: ValueType::Text,
                default: None,
                parameter: None,
            },
        )]),
        max_usd_nanos: nodes.iter().map(|node| node.max_usd_nanos).sum(),
        nodes,
        outputs: exports,
    }
}

fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::Text => "text",
        Kind::Image => "image",
        Kind::Video => "video",
        Kind::SpeechSynthesis => "speech_synthesis",
        Kind::Transcription => "transcription",
        Kind::Tool => "tool",
        Kind::Condition => "condition",
        Kind::Select => "select",
    }
}

fn local_steps(intent: &str) -> Vec<RequestedStep> {
    let intent = intent.to_ascii_lowercase();
    let words: BTreeSet<_> = intent.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let includes = |candidates: &[&str]| candidates.iter().any(|word| words.contains(word));
    let animation = includes(&["animate", "motion", "animation"]);
    let image = includes(&[
        "image",
        "images",
        "hero",
        "poster",
        "photo",
        "illustration",
        "still",
        "artwork",
    ]);
    let video = animation || includes(&["video", "clip", "trailer"]);
    let text = includes(&[
        "caption",
        "copy",
        "summarize",
        "rewrite",
        "translate",
        "script",
        "outline",
        "describe",
        "write",
    ]);
    let mut steps = Vec::new();
    if text || (!image && !video) {
        steps.push(RequestedStep {
            kind: Kind::Text,
            title: "Write copy".into(),
            animated_image: false,
        });
    }
    if image {
        steps.push(RequestedStep {
            kind: Kind::Image,
            title: "Generate hero".into(),
            animated_image: false,
        });
    }
    if video {
        steps.push(RequestedStep {
            kind: Kind::Video,
            title: if image {
                "Animate hero"
            } else {
                "Generate video"
            }
            .into(),
            animated_image: image,
        });
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_builds_the_expected_primitives() {
        let steps = local_steps("Write a caption, create a hero image, then animate the hero.");
        assert_eq!(
            steps.iter().map(|step| step.kind).collect::<Vec<_>>(),
            [Kind::Text, Kind::Image, Kind::Video]
        );
        assert!(steps[2].animated_image);
    }
}
