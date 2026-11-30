use std::collections::{BTreeMap, BTreeSet};

use db_queries::{
    gateway_requests::RequestScope,
    gateway_routing_policies::current_for_projects,
    workflows::GenerationDependency,
};
use ids::AccountId;
use serde::Serialize;

use super::{graph::Kind, planner};
use crate::gateway_demo::{
    availability::RouteAvailability,
    capabilities::{OperationKind, OutputOptions},
    catalog::{public_model_id, Adapter, Catalog, Offer, Pricing},
    chat_input::input_bound_from_message_lengths,
    quote::{QuoteInput, Workload},
    routing_policy::Policies,
};

#[derive(Default, Serialize)]
pub(in crate::gateway_demo) struct Report<'a> {
    pub checked_workflow_generation_references: i64,
    pub workflow_generation_blockers: Vec<Blocker<'a>>,
}

#[derive(Serialize)]
pub(in crate::gateway_demo) struct Blocker<'a> {
    model: &'a str,
    kind: &'a str,
    first_frame: bool,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    asset_roles: &'a [String],
    references: i64,
    reason: &'static str,
}

pub(in crate::gateway_demo) async fn check<'a>(
    conn: &mut sqlx::PgConnection,
    dependencies: &'a [GenerationDependency],
    catalog: &Catalog,
    binding_allowed: impl Fn(&Offer, &AccountId, &Policies, bool) -> bool,
) -> anyhow::Result<Report<'a>> {
    if dependencies.is_empty() {
        return Ok(Report::default());
    }
    let scopes: Vec<_> = dependencies
        .iter()
        .map(|dependency| (&dependency.account_id, &dependency.project_id))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut policy_by_project = BTreeMap::<_, BTreeMap<_, Policies>>::new();
    for item in current_for_projects(conn, &scopes).await? {
        policy_by_project
            .entry(item.account_id)
            .or_default()
            .entry(item.scope_project_id)
            .or_default()
            .set_current(item.row)
            .map_err(|_| anyhow::anyhow!("could not use saved workflow routing policies"))?;
    }
    let default_policy = Policies::default();
    let mut blocked = BTreeMap::new();
    for dependency in dependencies {
        let scope = RequestScope {
            account: &dependency.account_id,
            project: &dependency.project_id,
            client_ref: None,
        };
        let policies = policy_by_project
            .get(scope.account)
            .and_then(|projects| projects.get(scope.project))
            .unwrap_or(&default_policy);
        if !has_route(dependency, catalog, scope, policies, &binding_allowed) {
            let key = (
                dependency.model.as_str(),
                dependency.kind.as_str(),
                dependency.first_frame,
                dependency.asset_roles.as_slice(),
            );
            *blocked.entry(key).or_insert(0) += dependency.runs;
        }
    }
    let workflow_generation_blockers = blocked
        .into_iter()
        .map(|((model, kind, first_frame, asset_roles), references)| Blocker {
            model,
            kind,
            first_frame,
            asset_roles,
            references,
            reason: "generation_route_unavailable",
        })
        .collect();
    Ok(Report {
        checked_workflow_generation_references: dependencies.iter().map(|dependency| dependency.runs).sum(),
        workflow_generation_blockers,
    })
}

