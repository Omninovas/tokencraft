mod audio_format;
pub(super) mod binding_check;
pub(super) mod preflight;
pub(crate) mod completion;
pub(super) mod connector;
mod mesh_format;
pub(super) mod local_chat;
pub(super) mod rollout;
mod chat_transport;
mod fallback;
mod payloads;
mod queue;
pub(super) mod video;
mod worker;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{ensure, Context};
use db_queries::gateway_requests::{
    self,
    queued_runs::{self, ClaimedQueuePoll},
    ClaimedProviderRun, DispatchAuthorization, RequestScope, RunOutcome, UpstreamObservation,
};
use reqwest::Url;
use serde::Deserialize;
use tokio::sync::Semaphore;
use super::artifact_storage::ArtifactStorage;
use super::artifacts;
use super::catalog::{digest, Adapter, Catalog, Offer};
use super::catalog_refresh::CatalogStore;
use super::chat_input::ChatInput;
use super::data_handling::{DataHandling, DataRequirements};
use super::routing_policy::Policies;
use connector::{Connectors, FetchError};
pub(super) use connector::Connector as QueueConnector;
use queue::{Observation, Submission};
use chat_transport::{ChatCall, ChatDispatch, StreamSink};
pub(super) use chat_transport::{stream_chunk_purpose, ChatClient, SubmitOutcome};
pub(super) use fallback::approved_targets;
pub(super) use payloads::{DispatchInputKind, MAX_ENCRYPTED_RESULT_BYTES};
use payloads::{ContentEncryption, Payloads, ResultEncodingError};

pub struct ProviderRuntime {
    pub payloads: Payloads,
    completion_tokens: completion::CompletionTokens,
    pub(super) artifact_storage: Option<Arc<ArtifactStorage>>,
    pub(super) content_archive: Option<Arc<super::content_history::Store>>,
    pub(super) vault: Option<super::provider_credentials::Vault>,
    pub(super) managed_credits_enabled: bool,
    local_chat: ChatBindings,
    connectors: Connectors,
    pub(super) streams: Arc<Semaphore>,
    pub(super) stream_batch_reads: Arc<Semaphore>,
    pub(super) buffered_chat_reads: Arc<Semaphore>,
    pub(super) stream_detach_writes: Semaphore,
}

struct Binding<T> {
    digest: String,
    client: T,
    consumer_byok: Option<super::consumer_funding::Integration>,
}

type ChatBindings = BTreeMap<String, Binding<ChatClient>>;

impl ProviderRuntime {
    pub(super) fn load(catalog: &Catalog, session_secret: &str, managed_credits_enabled: bool) -> anyhow::Result<Option<Self>> {
        let (local_chat, connectors) = load_bindings(catalog)?;
        if local_chat.is_empty() && connectors.is_empty() { return Ok(None); }
        let root = std::env::var("TOKENCRAFT_DEMO_PAYLOAD_KEY")
            .context("set TOKENCRAFT_DEMO_PAYLOAD_KEY to a persistent 32-byte hex key")?;
        let mut payload_key = [0; 32];
        hex::decode_to_slice(root, &mut payload_key).map_err(|_| {
            anyhow::anyhow!("TOKENCRAFT_DEMO_PAYLOAD_KEY must be a 32-byte hex key")
        })?;
        let content = ContentEncryption::load(&payload_key, session_secret)?;
        let tenant_keys = connectors.has_tenant_keys() || local_chat.values().any(|binding| binding.client.requires_tenant_key());
        let vault = tenant_keys
            .then(|| super::provider_credentials::Vault::load(std::iter::once(&payload_key).chain(content.roots())))
            .transpose()?;
        Ok(Some(Self {
            payloads: Payloads::new(&payload_key, &content),
            completion_tokens: completion::CompletionTokens::new(&payload_key),
            artifact_storage: ArtifactStorage::load()?.map(Arc::new),
            content_archive: super::content_history::Store::load()?.map(Arc::new),
            vault,
            managed_credits_enabled,
            local_chat,
            connectors,
            streams: Arc::new(Semaphore::new(MAX_SSE_READERS)),
            stream_batch_reads: Arc::new(Semaphore::new(super::read_capacity::MAX_CHAT_READS_PER_STYLE)),
            buffered_chat_reads: Arc::new(Semaphore::new(super::read_capacity::MAX_CHAT_READS_PER_STYLE)),
            stream_detach_writes: Semaphore::new(1),
        }))
    }

