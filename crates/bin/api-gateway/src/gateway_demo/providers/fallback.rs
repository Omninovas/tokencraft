use chrono::Utc;
use serde_json::{Map, Value};
use db_queries::{
    gateway_requests::{offer_fallback, ClaimedProviderRun, RequestScope},
    gateway_routing_policies,
};
use sqlx::Acquire;

use super::ProviderRuntime;
use crate::{
    error::{ApiError, ApiResult},
    gateway_demo::{
        availability::{AvailabilityInput, RouteAvailability},
        catalog::{digest, Catalog, Offer},
        quote::{Quote, QuoteTarget},
        request_capacity,
        route_performance,
        routing_policy::Policies,
    },
};

fn restore_admitted_inputs(recorded: &mut Quote, runtime: &ProviderRuntime, run: &ClaimedProviderRun) -> bool {
    let Some(operation) = recorded.input.operation.as_mut().filter(|operation| !operation.assets.is_empty()) else {
        return true;
    };
    let Some(inputs) = super::connector::verified_inputs(&runtime.payloads, run)
        .filter(|inputs| inputs.len() == operation.assets.len()) else { return false };
    operation.verified_inputs = inputs;
    true
}

fn binding_digest<'a>(runtime: &'a ProviderRuntime, offer: &Offer) -> Option<&'a str> {
    runtime.queue_offer_binding(offer).or_else(|| runtime.chat_offer(offer).map(|(_, digest)| digest))
}

fn target_fingerprint(runtime: &ProviderRuntime, offer: &Offer) -> Option<String> {
    let identity = ("approved_fallback_v1", offer.id.as_str(), offer.provider.as_str(), offer.adapter.as_str(),
        binding_digest(runtime, offer)?, offer.upstream_model.as_deref()?);
    serde_json::to_vec(&identity).ok().map(digest)
}

pub(in crate::gateway_demo) fn approved_targets(
    catalog: &Catalog,
    runtime: Option<&ProviderRuntime>,
    ids: &[String],
) -> ApiResult<Option<Value>> {
    if ids.is_empty() {
        return Ok(None);
    }
    let runtime = runtime.ok_or(ApiError::QuoteStale)?;
    let mut targets = Map::new();
    for id in ids {
        let fingerprint = catalog.offers.iter().find(|offer| &offer.id == id)
            .and_then(|offer| target_fingerprint(runtime, offer)).ok_or(ApiError::QuoteStale)?;
        targets.insert(id.clone(), Value::String(fingerprint));
    }
    Ok(Some(Value::Object(targets)))
}

fn matches_target(runtime: &ProviderRuntime, offer: &Offer, approved: &Value) -> bool {
    approved.get(&offer.id).and_then(Value::as_str).is_some_and(|expected| {
        target_fingerprint(runtime, offer).is_some_and(|actual| actual == expected)
    })
}

pub(super) async fn offer_rejected(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    catalog: &Catalog,
    run: &ClaimedProviderRun,
    reason: &str,
) -> bool {
    if !run.fallback_requested || !matches!(reason, "connector_rejected" | "provider_rate_limited") {
        return false;
    }
    match reschedule(pool, runtime, catalog, run, reason).await {
        Ok(changed) => changed,
        Err(_) => {
            tracing::warn!("approved offer fallback could not be verified");
            false
        }
    }
}

pub(super) enum ActiveOfferEstimate {
    Primary,
    ApprovedAlternate(i64),
    Unavailable,
}