fn has_route(
    dependency: &GenerationDependency,
    catalog: &Catalog,
    scope: RequestScope<'_>,
    policies: &Policies,
    binding_allowed: &impl Fn(&Offer, &AccountId, &Policies, bool) -> bool,
) -> bool {
    let kind = match dependency.kind.as_str() {
        "text" => Kind::Text,
        "image" => Kind::Image,
        "video" => Kind::Video,
        "speech_synthesis" => Kind::SpeechSynthesis,
        "transcription" => Kind::Transcription,
        _ => return false,
    };
    let Ok(output) = dependency.output_options.clone().map(serde_json::from_value::<OutputOptions>).transpose()
        else { return false };
    let output = output.as_ref().filter(|output| !output.is_empty());
    let roles = planner::select_asset_roles(|name| dependency.asset_roles.iter().any(|value| value == name));
    let offers: Vec<_> = planner::available_offers(catalog, Some((policies, scope)))
        .filter(|offer| {
            public_model_id(&offer.model) == dependency.model && planner::offer_kind(offer) == Some(kind)
                && planner::media_roles_supported(offer, &roles)
                && (!dependency.transcribes_speech_wav || planner::transcription_accepts_speech_wav(offer))
        })
        .collect();
    let fixture = offers.iter().all(|offer| offer.adapter == Adapter::Mock);
    let availability = RouteAvailability::default();
    offers.iter().enumerate().any(|(index, offer)| {
        let eligible = if offer.adapter == Adapter::Mock {
            output.is_none() && fixture && index == 0 && !dependency.frame_from_upload
                && (kind != Kind::Text || roles.is_empty())
        } else {
            binding_allowed(offer, scope.account, policies, dependency.first_frame)
        };
        if !eligible {
            return false;
        }
        let workloads = if output.is_some() {
            let duration = dependency.duration_seconds.and_then(|duration| u16::try_from(duration).ok());
            planner::preview_workloads(&offer.pricing, dependency.aspect_ratio.as_deref(), duration, dependency.resolution.as_deref())
        } else {
            smallest_workload(dependency, &offer.pricing).into_iter().collect()
        };
        let operation = if offer.adapter == Adapter::Mock {
            None
        } else {
            planner::preview_operation(offer, kind, &roles, dependency.transcribes_speech_wav, output)
        };
        workloads.into_iter().any(|workload| {
            let input = QuoteInput {
                model: dependency.model.clone(),
                workload,
                provider: None,
                preferred_providers: None,
                fallback_offer_ids: Vec::new(),
                offer_thresholds: None,
                max_total_usd_nanos: Some(dependency.max_usd_nanos),
                min_quality: None,
                min_usage_accounts: None,
                data_requirements: None,
                operation: operation.clone(),
            };
            let eligible = |candidate: &Offer| candidate.id == offer.id;
            let quote = if dependency.first_frame && offer.adapter != Adapter::Mock {
                catalog.scoped_workflow_frame_quote(input, scope, policies, &availability, eligible)
            } else {
                catalog.scoped_media_quote(input, scope, policies, &availability, eligible)
            };
            quote.is_ok_and(|quote| quote.selected_offer_id.is_some())
        })
    })
}

fn smallest_workload(dependency: &GenerationDependency, pricing: &Pricing) -> Option<Workload> {
    let ratio = |ratios: &[String]| dependency.aspect_ratio.clone().or_else(|| ratios.first().cloned());
    match pricing {
        Pricing::Text { .. } => {
            let prompt = usize::try_from(dependency.prompt_bytes?).ok()?;
            let system = dependency.system_bytes.and_then(|value| usize::try_from(value).ok());
            Some(Workload::Text {
                max_input_tokens: if dependency.asset_roles.is_empty() {
                    input_bound_from_message_lengths(std::iter::once(prompt).chain(system))?
                } else {
                    u32::try_from(prompt + system.unwrap_or(0) + if system.is_some() { 16 } else { 8 }).ok()?
                },
                max_output_tokens: u32::try_from(dependency.max_output_tokens.unwrap_or(1)).ok()?,
            })
        }
        Pricing::Image { aspect_ratios, .. } => Some(Workload::Image {
            count: 1,
            aspect_ratio: ratio(aspect_ratios)?,
            max_relative_error_bps: None,
        }),
        Pricing::Video {
            durations_seconds,
            aspect_ratios,
            resolution,
            ..
        } => Some(Workload::Video {
            duration_seconds: match dependency.duration_seconds {
                Some(value) => u16::try_from(value).ok()?,
                None => *durations_seconds.iter().min()?,
            },
            aspect_ratio: ratio(aspect_ratios)?,
            resolution: dependency.resolution.clone().unwrap_or_else(|| resolution.clone()),
            max_relative_error_bps: None,
        }),
        Pricing::Inference { operation: OperationKind::SpeechSynthesis, .. } => Some(Workload::Inference {
            operation: OperationKind::SpeechSynthesis,
            units: u32::try_from(dependency.speech_characters?).ok()?,
            results: None, dimensions: None,
        }),
        Pricing::Inference { operation: OperationKind::Transcription, .. } => Some(Workload::Inference {
            operation: OperationKind::Transcription,
            units: 1,
            results: None, dimensions: None,
        }),
        _ => None,
    }
}