    pub(super) fn has_chat_binding(&self, name: &str) -> bool {
        self.local_chat.contains_key(name)
    }

    pub(super) fn is_loopback_connector(&self, name: &str) -> bool {
        self.connectors.is_loopback_binding(name)
    }

    pub(super) fn compute_stacks(&self) -> impl Iterator<Item = &local_chat::compute::ComputeStack> {
        self.local_chat.values().filter_map(|binding| binding.client.compute_stack())
    }

    pub(super) fn compute_stack(&self, name: &str) -> Option<&local_chat::compute::ComputeStack> {
        self.local_chat.get(name)?.client.compute_stack()
    }

    pub(super) fn has_compute_route(
        &self,
        offer: &Offer,
        account: &ids::AccountId,
        policies: &Policies,
    ) -> bool {
        self.chat_offer(offer).and_then(|(client, _)| client.compute_stack()).is_none_or(|stack| {
            stack.has_target(account, super::compute_providers::order(policies, &stack.name))
        })
    }

    pub(super) fn chat_offer(&self, offer: &Offer) -> Option<(&ChatClient, &str)> {
        let binding = match offer.adapter {
            Adapter::OpenAiCompatibleChat => self.local_chat.get(offer.local_binding.as_deref()?),
            _ => None,
        }?;
        Some((&binding.client, &binding.digest))
    }

    pub(super) fn tenant_binding(&self, name: &str) -> Option<(Adapter, &str)> {
        self.local_chat.get(name).filter(|binding| binding.client.requires_tenant_key())
            .map(|binding| (Adapter::OpenAiCompatibleChat, binding.digest.as_str()))
            .or_else(|| self.connectors.for_offer(name).filter(|binding| binding.tenant_keys)
                .map(|binding| (Adapter::ConnectorQueue, binding.digest.as_str())))
    }

    async fn pinned_credential(
        &self, pool: &db::PgPool, request: &str, binding: &str, version: Option<i32>,
    ) -> sqlx::Result<Option<reqwest::header::HeaderValue>> {
        match (&self.vault, version) {
            (Some(vault), Some(_)) => vault.pinned(pool, request, binding).await,
            _ => Ok(None),
        }
    }

    pub(super) fn pin_catalog(&self, catalog: &mut Catalog) -> anyhow::Result<()> {
        pin_catalog(catalog, &self.local_chat, &self.connectors)
    }

    pub(super) fn accepts_workflow_frame(&self, offer: &Offer) -> bool {
        self.queue_offer_binding(offer)
            .and_then(|binding| self.connectors.by_digest(binding))
            .is_some_and(|connector| connector.accepts_workflow_frames)
    }

    pub(super) fn accepts_image_edit(&self, offer: &Offer) -> bool {
        offer.image_edit && self.queue_offer_binding(offer)
            .and_then(|binding| self.connectors.by_digest(binding))
            .is_some_and(|connector| connector.accepts_image_edits)
    }

    pub(super) fn billing_connector(&self, digest: &str) -> Option<&QueueConnector> {
        self.connectors.by_digest(digest).filter(|connector| !connector.tenant_keys && connector.billing_evidence.enabled())
    }