/// Recheck the switched target, rates, and policy before authorizing its send.
pub(super) async fn active_offer_estimate(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    catalog: &Catalog,
    run: &ClaimedProviderRun,
    policies: &Policies,
) -> ApiResult<ActiveOfferEstimate> {
    if !run.fallback_requested {
        return Ok(ActiveOfferEstimate::Primary);
    }
    let Some(active) = offer_fallback::active_quote(pool, run).await? else { return Ok(ActiveOfferEstimate::Primary) };
    if !catalog.offers.iter().any(|offer| {
        offer.id == run.offer_id
            && offer.provider.as_str() == run.provider
            && offer.adapter.as_str() == run.adapter
            && offer.upstream_model.as_deref() == Some(run.upstream_model.as_str())
            && binding_digest(runtime, offer) == Some(run.binding_digest.as_str())
            && active.approved_fallback_targets.as_ref().is_none_or(|targets| matches_target(runtime, offer, targets))
    }) {
        return Ok(ActiveOfferEstimate::Unavailable);
    }
    let mut recorded: Quote = serde_json::from_value(active.quote)
        .map_err(|_| ApiError::Internal("could not decode active offer fallback".into()))?;
    if recorded.expires_at.is_none_or(|expires| expires <= Utc::now())
        || !restore_admitted_inputs(&mut recorded, runtime, run)
    {
        return Ok(ActiveOfferEstimate::Unavailable);
    }
    let Some(primary) = recorded.selected_candidate() else { return Ok(ActiveOfferEstimate::Unavailable) };
    let Some(approved) = recorded.candidates.iter().find(|candidate| candidate.offer_id == run.offer_id
        && recorded.input.fallback_offer_ids.contains(&candidate.offer_id)
        && candidate.comparable_to(primary)) else { return Ok(ActiveOfferEstimate::Unavailable) };
    let scope = RequestScope {
        account: &run.account_id,
        project: &run.project_id,
        client_ref: active.client_ref.as_deref(),
    };
    let mut input = recorded.input;
    input.fallback_offer_ids.clear();
    let availability = RouteAvailability::for_pool(pool, AvailabilityInput {
        scope, catalog, providers: Some(runtime), quote: &input, policies,
    }).await?;
    let current = match catalog.scoped_quote(input, scope, policies, &availability, QuoteTarget::Offer(&run.offer_id)) {
        Ok(quote) => quote,
        Err(ApiError::NotFound(_)) => return Ok(ActiveOfferEstimate::Unavailable),
        Err(error) => return Err(error),
    };
    let current = route_performance::rank(pool, scope, catalog, Some(runtime), current).await?;
    let estimate = current.selected_candidate()
        .filter(|candidate| candidate.same_applied_output(approved))
        .and_then(|candidate| candidate.estimated_usd_nanos)
        .filter(|estimate| approved.estimated_usd_nanos.is_some_and(|maximum| *estimate <= maximum));
    Ok(estimate.map_or(ActiveOfferEstimate::Unavailable, ActiveOfferEstimate::ApprovedAlternate))
}

async fn reschedule(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    catalog: &Catalog,
    run: &ClaimedProviderRun,
    reason: &str,
) -> ApiResult<bool> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    gateway_routing_policies::lock_for_admission(&mut *tx, &run.account_id).await?;
    let Some(state) = offer_fallback::lock_state(&mut tx, run).await? else { return Ok(false) };
    let mut recorded: Quote = serde_json::from_value(state.quote)
        .map_err(|_| ApiError::Internal("could not decode approved offer fallback".into()))?;
    if recorded.expires_at.is_none_or(|expires| expires <= Utc::now())
        || !restore_admitted_inputs(&mut recorded, runtime, run)
    {
        return Ok(false);
    }
    let Some(primary) = recorded.selected_candidate() else { return Ok(false) };
    let scope = RequestScope {
        account: &run.account_id,
        project: &run.project_id,
        client_ref: state.client_ref.as_deref(),
    };
    let policies = Policies::load(&mut *tx, scope).await?;
    let mut input = recorded.input.clone();
    input.fallback_offer_ids.clear();
    let availability = RouteAvailability::load(&mut tx, AvailabilityInput {
        scope, catalog, providers: Some(runtime), quote: &input, policies: &policies,
    }).await?;
    for id in &recorded.input.fallback_offer_ids {
        let Some(offer) = catalog.offers.iter().find(|offer| &offer.id == id
            && offer.adapter.as_str() == run.adapter
            && matches_target(runtime, offer, &state.approved_fallback_targets)) else { continue };
        let Some(binding) = binding_digest(runtime, offer) else { continue };
        if binding == run.binding_digest || state.previously_used_bindings.iter().any(|used| used == binding) {
            continue;
        }
        let Some(upstream_model) = offer.upstream_model.as_deref() else { continue };
        let Some(quoted) = recorded.candidates.iter().find(|candidate| &candidate.offer_id == id
            && candidate.comparable_to(primary)) else { continue };
        let current = match catalog.scoped_quote(input.clone(), scope, &policies, &availability, QuoteTarget::Offer(id)) {
            Ok(quote) => quote,
            Err(ApiError::NotFound(_)) => continue,
            Err(error) => return Err(error),
        };
        let current = route_performance::rank(&mut *tx, scope, catalog, Some(runtime), current).await?;
        let Some(candidate) = current.selected_candidate().filter(|candidate| candidate.comparable_to(primary)) else {
            continue;
        };
        let Some(estimate) = candidate.estimated_usd_nanos.filter(|estimate|
            quoted.estimated_usd_nanos.is_some_and(|maximum| *estimate <= maximum)) else { continue };
        let mut savepoint = tx.begin().await?;
        let changed = offer_fallback::reschedule(&mut savepoint, run, offer_fallback::NextOffer {
            offer_id: id, provider: offer.provider.as_str(), binding_digest: binding, upstream_model,
            estimated_usd_nanos: estimate, credential: availability.credential(id),
        }, reason).await?;
        if !changed {
            savepoint.rollback().await?;
            continue;
        }
        match request_capacity::enforce(&mut savepoint, scope, &policies, &offer.provider).await {
            Ok(()) => {
                savepoint.commit().await?;
                tx.commit().await?;
                return Ok(true);
            }
            Err(ApiError::ActiveRequestLimit { .. }) => savepoint.rollback().await?,
            Err(error) => return Err(error),
        }
    }
    tx.rollback().await?;
    Ok(false)
}
