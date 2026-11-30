use std::cmp::Ordering;
use std::collections::BTreeMap;

use db_queries::gateway_requests::{route_performance, RequestScope};
use serde::{Deserialize, Serialize};

use super::{
    access::Access,
    catalog::{digest, Catalog},
    providers::ProviderRuntime,
    quote::{Candidate, Quote, Reason, Workload},
    routing_policy::RouteRanking,
};
use crate::error::{ApiError, ApiResult};

const WINDOW_DAYS: i32 = 7;
const MINIMUM_SAMPLES: i64 = 20;
const MAXIMUM_SAMPLES: i64 = 100;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum LatencyBasis {
    ProviderSendToCompletion,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(super) struct OfferPerformance {
    pub samples: i64,
    pub succeeded: i64,
    pub unconfirmed: i64,
    pub median_ms: Option<i64>,
    /// The direct chat clock. Queued media uses downstream acceptance to completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_basis: Option<LatencyBasis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostEvidence>,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(super) struct CostEvidence {
    /// Comparable requests with a supplier settlement, including explicit zero amounts.
    pub settled: i64,
    /// Sum of the latest posted amounts in decimal nano-USD.
    pub settled_usd_nanos: Option<String>,
}

impl OfferPerformance {
    fn fully_settled(&self) -> bool {
        self.samples >= MINIMUM_SAMPLES
            && self
                .cost
                .as_ref()
                .is_some_and(|cost| cost.settled == self.samples)
    }

    fn cost_per_completion(&self) -> Option<(u128, u128)> {
        if self.succeeded <= 0 {
            return None;
        }
        let total = self
            .cost
            .as_ref()?
            .settled_usd_nanos
            .as_ref()?
            .parse()
            .ok()?;
        Some((total, self.succeeded as u128))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OfferThresholds {
    /// Minimum fraction of successful comparable submissions, in basis points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(maximum = 10000)]
    min_success_rate_bps: Option<u16>,
    /// Maximum observed median time to successful completion using the offer's latency basis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 1)]
    max_median_latency_ms: Option<u32>,
}

impl OfferThresholds {
    pub(super) fn validate(self) -> ApiResult<()> {
        if self.min_success_rate_bps.is_some_and(|floor| floor > 10_000)
            || self.max_median_latency_ms == Some(0)
            || (self.min_success_rate_bps.is_none() && self.max_median_latency_ms.is_none())
        {
            return Err(ApiError::BadRequest("supply a valid success-rate floor or median latency cap".into()));
        }
        Ok(())
    }

    fn exclusion(self, evidence: Option<&OfferPerformance>) -> Option<Reason> {
        let Some(evidence) = evidence.filter(|row| row.samples >= MINIMUM_SAMPLES) else {
            return Some(Reason::InsufficientOfferEvidence);
        };
        if self.min_success_rate_bps.is_some_and(|floor|
            evidence.succeeded * 10_000 < evidence.samples * i64::from(floor))
        {
            return Some(Reason::BelowOfferSuccessRate);
        }
        match (self.max_median_latency_ms, evidence.median_ms) {
            (Some(_), None) => Some(Reason::InsufficientOfferEvidence),
            (Some(cap), Some(median)) if median > i64::from(cap) => Some(Reason::AboveOfferMedianLatency),
            _ => None,
        }
    }
}

pub(super) fn require_evidence_access(can_read_requests: bool) -> ApiResult<()> {
    if !can_read_requests {
        return Err(ApiError::Forbidden("offer thresholds require requests:read".into()));
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(super) struct PerformanceWindow {
    pub window_days: i32,
    pub minimum_samples: i64,
    pub maximum_samples: i64,
    pub applied: bool,
}

/// Attach recent outcomes and apply the configured ranking to the highest-priority eligible group.
pub(super) async fn rank<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: RequestScope<'_>,
    catalog: &Catalog,
    providers: Option<&ProviderRuntime>,
    quote: Quote,
) -> ApiResult<Quote> {
    observe_and_rank(exec, scope, catalog, providers, quote, false).await
}

pub(super) async fn for_comparison<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: RequestScope<'_>,
    catalog: &Catalog,
    providers: Option<&ProviderRuntime>,
    quote: Quote,
    can_read_requests: bool,
) -> ApiResult<Quote> {
    observe_and_rank(exec, scope, catalog, providers, quote, can_read_requests).await
}

async fn observe_and_rank<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: RequestScope<'_>,
    catalog: &Catalog,
    providers: Option<&ProviderRuntime>,
    mut quote: Quote,
    compare_by_price: bool,
) -> ApiResult<Quote> {
    let strategy = quote
        .routing
        .as_ref()
        .and_then(|policy| policy.route_ranking.as_ref())
        .map(|setting| setting.value)
        .unwrap_or(RouteRanking::Price);
    let chat = matches!(quote.input.workload, Workload::Text { .. });
    let include_cost = !chat && strategy == RouteRanking::CostPerCompletion && quote.pinned_offer_id.is_none();
    let rank_outcomes = quote.pinned_offer_id.is_none()
        && (strategy == RouteRanking::RecentReliability || include_cost);
    let thresholds = quote.input.offer_thresholds;
    if quote.selected_offer_id.is_none() || (!rank_outcomes && !compare_by_price && thresholds.is_none()) {
        return Ok(quote);
    }
    // A price comparison only needs the displayed rows. Hard thresholds need every eligible candidate.
    let comparison: Vec<_> = quote.selected_candidate().into_iter().chain(quote.alternatives())
        .map(|candidate| candidate.offer_id.as_str()).collect();
    let targets: Vec<_> = quote
        .candidates
        .iter()
        .filter(|candidate| candidate.reason == Reason::Eligible
            && (rank_outcomes || thresholds.is_some() || comparison.contains(&candidate.offer_id.as_str())))
        .filter_map(|candidate| {
            let offer = catalog
                .offers
                .iter()
                .find(|offer| offer.id == candidate.offer_id)?;
            let runtime = providers?;
            let binding = if chat {
                runtime.chat_offer(offer).map(|(_, digest)| digest)
            } else {
                runtime.queue_offer_binding(offer)
            }?;
            Some(serde_json::json!({
                "id": candidate.offer_id,
                "provider": offer.provider,
                "binding_digest": binding,
                "upstream_model": offer.upstream_model,
                "applied_aspect_ratio": candidate.applied_aspect_ratio,
                "output_size": candidate.output_size,
                "applied_output": (!candidate.applied_output.is_empty()).then_some(&candidate.applied_output),
                "estimated_usd_nanos": candidate.estimated_usd_nanos,
            }))
        })
        .collect();
    if targets.is_empty() && thresholds.is_none() {
        return Ok(quote);
    }
    if !targets.is_empty() {
        let workload = serde_json::to_value(&quote.input.workload)
            .map_err(|_| ApiError::Internal("could not encode performance workload".into()))?;
        let operation = quote.input.operation.as_ref().map(|operation| {
            let mut cohort = serde_json::json!({ "kind": operation.kind, "features": operation.features });
            if chat {
                let mut roles = BTreeMap::new();
                for asset in &operation.assets {
                    *roles.entry(asset.kind).or_insert(0) += 1;
                }
                cohort["asset_roles"] = serde_json::json!(roles);
            }
            cohort
        });
        let targets = serde_json::Value::Array(targets);
        let observed = if chat {
            route_performance::recent_chat_outcomes(
                exec, scope, &workload, operation.as_ref(), &targets, WINDOW_DAYS, MAXIMUM_SAMPLES,
            ).await?
        } else {
            route_performance::recent_outcomes(
                exec, scope, &workload, operation.as_ref(), &targets, WINDOW_DAYS, MAXIMUM_SAMPLES, include_cost,
            ).await?
        };
        for row in observed {
            if let Some(candidate) = quote
                .candidates
                .iter_mut()
                .find(|candidate| candidate.offer_id == row.offer_id)
            {
                let enough_samples = row.samples >= MINIMUM_SAMPLES;
                candidate.performance = Some(OfferPerformance {
                    samples: row.samples,
                    succeeded: row.succeeded,
                    unconfirmed: row.unconfirmed,
                    median_ms: if rank_outcomes || enough_samples { row.median_ms } else { None },
                    latency_basis: chat.then_some(LatencyBasis::ProviderSendToCompletion),
                    cost: include_cost.then(|| CostEvidence {
                        settled: row.settled_samples,
                        settled_usd_nanos: row.settled_usd_nanos,
                    }),
                });
            }
        }
    }
    if let Some(thresholds) = thresholds {
        apply_thresholds(&mut quote, scope, thresholds)?;
    }

    let priority = quote
        .candidates
        .first()
        .and_then(|candidate| candidate.preference_rank);
    let group = quote
        .candidates
        .iter()
        .take_while(|candidate| {
            candidate.reason == Reason::Eligible && candidate.preference_rank == priority
                && (quote.input.fallback_offer_ids.is_empty()
                    || (!quote.input.fallback_offer_ids.contains(&candidate.offer_id)
                        && quote.selected_candidate().is_some_and(|primary| candidate.same_applied_output(primary))))
        })
        .count();
    let eligible_group = &mut quote.candidates[..group];
    let applied = rank_outcomes && group > 1
        && if include_cost {
            ready_for_cost_ranking(eligible_group)
        } else {
            eligible_group.iter().all(|candidate| {
                candidate
                    .performance
                    .as_ref()
                    .is_some_and(|evidence| evidence.samples >= MINIMUM_SAMPLES)
            })
        };
    if applied {
        let prior: Vec<_> = eligible_group.iter().map(|c| c.offer_id.clone()).collect();
        // Equal-success rows can only break a tie by latency when the whole group shares a clock.
        let basis = |candidate: &Candidate| candidate.performance.as_ref().and_then(|evidence| evidence.latency_basis);
        let compare_latency = eligible_group.iter().all(|candidate| basis(candidate) == basis(&eligible_group[0]));
        // Stable sorting keeps estimated price and offer ID as the final tie breakers.
        eligible_group.sort_by(|a, b| match (&a.performance, &b.performance) {
            (Some(left), Some(right)) if include_cost => {
                compare_cost(left, right).then_with(|| compare_performance(left, right, compare_latency))
            }
            (Some(left), Some(right)) => compare_performance(left, right, compare_latency),
            _ => Ordering::Equal,
        });
        let ranked: Vec<_> = eligible_group.iter().map(|c| c.offer_id.as_str()).collect();
        if ranked != prior {
            // Bind changes to route order, while allowing fresh measurements of an unchanged order.
            let identity = serde_json::to_vec(&(&quote.id, scope.client_ref, &ranked))
                .map_err(|_| ApiError::Internal("could not encode observed route order".into()))?;
            quote.id = format!("quo_{}", digest(identity));
        }
        quote.selected_offer_id = eligible_group.first().map(|c| c.offer_id.clone());
    }
    if thresholds.is_some() && !quote.input.fallback_offer_ids.is_empty()
        && quote.selected_candidate().is_some_and(|primary|
            !catalog.valid_fallbacks(primary, &quote.candidates, &quote.input))
    {
        quote.selected_offer_id = None;
    }
    quote.performance_window = Some(PerformanceWindow {
        window_days: WINDOW_DAYS,
        minimum_samples: MINIMUM_SAMPLES,
        maximum_samples: MAXIMUM_SAMPLES,
        applied,
    });
    Ok(quote)
}

fn apply_thresholds(quote: &mut Quote, scope: RequestScope<'_>, thresholds: OfferThresholds) -> ApiResult<()> {
    let mut excluded = Vec::new();
    for candidate in quote.candidates.iter_mut().filter(|candidate| candidate.reason == Reason::Eligible) {
        if let Some(reason) = thresholds.exclusion(candidate.performance.as_ref()) {
            candidate.reason = reason;
            excluded.push((candidate.offer_id.as_str(), reason));
        }
    }
    if excluded.is_empty() {
        return Ok(());
    }
    let identity = serde_json::to_vec(&(&quote.id, scope.client_ref, &excluded))
        .map_err(|_| ApiError::Internal("could not encode offer threshold decisions".into()))?;
    quote.id = format!("quo_{}", digest(identity));
    quote.candidates.sort_by_key(|candidate| (
        quote.pinned_offer_id.as_ref().is_some_and(|id| id != &candidate.offer_id),
        candidate.reason != Reason::Eligible,
    ));
    quote.selected_offer_id = quote.candidates.first()
        .filter(|candidate| candidate.reason == Reason::Eligible
            && !quote.input.fallback_offer_ids.contains(&candidate.offer_id))
        .map(|candidate| candidate.offer_id.clone());
    Ok(())
}

/// Historical measurements require the same permission as other request evidence.
pub(super) fn apply_visibility(access: &Access, quote: &mut Quote) {
    if !access.can_read_requests {
        for candidate in &mut quote.candidates {
            candidate.performance = None;
        }
        quote.performance_window = None;
    }
    quote.include_alternatives();
}

fn ready_for_cost_ranking(candidates: &[Candidate]) -> bool {
    let first = &candidates[0];
    candidates.iter().all(|candidate| {
        candidate.applied_aspect_ratio == first.applied_aspect_ratio
            && candidate.output_size == first.output_size
            && candidate.applied_output == first.applied_output
            && candidate
                .performance
                .as_ref()
                .is_some_and(OfferPerformance::fully_settled)
    }) && candidates.iter().any(|candidate| {
        candidate
            .performance
            .as_ref()
            .is_some_and(|evidence| evidence.succeeded > 0)
    })
}

fn compare_cost(left: &OfferPerformance, right: &OfferPerformance) -> Ordering {
    match (left.cost_per_completion(), right.cost_per_completion()) {
        // Compare exact fractions. Each total covers at most 100 nonnegative i64 amounts.
        (Some((left_total, left_successes)), Some((right_total, right_successes))) => {
            (left_total * right_successes).cmp(&(right_total * left_successes))
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare_performance(left: &OfferPerformance, right: &OfferPerformance, compare_latency: bool) -> Ordering {
    (right.succeeded * left.samples)
        .cmp(&(left.succeeded * right.samples))
        .then_with(|| {
            if compare_latency {
                left.median_ms.unwrap_or(i64::MAX).cmp(&right.median_ms.unwrap_or(i64::MAX))
            } else {
                Ordering::Equal
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_require_sufficient_samples_and_keep_exact_boundaries() {
        let thresholds = OfferThresholds {
            min_success_rate_bps: Some(9_500),
            max_median_latency_ms: Some(500),
        };
        let evidence = OfferPerformance {
            samples: 20, succeeded: 19, unconfirmed: 1, median_ms: Some(500), latency_basis: None, cost: None,
        };
        assert_eq!(thresholds.exclusion(None), Some(Reason::InsufficientOfferEvidence));
        assert_eq!(thresholds.exclusion(Some(&evidence)), None);
        assert_eq!(
            thresholds.exclusion(Some(&OfferPerformance { median_ms: Some(501), ..evidence.clone() })),
            Some(Reason::AboveOfferMedianLatency),
        );
        assert_eq!(
            thresholds.exclusion(Some(&OfferPerformance { succeeded: 18, ..evidence })),
            Some(Reason::BelowOfferSuccessRate),
        );
    }

    #[test]
    fn compares_completion_fraction_then_successful_latency() {
        let slow = OfferPerformance {
            samples: 40,
            succeeded: 30,
            unconfirmed: 5,
            median_ms: Some(1500),
            latency_basis: None,
            cost: None,
        };
        let fast = OfferPerformance {
            samples: 20,
            succeeded: 15,
            unconfirmed: 2,
            median_ms: Some(750),
            latency_basis: None,
            cost: None,
        };
        let less_reliable = OfferPerformance {
            succeeded: 14,
            median_ms: Some(250),
            ..fast.clone()
        };
        assert_eq!(compare_performance(&fast, &slow, true), Ordering::Less);
        assert_eq!(compare_performance(&slow, &less_reliable, true), Ordering::Less);
        assert_eq!(compare_performance(&fast, &fast, true), Ordering::Equal);
        let direct = OfferPerformance { latency_basis: Some(LatencyBasis::ProviderSendToCompletion), ..fast };
        assert_eq!(compare_performance(&direct, &slow, false), Ordering::Equal);
        assert_eq!(compare_performance(&direct, &less_reliable, false), Ordering::Less);
    }

    #[test]
    fn compares_exact_settled_costs_and_keeps_zero_cost_distinct_from_zero_success() {
        let cost = |total: &str, succeeded| OfferPerformance {
            samples: 20,
            succeeded,
            unconfirmed: 0,
            median_ms: None,
            latency_basis: None,
            cost: Some(CostEvidence {
                settled: 20,
                settled_usd_nanos: Some(total.into()),
            }),
        };
        let first = cost("9007199254740995", 3);
        let mut second = cost("9007199254740994", 3);
        let no_completions = cost("0", 0);
        let fully_credited = cost("0", 20);
        assert_eq!(compare_cost(&second, &first), Ordering::Less);
        assert_eq!(compare_cost(&second, &no_completions), Ordering::Less);
        assert_eq!(compare_cost(&fully_credited, &second), Ordering::Less);
        assert_eq!(
            compare_cost(&second, &cost("18014398509481988", 6)),
            Ordering::Equal
        );
        assert!(second.fully_settled());
        second.cost.as_mut().unwrap().settled = 19;
        assert!(!second.fully_settled());
    }
}