    pub(super) fn managed_offer_billing_binding<'a>(&'a self, offer: &Offer) -> Option<&'a str> {
        match offer.adapter {
            Adapter::ConnectorQueue => self.managed_queue_binding(offer.local_binding.as_deref()?)
                .map(|binding| binding.digest.as_str()),
            Adapter::OpenAiCompatibleChat => self.chat_offer(offer)
                .filter(|(client, _)| !client.requires_tenant_key())
                .map(|(_, digest)| digest),
            _ => None,
        }
    }

    pub(super) fn managed_queue_binding(&self, name: &str) -> Option<&QueueConnector> {
        self.connectors.for_offer(name).filter(|binding| !binding.tenant_keys)
    }

    pub(super) fn queue_offer_binding(&self, offer: &Offer) -> Option<&str> {
        match offer.adapter {
            Adapter::ConnectorQueue => self.connectors
                .for_offer(offer.local_binding.as_deref()?).map(|binding| binding.digest.as_str()),
            _ => None,
        }
    }

    pub(super) fn connector_binding_names(&self) -> impl Iterator<Item = &str> {
        self.connectors.binding_names()
    }

}

fn load_bindings(catalog: &Catalog) -> anyhow::Result<(ChatBindings, Connectors)> {
    let chat = local_chat::load(catalog)?;
    let queue = Connectors::load(catalog)?;
    ensure!(
        !chat.iter().any(|(name, binding)| binding.client.requires_tenant_key()
            && queue.for_offer(name).is_some_and(|connector| connector.tenant_keys)),
        "tenant chat and media bindings must use distinct names"
    );
    Ok((chat, queue))
}

pub(super) fn pin_configured_catalog(
    catalog: &mut Catalog,
    candidate: Option<&mut Catalog>,
) -> anyhow::Result<()> {
    let (local_chat, connectors) = load_bindings(catalog)?;
    pin_catalog(catalog, &local_chat, &connectors)?;
    if let Some(candidate) = candidate {
        pin_catalog(candidate, &local_chat, &connectors)?;
    }
    Ok(())
}

fn pin_catalog(
    catalog: &mut Catalog,
    local_chat: &ChatBindings,
    connectors: &Connectors,
) -> anyhow::Result<()> {
    let consumer_chat = local_chat.iter().filter_map(|(name, binding)| {
        Some((name.as_str(), Adapter::OpenAiCompatibleChat, binding.consumer_byok.as_ref()?))
    });
    let consumer_queue = connectors.binding_names().filter_map(|name| {
        Some((name, Adapter::ConnectorQueue, connectors.for_offer(name)?.consumer_byok.as_ref()?))
    });
    super::consumer_funding::configure_connections(catalog, consumer_chat.chain(consumer_queue),
        |name| connectors.for_offer(name).map(|binding| binding.tenant_keys))?;
    for offer in &catalog.offers {
        if offer.capabilities.iter().any(|capability| capability.kind == super::capabilities::OperationKind::ImageToVideo) {
            ensure!(offer.local_binding.as_deref().and_then(|binding| connectors.for_offer(binding))
                .is_some_and(|binding| binding.accepts_workflow_frames),
                "offer {} requires a queue binding that accepts a first frame", offer.id);
        }
        if offer.image_edit {
            ensure!(offer.local_binding.as_deref().and_then(|binding| connectors.for_offer(binding))
                .is_some_and(|binding| binding.accepts_image_edits),
                "offer {} requires a queue binding that accepts image edits", offer.id);
        }
        if offer.adapter.supports_chat() {
            let binding = offer.local_binding.as_ref().and_then(|name| local_chat.get(name));
            let regions = offer.data_handling.as_ref().and_then(|policy| policy.processing_regions.as_deref());
            if let (Some(binding), Some(regions)) = (binding, regions) {
                ensure!(binding.client.covers_compute_regions(regions),
                    "processing_regions omit a configured compute target for offer {}", offer.id);
            }
        }
    }
    let digests: Vec<_> = local_chat.iter()
            .filter(|(name, _)| catalog.offers.iter().any(|offer|
                offer.adapter == Adapter::OpenAiCompatibleChat
                    && offer.local_binding.as_ref() == Some(*name)))
            .map(|(_, binding)| binding.digest.as_str())
        .chain(connectors.active_digests()).collect();
    if !digests.is_empty() {
        let encoded = if catalog.provider_connections.is_empty() {
            serde_json::to_vec(&(&catalog.revision, digests))?
        } else {
            serde_json::to_vec(&(&catalog.revision, digests, &catalog.provider_connections))?
        };
        catalog.revision = format!("demo_{}", digest(encoded));
    }
    Ok(())
}

pub(super) fn fixture_endpoint(raw: &str, path: &str) -> anyhow::Result<Url> {
    let endpoint = Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid provider fixture URL"))?;
    ensure!(
        (raw.starts_with("http://127.0.0.1:") || raw.starts_with("http://[::1]:"))
            && endpoint.scheme() == "http"
            && matches!(endpoint.host_str(), Some("127.0.0.1" | "[::1]"))
            && endpoint.port().is_some_and(|port| port > 0)
            && endpoint.path() == path
            && endpoint.username().is_empty()
            && endpoint.password().is_none()
            && endpoint.query().is_none()
            && endpoint.fragment().is_none(),
        "provider fixtures require the exact endpoint on a literal loopback IP and port"
    );
    Ok(endpoint)
}

pub(super) const MAX_SSE_READERS: usize = 32;
pub(super) const MAX_PROVIDER_TASKS: usize = 4;

impl ProviderRuntime {
    pub(super) fn local_binding_digests(&self) -> impl Iterator<Item = &str> {
        self.local_chat.values().map(|binding| binding.digest.as_str())
    }

    pub(super) fn connector_binding_digests(&self) -> impl Iterator<Item = &str> {
        self.connectors.active_digests()
    }

    pub(super) fn poll_binding_digests(&self) -> impl Iterator<Item = &str> {
        self.connectors.digests()
    }

    pub(super) fn lookup_binding_digests(&self) -> impl Iterator<Item = &str> {
        self.connectors.recovery_digests()
    }
}

pub(super) fn spawn(
    pool: db::PgPool,
    runtime: Arc<ProviderRuntime>,
    catalog: Arc<CatalogStore>,
    readiness: Arc<super::readiness::Readiness>,
) {
    if runtime.vault.is_some() {
        let pool = pool.clone();
        let readiness = Arc::clone(&readiness);
        readiness.tasks().spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(30));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while readiness.work_tick(&mut timer).await {
                if let Err(error) = db_queries::gateway_provider_credentials::clear_retired(&pool).await {
                    log_database_error(&error);
                }
            }
        });
    }
    readiness.tasks().spawn(worker::run(pool, runtime, catalog, readiness));
}

async fn dispatch(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    catalog: &Catalog,
    run: ClaimedProviderRun,
) -> sqlx::Result<()> {
    let scope = RequestScope {
        account: &run.account_id,
        project: &run.project_id,
        client_ref: None,
    };
    let binding = match run.adapter.as_str() {
        "connector_queue" => runtime.connectors.name_by_digest(&run.binding_digest),
        "openai_compatible_chat" => runtime.local_chat.iter()
            .find(|(_, entry)| entry.digest == run.binding_digest).map(|(name, _)| name.as_str()),
        _ => None,
    };
    let connection = super::provider_access::connection_id(&run.provider, &run.adapter, binding);
    let active_offer = catalog.offers.iter().find(|offer| {
        offer.id == run.offer_id && offer.adapter.as_str() == run.adapter
            && offer.connection_id() == connection
    });
    let (Ok(provider), Ok(policies)) = (run.provider.parse(), Policies::load(pool, scope).await) else {
        tracing::warn!("provider dispatch policy could not be verified");
        return reject_dispatch(pool, &run, "provider_policy_unavailable").await;
    };
    use fallback::ActiveOfferEstimate;
    let alternate_estimated_usd_nanos = match fallback::active_offer_estimate(pool, runtime, catalog, &run, &policies).await {
        Ok(ActiveOfferEstimate::Primary) => None,
        Ok(ActiveOfferEstimate::ApprovedAlternate(estimate)) => Some(estimate),
        _ => return reject_dispatch(pool, &run, "provider_fallback_offer_unavailable").await,
    };
    let rejection = if active_offer.is_some_and(|offer| !runtime.has_compute_route(offer, &run.account_id, &policies)) {
        Some("compute_targets_excluded")
    } else if active_offer.is_none() || !policies.allows_provider(&provider)
        || !policies.allows_connection(catalog, &connection, scope)
    {
        Some("provider_blocked_by_policy")
    } else {
        let admitted = run.data_requirements.as_ref().map(DataRequirements::deserialize).transpose();
        match admitted {
            Ok(admitted) => {
                let rules = policies.data_requirements(admitted.as_ref());
                (!rules.is_empty() && rules.mismatch(offer_data(runtime, catalog, &run)).is_some())
                    .then_some("provider_data_handling_blocked")
            }
            Err(_) => Some("provider_policy_unavailable"),
        }
    };
    if let Some(reason) = rejection {
        return reject_dispatch(pool, &run, reason).await;
    }
    let authorization = DispatchAuthorization {
        organization: policies.organization.revision,
        project: policies.project.revision,
        alternate_estimated_usd_nanos,
    };
    if run.adapter == "connector_queue" {
        return submit_connector(pool, runtime, catalog, run, authorization).await;
    }
    execute(pool, runtime, catalog, run, authorization).await
}

async fn reject_dispatch(pool: &db::PgPool, run: &ClaimedProviderRun, reason: &str) -> sqlx::Result<()> {
    gateway_requests::finish_provider_run(
        pool, &run.request_id, run.lease, RunOutcome::Rejected(reason), Default::default(),
    ).await
}

fn offer_data<'a>(
    runtime: &ProviderRuntime,
    catalog: &'a Catalog,
    run: &ClaimedProviderRun,
) -> Option<&'a DataHandling> {
    let offer = catalog.offers.iter().find(|offer| offer.id == run.offer_id)?;
    if offer.provider.as_str() != run.provider
        || offer.adapter.as_str() != run.adapter
        || offer.upstream_model.as_deref() != Some(run.upstream_model.as_str())
    {
        return None;
    }
    let binding = runtime.queue_offer_binding(offer)
        .or_else(|| runtime.chat_offer(offer).map(|(_, digest)| digest));
    if binding != Some(run.binding_digest.as_str()) {
        return None;
    }
    offer.data_handling.as_ref()
}

async fn execute(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    catalog: &Catalog,
    run: ClaimedProviderRun,
    authorization: DispatchAuthorization,
) -> sqlx::Result<()> {
    let id = run.request_id.as_str();
    let binding = runtime.local_chat.values().find(|entry| entry.digest == run.binding_digest);
    let outcome = match binding {
        Some(binding) => match runtime
            .payloads
            .open_dispatch(pool, &run, DispatchInputKind::Chat).await?
            .and_then(|bytes| serde_json::from_slice::<ChatInput>(&bytes).ok())
        {
            Some(input) => match submit_chat(pool, runtime, binding, &run, authorization, input).await? {
                Some(outcome) => outcome,
                None => return Ok(()),
            },
            None => SubmitOutcome::Rejected("provider_input_unavailable"),
        },
        None => SubmitOutcome::Rejected("provider_binding_unavailable"),
    };
    match outcome {
        SubmitOutcome::Completed(completion) => {
            let payload = runtime.payloads.seal_result(id, &completion.result);
            let observation = chat_observation(&completion);
            let outcome = match payload.as_deref() {
                Ok(payload) => RunOutcome::Completed {
                    payload,
                    outputs: 1,
                    artifacts: &[],
                },
                Err(ResultEncodingError::TooLarge) => RunOutcome::Uncertain("provider_response_too_large"),
                Err(ResultEncodingError::Unavailable) => RunOutcome::Uncertain("provider_result_unavailable"),
            };
            gateway_requests::finish_provider_run(pool, id, run.lease, outcome, observation).await
        }
        SubmitOutcome::InvalidCompletion(completion) => {
            // The provider completed and can report usage, so this must not trigger fallback.
            gateway_requests::finish_provider_run(
                pool, id, run.lease, RunOutcome::InvalidCompletion("provider_required_tool_missing"),
                chat_observation(&completion),
            ).await
        }
        SubmitOutcome::Rejected(reason) => {
            if fallback::offer_rejected(pool, runtime, catalog, &run, reason).await {
                return Ok(());
            }
            gateway_requests::finish_provider_run(
                pool,
                id,
                run.lease,
                RunOutcome::Rejected(reason),
                Default::default(),
            )
            .await
        }
        SubmitOutcome::Uncertain(reason) => {
            gateway_requests::finish_provider_run(
                pool,
                id,
                run.lease,
                RunOutcome::Uncertain(reason),
                Default::default(),
            )
            .await
        }
        SubmitOutcome::Interrupted(completion) => {
            let partial_usage = completion.input_tokens.is_some()
                || completion.output_tokens.is_some()
                || completion.cost_usd_nanos.is_some();
            gateway_requests::finish_provider_run(
                pool,
                id,
                run.lease,
                RunOutcome::Uncertain("provider_stream_interrupted"),
                UpstreamObservation {
                    finish_reason: None,
                    partial_usage,
                    ..chat_observation(&completion)
                },
            )
            .await
        }
    }
}

fn chat_observation(completion: &chat_transport::Completion) -> UpstreamObservation<'_> {
    UpstreamObservation {
        handle: Some(&completion.handle),
        model: completion.model.as_deref(),
        provider: completion.provider.as_deref(),
        finish_reason: completion.result.finish_reason.as_deref(),
        input_tokens: completion.input_tokens,
        output_tokens: completion.output_tokens,
        reported_usd_nanos: completion.cost_usd_nanos,
        partial_usage: false,
    }
}

async fn submit_chat(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    binding: &Binding<ChatClient>,
    run: &ClaimedProviderRun,
    authorization: DispatchAuthorization,
    mut input: ChatInput,
) -> sqlx::Result<Option<SubmitOutcome>> {
    let missing = Some(SubmitOutcome::Rejected("provider_credential_unavailable"));
    if binding.client.requires_tenant_key() != run.credential_version.is_some() { return Ok(missing); }
    let tenant_key = runtime.pinned_credential(pool, &run.request_id, &run.binding_digest, run.credential_version).await?;
    if binding.client.requires_tenant_key() && tenant_key.is_none() { return Ok(missing); }
    if !gateway_requests::begin_provider_submission(pool, run, authorization).await? {
        return Ok(None);
    }
    input.group_tool_calls_for_dispatch();
    if input.stream {
        return binding
            .client
            .stream(
                &run.upstream_model,
                input,
                StreamSink {
                    pool,
                    request: &run.request_id,
                    trace_id: run.trace_id.as_deref(),
                    lease: run.lease,
                    payloads: &runtime.payloads,
                },
                tenant_key.as_ref(),
            )
            .await.map(Some);
    }
    Ok(Some(binding
        .client
        .submit_for_run(ChatCall {
            model: &run.upstream_model,
            input: &input,
            stream: false,
            tenant_key: tenant_key.as_ref(),
            dispatch: Some(ChatDispatch {
                pool: Some(pool),
                request_id: &run.request_id,
                trace_id: run.trace_id.as_deref(),
                lease: run.lease,
            }),
        })
        .await))
}

async fn submit_connector(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    catalog: &Catalog,
    run: ClaimedProviderRun,
    authorization: DispatchAuthorization,
) -> sqlx::Result<()> {
    let id = run.request_id.as_str();
    let submitted = match runtime.connectors.by_digest(&run.binding_digest) {
        Some(connector) => match connector::open_input(pool, &runtime.payloads, &run).await? {
            Some(input) => {
                let key = runtime.pinned_credential(pool, id, &run.binding_digest, run.credential_version).await?;
                if connector.tenant_keys != run.credential_version.is_some()
                    || (connector.tenant_keys && key.is_none())
                {
                    Submission::Rejected("provider_credential_unavailable")
                } else {
                    if !gateway_requests::begin_provider_submission(pool, &run, authorization).await? {
                        return Ok(());
                    }
                    connector.submit(&run, input, &runtime.completion_tokens, key.as_ref()).await
                }
            }
            None => Submission::Rejected("provider_input_unavailable"),
        },
        None => Submission::Rejected("provider_binding_unavailable"),
    };
    record_queue_submission(pool, runtime, catalog, &run, submitted).await
}

async fn record_queue_submission(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    catalog: &Catalog,
    run: &ClaimedProviderRun,
    submitted: Submission,
) -> sqlx::Result<()> {
    let id = run.request_id.as_str();
    let outcome = match submitted {
        Submission::Accepted(handle) => {
            match queued_runs::acknowledge_queue(pool, id, run.lease, &handle, &run.adapter).await {
                Err(error) if queued_runs::is_handle_conflict(&error) => {
                    tracing::warn!("connector returned a handle assigned to another request");
                    RunOutcome::Uncertain("connector_submission_unconfirmed")
                }
                result => return result,
            }
        }
        Submission::Unavailable(limit) => {
            return gateway_requests::record_queue_throttle(
                pool, run, limit.cooldown_ms, limit.retry_after_ms.map(|wait| wait.max(50)),
            ).await;
        }
        Submission::Rejected(reason) => {
            if fallback::offer_rejected(pool, runtime, catalog, run, reason).await {
                return Ok(());
            }
            RunOutcome::Rejected(reason)
        }
        Submission::Uncertain(reason) => RunOutcome::Uncertain(reason),
    };
    gateway_requests::finish_provider_run(pool, id, run.lease, outcome, Default::default()).await
}

async fn observe_queue(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    mut task: ClaimedQueuePoll,
) -> sqlx::Result<()> {
    use queued_runs::PollRetry;

    let id = task.request_id.as_str();
    let Some(connector) = runtime.connectors.by_digest(&task.binding_digest) else {
        return gateway_requests::finish_provider_run(
            pool,
            id,
            task.lease,
            RunOutcome::Uncertain("provider_binding_unavailable"),
            Default::default(),
        )
        .await;
    };
    let fresh_key = || {
        runtime.pinned_credential(pool, id, &task.binding_digest, task.credential_version)
    };
    let status = {
        let key = fresh_key().await?;
        if connector.tenant_keys != task.credential_version.is_some()
            || (connector.tenant_keys && key.is_none())
        {
            return gateway_requests::finish_provider_run(
                pool,
                id,
                task.lease,
                RunOutcome::Uncertain("provider_credential_unavailable"),
                Default::default(),
            )
            .await;
        }
        if task.charge_recorded {
            Observation::Ready(None)
        } else {
            // Ask for a charge until the first valid one has been stored.
            connector.poll(pool, &task, key.as_ref()).await?
        }
    };
    // An already-authorized poll may finish during revocation. Each later
    // artifact call obtains the pinned key again.
    let result = fetch_observed_result(pool, &task, status, connector.fetch(&task, &fresh_key)).await?;
    let observation = UpstreamObservation {
        model: Some(&task.upstream_model),
        provider: None,
        ..Default::default()
    };
    match result {
        Observation::StillRunning(state) => {
            queued_runs::defer_queue_poll(pool, &task, PollRetry::State(state)).await
        }
        Observation::Retry => queued_runs::defer_queue_poll(pool, &task, PollRetry::Retry).await,
        Observation::RetryAfter(delay) => {
            queued_runs::defer_queue_poll(pool, &task, PollRetry::RetryAfter(delay)).await
        }
        Observation::Rejected(reason) => {
            gateway_requests::finish_provider_run(
                pool,
                id,
                task.lease,
                RunOutcome::Rejected(reason),
                observation,
            )
            .await
        }
        Observation::Uncertain(reason) => {
            gateway_requests::finish_provider_run(
                pool, id, task.lease, RunOutcome::Uncertain(reason), observation,
            ).await
        }
        Observation::Ready(media) => {
            let Ok(request) = id.parse() else {
                return queued_runs::defer_queue_poll(pool, &task, PollRetry::State("completed")).await;
            };
            let prepare = artifacts::prepare(
                pool, runtime.artifact_storage.as_deref(), &runtime.payloads.media, &request, media,
            );
            tokio::pin!(prepare);
            let staged = if runtime.artifact_storage.as_ref().is_some_and(|store| store.backend() == "s3") {
                // Keep the short recovery lease while network publication makes progress.
                let mut renewals = tokio::time::interval(Duration::from_secs(8));
                renewals.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        biased;
                        _ = renewals.tick() => {
                            let Some(lease) = queued_runs::renew_publication(pool, id, task.lease).await? else {
                                return Ok(());
                            };
                            task.lease = lease;
                        }
                        result = &mut prepare => break result,
                    }
                }
            } else {
                prepare.await
            };
            let Some((manifest, media)) = staged else {
                return queued_runs::defer_queue_poll(pool, &task, PollRetry::State("completed")).await;
            };
            let payload = match runtime.payloads.seal_result(id, &manifest) {
                Ok(payload) => payload,
                Err(ResultEncodingError::Unavailable) =>
                    return queued_runs::defer_queue_poll(pool, &task, PollRetry::State("completed")).await,
                Err(ResultEncodingError::TooLarge) => return gateway_requests::finish_provider_run(
                    pool, id, task.lease, RunOutcome::Rejected("provider_artifact_invalid"), observation,
                ).await,
            };
            gateway_requests::finish_provider_run(
                pool,
                id,
                task.lease,
                RunOutcome::Completed {
                    payload: &payload,
                    outputs: task.expected_outputs,
                    artifacts: &media,
                },
                observation,
            )
            .await
        }
    }
}

async fn fetch_observed_result(
    pool: &db::PgPool,
    task: &ClaimedQueuePoll,
    status: Observation<Option<queued_runs::ProviderCharge>>,
    fetch: impl std::future::Future<Output = Result<artifacts::FetchedMedia, FetchError>> + Send,
) -> sqlx::Result<Observation<artifacts::FetchedMedia>> {
    let charge = match status {
        Observation::Ready(charge) => charge,
        Observation::RetryAfter(delay) => return Ok(Observation::RetryAfter(delay)),
        // The stored terminal observation for this handle allows another retrieval
        // even if the optional status read for a late charge fails.
        _ if task.result_observed => None,
        Observation::StillRunning(state) => return Ok(Observation::StillRunning(state)),
        Observation::Rejected(reason) => return Ok(Observation::Rejected(reason)),
        Observation::Uncertain(reason) => return Ok(Observation::Uncertain(reason)),
        Observation::Retry => return Ok(Observation::Retry),
    };
    if !queued_runs::record_result_observed(pool, task, charge.as_ref()).await? {
        return Ok(Observation::Retry);
    }
    Ok(match fetch.await {
        Ok(media) => Observation::Ready(media),
        Err(FetchError::Unavailable) => Observation::StillRunning("completed"),
        Err(FetchError::RetryAfter(delay)) => Observation::RetryAfter(delay),
        Err(FetchError::InvalidArtifact) => Observation::Rejected("provider_artifact_invalid"),
        Err(FetchError::Expired) => Observation::Uncertain("provider_artifact_expired"),
        Err(FetchError::CredentialUnavailable) =>
            Observation::Uncertain("provider_credential_unavailable"),
        Err(FetchError::Database(error)) => return Err(error),
    })
}

fn log_database_error(error: &sqlx::Error) {
    tracing::warn!(sqlstate = ?error.as_database_error().and_then(|error| error.code()), "provider worker database operation failed");
}
