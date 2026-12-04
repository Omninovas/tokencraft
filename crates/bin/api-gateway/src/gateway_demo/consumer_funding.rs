use std::{collections::{BTreeMap, BTreeSet}, sync::Arc};

use anyhow::ensure;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
};
use db_queries::{
    gateway_credits, gateway_provider_credentials as keys, gateway_requests::{read_snapshot, RequestScope},
};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

use super::{
    access::{self, Access, GatewayCaller, Permission, ScopeQuery},
    availability::{AvailabilityInput, RouteAvailability},
    catalog::{
        Adapter, Catalog, ModelQuote, Offer, Pricing, Provider, digest,
        public_model_id,
    },
    catalog_refresh::CatalogStore,
    chat_input::{Message, Role},
    handlers,
    projects::audit,
    provider_credentials::{self, CredentialQuery, SaveKey},
    providers::ProviderRuntime,
    quote::{Quote, QuoteInput, QuoteTarget, Workload},
    quote_seals::QuoteSeals,
    requests::{self, AcceptedRequest, AdmissionInput, QuoteSelection},
    routing_policy::Policies,
};
use crate::{
    error::{ApiError, ApiResult},
    middleware::{AuthContext, Caller},
    state::AppState,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Integration {
    name: String,
    key_help_url: String,
    /// Optional hosted mapping from a connected offer ID to a distinct managed offer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    managed_offers: BTreeMap<String, String>,
}

impl Integration {
    pub(super) fn validate(&self, tenant_keys: bool) -> anyhow::Result<()> {
        let url = reqwest::Url::parse(&self.key_help_url)?;
        ensure!(
            tenant_keys && url.scheme() == "https" && url.has_host()
                && url.username().is_empty() && url.password().is_none(),
            "consumer BYOK requires a tenant-key binding and an HTTPS key help URL"
        );
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= 64
                && !self.name.chars().any(char::is_control),
            "consumer BYOK requires a valid display name"
        );
        Ok(())
    }
}

#[derive(Clone, Serialize)]
pub(super) struct ProviderConnection {
    adapter: Adapter,
    integration: Integration,
}

impl ProviderConnection {
    fn offers<'a>(&'a self, catalog: &'a Catalog, binding: &'a str) -> impl Iterator<Item = &'a Offer> {
        catalog.offers.iter().filter(move |offer| {
            offer.adapter == self.adapter && offer.local_binding.as_deref() == Some(binding)
                && !offer.image_edit
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum FundingMode {
    ManagedCredits,
    ProviderAccount,
}

impl FundingMode {
    fn uses_provider_key(self) -> bool {
        matches!(self, Self::ProviderAccount)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(super) enum Funding {
    ManagedCredits {
        provider: Provider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<String>,
        provider_name: String,
        /// The amount eligible for a hosted wallet reservation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        managed_wallet_estimate_usd_nanos: Option<i64>,
    },
    ProviderAccount {
        provider: Provider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<String>,
        provider_name: String,
        tokencraft_credits_spent: u32,
    },
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<String>,
    mode: FundingMode,
}

pub(super) fn is_reserved_offer(catalog: &Catalog, offer: &Offer) -> bool {
    let connected = offer.local_binding.as_deref()
        .and_then(|binding| catalog.provider_connections.get(binding))
        .is_some_and(|connection| connection.adapter == offer.adapter);
    connected || catalog.provider_connections.values().any(|connection| {
        connection.integration.managed_offers.values().any(|id| *id == offer.id)
    })
}

pub(super) fn is_consumer_binding(catalog: &Catalog, binding: &str, adapter: &str) -> bool {
    catalog.provider_connections.get(binding).is_some_and(|entry| entry.adapter.as_str() == adapter)
}

pub(super) fn configure_connections<'a>(
    catalog: &mut Catalog,
    entries: impl Iterator<Item = (&'a str, Adapter, &'a Integration)>,
    queue_tenant_keys: impl Fn(&str) -> Option<bool>,
) -> anyhow::Result<()> {
    catalog.provider_connections = entries
        .map(|(binding, adapter, integration)| (binding.to_owned(), ProviderConnection {
            adapter, integration: integration.clone(),
        })).collect();
    let mut managed_ids = BTreeSet::new();
    for (binding, connection) in &catalog.provider_connections {
        let offers = connection.offers(catalog, binding).collect::<Vec<_>>();
        if let Some(first) = offers.first() {
            ensure!(offers.iter().all(|offer| offer.provider == first.provider),
                "a consumer BYOK binding must serve one provider ID");
        }
        for (connected, managed) in &connection.integration.managed_offers {
            let connected = offers.iter().find(|offer| &offer.id == connected)
                .ok_or_else(|| anyhow::anyhow!("managed pairing requires an offer on its BYOK binding"))?;
            let managed = catalog.offers.iter().find(|offer| &offer.id == managed)
                .ok_or_else(|| anyhow::anyhow!("managed pairing requires a configured offer"))?;
            ensure!(
                connected.adapter == Adapter::ConnectorQueue && managed.adapter == Adapter::ConnectorQueue
                    && !managed.image_edit && connected.model == managed.model
                    && matches!(connected.pricing, Pricing::Image { .. })
                    && matches!(managed.pricing, Pricing::Image { usd_nanos_per_image, .. } if usd_nanos_per_image > 0)
                    && managed.local_binding.as_deref().and_then(&queue_tenant_keys) == Some(false)
                    && managed_ids.insert(&managed.id),
                "managed pairing requires a distinct operator-key binding and a fixed-price image offer"
            );
        }
    }
    Ok(())
}

pub(super) fn accepting_connections() -> bool {
    !super::features::private_features_disabled()
        && std::env::var("TOKENCRAFT_PAUSE_CONSUMER_BYOK").as_deref() != Ok("true")
}

pub(super) fn validate_test_checkout_bindings(catalog: &Catalog, runtime: &ProviderRuntime) -> anyhow::Result<()> {
    for offer_id in catalog.provider_connections.values()
        .flat_map(|connection| connection.integration.managed_offers.values())
    {
        let binding = catalog.offers.iter().find(|offer| &offer.id == offer_id)
            .and_then(|offer| offer.local_binding.as_deref());
        ensure!(binding.is_some_and(|name| runtime.is_loopback_connector(name)),
            "test checkout requires loopback managed connector bindings");
    }
    Ok(())
}

pub(super) async fn owner_scope(
    conn: &mut PgConnection,
    scope: RequestScope<'_>,
    user: &str,
    require_personal: bool,
) -> ApiResult<bool> {
    let user = access::parse_id(user, "user")?;
    Ok(db_queries::gateway_projects::is_owner_default_project(
        conn,
        scope.account,
        scope.project,
        &user,
        require_personal,
    )
    .await?)
}

fn owner_required() -> ApiError {
    ApiError::Forbidden("Connected providers require the owner's personal default project.".into())
}

pub(super) async fn session_access(
    state: &AppState,
    auth: AuthContext,
    query: ScopeQuery,
) -> ApiResult<Access> {
    if auth.is_impersonation() {
        return Err(owner_required());
    }
    access::resolve(
        state,
        GatewayCaller::Account(Caller::Session(auth)),
        query,
        Permission::SubmitRequests,
    )
    .await
}

fn paused() -> ApiError {
    ApiError::Conflict("New provider connections and provider-funded runs are paused.".into())
}

pub(super) async fn quote(
    conn: &mut PgConnection,
    catalog: &Catalog,
    providers: Option<&ProviderRuntime>,
    access: &Access,
    scope: RequestScope<'_>,
    policies: &Policies,
    availability: &RouteAvailability,
    input: QuoteInput,
    selection: &Selection,
) -> ApiResult<Quote> {
    if matches!(&input.workload, Workload::Inference { .. }) {
        return Err(ApiError::BadRequest("Structured inference uses its dedicated endpoint.".into()));
    }
    let byok = selection.mode.uses_provider_key();
    if byok && !accepting_connections() {
        return Err(paused());
    }
    if !owner_scope(conn, scope, &access.actor_id, true).await? {
        return Err(owner_required());
    }
    if !byok && !providers.is_some_and(|runtime| runtime.managed_credits_enabled) {
        return Err(ApiError::Conflict(
            "Managed credits are unavailable on this gateway.".into(),
        ));
    }
    if input.provider.is_some() || input.is_auto() {
        return Err(ApiError::BadRequest("Choose a named model for this connection.".into()));
    }
    let unavailable =
        || ApiError::NotFound("This funding option is unavailable for the selected model.".into());
    let (binding_name, connection) = match selection.binding.as_deref() {
        Some(binding) => find_binding(catalog, binding)?,
        None => configured_binding(catalog, selection.provider.as_str())?,
    };
    let connected = connection.offers(catalog, binding_name)
        .find(|offer| offer.provider == selection.provider && input.considers(offer))
        .ok_or_else(unavailable)?;
    let offer = if byok {
        connected
    } else {
        let id = connection.integration.managed_offers.get(&connected.id).ok_or_else(unavailable)?;
        catalog.offers.iter().find(|offer| &offer.id == id).ok_or_else(unavailable)?
    };
    let binding = providers.and_then(|runtime| match offer.adapter {
        Adapter::OpenAiCompatibleChat => runtime.chat_offer(offer).map(|(_, digest)| digest),
        Adapter::ConnectorQueue => runtime.queue_offer_binding(offer),
        _ => None,
    }).ok_or_else(unavailable)?;
    let credential = availability.credential(&offer.id).filter(|key| !key.organization);
    if byok && credential.is_none() {
        return Err(ApiError::ProviderCredentialUnavailable);
    }
    let mut quote = catalog.scoped_quote(
        input,
        scope,
        policies,
        availability,
        QuoteTarget::Consumer(&offer.id),
    )?;
    let estimate = quote
        .selected_candidate()
        .and_then(|candidate| candidate.estimated_usd_nanos);
    quote.funding = Some(match selection.mode {
        FundingMode::ManagedCredits => Funding::ManagedCredits {
            provider: selection.provider.clone(),
            binding: Some(binding_name.to_owned()),
            provider_name: connection.integration.name.clone(),
            managed_wallet_estimate_usd_nanos: estimate,
        },
        FundingMode::ProviderAccount => Funding::ProviderAccount {
            provider: selection.provider.clone(),
            binding: Some(binding_name.to_owned()),
            provider_name: connection.integration.name.clone(),
            tokencraft_credits_spent: 0,
        },
    });
    let identity = serde_json::to_vec(&(
        "consumer_funding_v1",
        &quote.id,
        selection,
        binding,
        credential.map(|key| key.version),
    ))
    .map_err(|_| ApiError::Internal("could not encode consumer quote".into()))?;
    quote.id = format!("quo_{}", digest(identity));
    Ok(quote)
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct Connection {
    provider: Provider,
    binding: String,
    name: String,
    key_help_url: String,
    models: Vec<String>,
    managed_models: Vec<String>,
    version: i32,
    status: &'static str,
    can_connect: bool,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(super) struct CreditsQuery {
    account_id: Option<String>,
    project_id: Option<String>,
    request_id: Option<String>,
    #[serde(default)]
    include_activity: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct CreditSummary {
    currency: &'static str,
    posted_usd_nanos: String,
    reserved_usd_nanos: String,
    available_usd_nanos: String,
    admissions_paused: bool,
    request: Option<CreditCharge>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recent_charges: Option<Vec<CreditActivity>>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct CreditActivity {
    request_id: String,
    project_id: String,
    amount_usd_nanos: String,
    posted_at: String,
}

#[derive(Serialize, utoipa::ToSchema)]
struct CreditCharge {
    amount_usd_nanos: String,
    status: String,
    charged_usd_nanos: Option<String>,
}

#[utoipa::path(get, path = "/v1/consumer-credits", tag = "native", params(CreditsQuery),
    security(("session_cookie" = [])),
    responses((status = 200, description = "Account credit balance and optional scoped request charge.", body = CreditSummary),
        (status = "default", response = super::RequestErrorResponse)))]
pub(super) async fn credits(
    State(state): State<AppState>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    auth: AuthContext,
    Query(query): Query<CreditsQuery>,
) -> ApiResult<Json<CreditSummary>> {
    let access = session_access(&state, auth, ScopeQuery {
        account_id: query.account_id,
        project_id: query.project_id,
    }).await?;
    let scope = access.scope();
    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    if !owner_scope(&mut tx, scope, &access.actor_id, true).await? {
        return Err(owner_required());
    }
    let balance = gateway_credits::balance(&mut *tx, scope.account).await?;
    let request = match query.request_id {
        Some(id) => gateway_credits::charge(&mut *tx, scope.account, scope.project, &access::parse_id(&id, "request_id")?)
            .await?
            .map(|charge| CreditCharge {
                amount_usd_nanos: charge.amount.to_string(),
                status: charge.status,
                charged_usd_nanos: charge.debit.map(|debit| debit.to_string()),
            }),
        None => None,
    };
    let recent_charges = if query.include_activity {
        let records = gateway_credits::recent_debits(&mut tx, scope.account, scope.project).await?;
        Some(records.into_iter().map(|debit| CreditActivity {
            request_id: debit.request_id,
            project_id: scope.project.to_string(),
            amount_usd_nanos: debit.amount_usd_nanos.to_string(),
            posted_at: debit.posted_at.to_rfc3339(),
        }).collect())
    } else {
        None
    };
    tx.commit().await?;
    Ok(Json(CreditSummary {
        currency: "USD",
        posted_usd_nanos: balance.posted.to_string(),
        reserved_usd_nanos: balance.reserved.to_string(),
        available_usd_nanos: (balance.posted - balance.reserved).to_string(),
        admissions_paused: balance.paused || !providers.is_some_and(|runtime| runtime.managed_credits_enabled),
        request,
        recent_charges,
    }))
}

#[utoipa::path(get, path = "/v1/consumer-providers", tag = "native", params(ScopeQuery),
    security(("session_cookie" = [])),
    responses((status = 200, description = "Approved options and connection metadata.", body = Vec<Connection>),
        (status = "default", response = super::RequestErrorResponse)))]
pub(super) async fn list(
    State(state): State<AppState>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<Vec<Connection>>> {
    let catalog = catalog.current();
    if catalog.provider_connections.is_empty() {
        return Ok(Json(vec![]));
    }
    let access = session_access(&state, auth.clone(), query).await?;
    let scope = access.scope();
    let mut tx = state.pool.begin().await?;
    read_snapshot(&mut *tx).await?;
    let personal = owner_scope(&mut tx, scope, &access.actor_id, true).await?;
    if !personal && !owner_scope(&mut tx, scope, &access.actor_id, false).await? {
        return Ok(Json(vec![]));
    }
    let policies = Policies::load(&mut *tx, scope).await?;
    let mut connections = Vec::new();
    let byok_disabled = super::features::private_features_disabled();
    for (binding, connection) in &catalog.provider_connections {
        let offers = connection.offers(&catalog, binding).collect::<Vec<_>>();
        let Some(first) = offers.first() else { continue; };
        let eligible = offers.iter().filter(|offer| personal && policies.allows_offer(&catalog, offer, scope));
        let models = if byok_disabled {
            vec![]
        } else {
            eligible.clone().map(|offer| public_model_id(&offer.model).to_owned())
                .collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>()
        };
        let managed_models: Vec<_> = if providers.as_ref().is_some_and(|runtime| runtime.managed_credits_enabled) {
            eligible.filter(|offer| {
                connection.integration.managed_offers.get(&offer.id).is_some_and(|id| {
                    catalog.offers.iter().any(|managed| &managed.id == id && policies.allows_offer(&catalog, managed, scope))
                })
            }).map(|offer| public_model_id(&offer.model).to_owned())
                .collect::<BTreeSet<_>>().into_iter().collect()
        } else {
            vec![]
        };
        let slot = || key_scope(scope, binding, connection.adapter);
        let mut versions = keys::versions(&mut tx, slot(), 1).await?;
        let latest = versions.pop();
        let has_saved_key = latest.as_ref().is_some_and(|row| row.revoked_at.is_none() && row.has_key);
        let show_key_history = if byok_disabled { has_saved_key } else { latest.is_some() };
        if models.is_empty() && managed_models.is_empty() && !show_key_history {
            continue;
        }
        let version = latest.as_ref().map_or(0, |row| row.version);
        let binding_digest = providers
            .as_deref()
            .and_then(|runtime| runtime.tenant_binding(binding))
            .map(|(_, digest)| digest);
        let status = match latest {
            Some(row)
                if row.revoked_at.is_none()
                    && row.retired_at.is_none()
                    && row.has_key
                    && binding_digest == Some(row.binding_digest.as_str()) =>
            {
                if keys::accepted_request(&mut tx, slot(), version).await? {
                    "verified"
                } else {
                    "saved"
                }
            }
            Some(row) if row.revoked_at.is_none() && row.has_key => "unavailable",
            _ => "disconnected",
        };
        connections.push(Connection {
            provider: first.provider.clone(),
            binding: binding.clone(),
            name: connection.integration.name.clone(),
            key_help_url: connection.integration.key_help_url.clone(),
            can_connect: !models.is_empty() && binding_digest.is_some() && accepting_connections(),
            models,
            managed_models,
            version,
            status,
        });
    }
    tx.commit().await?;

    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    access::lock_browser_subject(&mut tx, &auth, scope.account).await?;
    access::lock_browser_account_admin(&mut tx, &auth, scope.account).await?;
    let owner = owner_scope(&mut tx, scope, &access.actor_id, false).await?;
    tx.commit().await?;
    Ok(Json(if owner { connections } else { vec![] }))
}

fn key_scope<'a>(scope: RequestScope<'a>, binding: &'a str, adapter: Adapter) -> keys::Scope<'a> {
    keys::Scope {
        account: scope.account,
        project: Some(scope.project),
        binding,
        adapter: adapter.as_str(),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectInput {
    expected_version: i32,
    #[schema(write_only)]
    key: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DisconnectInput {
    expected_version: i32,
}

fn find_binding<'a>(catalog: &'a Catalog, name: &str) -> ApiResult<(&'a str, &'a ProviderConnection)> {
    catalog.provider_connections.get_key_value(name)
        .map(|(binding, connection)| (binding.as_str(), connection))
        .ok_or_else(|| ApiError::NotFound("This provider connection is unavailable.".into()))
}

fn configured_binding<'a>(catalog: &'a Catalog, name: &str) -> ApiResult<(&'a str, &'a ProviderConnection)> {
    let unavailable = || ApiError::NotFound("This provider connection is unavailable.".into());
    if let Some((binding, connection)) = catalog.provider_connections.get_key_value(name) {
        return Ok((binding, connection));
    }
    // Older clients supplied the provider ID. Accept it only for an unambiguous connection.
    let mut matches = catalog.provider_connections.iter().filter(|(binding, connection)| {
        connection.offers(catalog, binding).any(|offer| offer.provider.as_str() == name)
    });
    let (binding, connection) = matches.next().ok_or_else(unavailable)?;
    if matches.next().is_some() {
        return Err(unavailable());
    }
    Ok((binding, connection))
}

#[utoipa::path(put, path = "/v1/consumer-providers/{provider}", tag = "native",
    params(("provider" = String, Path, description = "Configured provider binding name."), ScopeQuery),
    security(("session_cookie" = [])), request_body = ConnectInput,
    responses((status = 204, description = "The key is saved for the personal default project."),
        (status = "default", response = super::RequestErrorResponse)))]
pub(super) async fn connect(
    State(state): State<AppState>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
    Path(provider): Path<String>,
    input: Result<Json<ConnectInput>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(input) = input.map_err(|_| {
        ApiError::BadRequest("Supply a provider key and its expected version.".into())
    })?;
    let access = session_access(&state, auth.clone(), query).await?;
    let scope = access.scope();
    let snapshot = catalog.current();
    let (binding, connection) = find_binding(&snapshot, &provider)?;
    provider_credentials::save(
        State(state),
        Extension(catalog),
        Extension(providers),
        auth,
        Query(CredentialQuery::consumer(scope, connection.adapter)),
        Path(binding.to_owned()),
        Json(SaveKey::consumer(input.expected_version, input.key)),
    )
    .await
}

#[utoipa::path(delete, path = "/v1/consumer-providers/{provider}", tag = "native",
    params(("provider" = String, Path, description = "Configured provider binding name."), ScopeQuery),
    security(("session_cookie" = [])), request_body = DisconnectInput,
    responses((status = 204, description = "Saved and retiring keys are revoked for this connection."),
        (status = "default", response = super::RequestErrorResponse)))]
pub(super) async fn disconnect(
    State(state): State<AppState>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
    Path(provider): Path<String>,
    Json(input): Json<DisconnectInput>,
) -> ApiResult<StatusCode> {
    let access = session_access(&state, auth.clone(), query).await?;
    let scope = access.scope();
    let catalog = catalog.current();
    let (binding, connection) = find_binding(&catalog, &provider)?;
    let slot = || key_scope(scope, binding, connection.adapter);
    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    access::lock_browser_account_write(&mut tx, &auth, scope.account).await?;
    if !owner_scope(&mut tx, scope, &access.actor_id, false).await? {
        return Err(owner_required());
    }
    let latest = keys::versions(&mut tx, slot(), 1)
        .await?
        .pop();
    if !latest.is_some_and(|version| version.version == input.expected_version) {
        return Err(ApiError::Conflict(
            "The provider key version changed. Reload and try again.".into(),
        ));
    }
    if keys::revoke_all(&mut tx, slot()).await? {
        audit(
            &mut tx,
            scope.account,
            &auth.user.id,
            enums::AuditEvent::GatewayProviderCredentialRevoked,
            "gateway_provider_credential",
            &format!("{}/{binding}/{}", scope.project, input.expected_version),
        )
        .await?;
    }
    access::lock_browser_account_admin(&mut tx, &auth, scope.account).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PreviewInput {
    input: QuoteInput,
    funding: Selection,
    client_ref: Option<String>,
}

#[utoipa::path(post, path = "/v1/provider-runs/quote", tag = "native", params(ScopeQuery),
    security(("session_cookie" = [])), request_body = PreviewInput,
    responses((status = 200, description = "Signed quote with one explicit funding option.", body = ModelQuote),
        (status = "default", response = super::RequestErrorResponse)))]
pub(super) async fn preview(
    State(state): State<AppState>,
    Extension(seals): Extension<Arc<QuoteSeals>>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
    Json(preview): Json<PreviewInput>,
) -> ApiResult<Json<ModelQuote>> {
    let access = session_access(&state, auth, query).await?;
    let scope = access.for_client(preview.client_ref.as_deref())?;
    let catalog = catalog.current();
    let mut conn = state.pool.acquire().await?;
    let policies = Policies::load(&mut *conn, scope).await?;
    let availability = RouteAvailability::load(
        &mut conn,
        AvailabilityInput {
            scope,
            catalog: &catalog,
            providers: providers.as_deref(),
            quote: &preview.input,
            policies: &policies,
        },
    )
    .await?;
    let mut quote = quote(
        &mut conn,
        &catalog,
        providers.as_deref(),
        &access,
        scope,
        &policies,
        &availability,
        preview.input,
        &preview.funding,
    )
    .await?;
    seals.seal(&mut quote, scope)?;
    Ok(Json(catalog.model_quote(quote)))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SubmitInput {
    input: QuoteInput,
    quote_id: String,
    funding: Selection,
    client_ref: Option<String>,
    app_ref: Option<String>,
    prompt: String,
}

#[utoipa::path(post, path = "/v1/provider-runs", tag = "native", security(("session_cookie" = [])),
    params(ScopeQuery, ("Idempotency-Key" = String, Header, description = "Stable key for the quoted intent.")),
    request_body = SubmitInput,
    responses((status = 202, description = "Accepted provider request.", body = AcceptedRequest),
        (status = 200, description = "Existing request receipt.", body = AcceptedRequest),
        (status = "default", response = super::RequestErrorResponse)))]
pub(super) async fn submit(
    State(state): State<AppState>,
    Extension(seals): Extension<Arc<QuoteSeals>>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
    headers: HeaderMap,
    Json(run): Json<SubmitInput>,
) -> ApiResult<(StatusCode, HeaderMap, Json<AcceptedRequest>)> {
    let access = session_access(&state, auth, query).await?;
    let key = handlers::idempotency_key(&headers)?;
    let (mut messages, mut image_prompt, mut video_prompt, mut audio_prompt, mut mesh_prompt) =
        (None, None, None, None, None);
    match &run.input.workload {
        Workload::Text { .. } => messages = Some(vec![Message::plain(Role::User, run.prompt)]),
        Workload::Image { .. } => image_prompt = Some(run.prompt),
        Workload::Video { .. } => video_prompt = Some(run.prompt),
        Workload::Audio { .. } => audio_prompt = Some(run.prompt),
        Workload::Mesh { .. } => mesh_prompt = Some(run.prompt),
        Workload::Inference { .. } => {
            return Err(ApiError::BadRequest("Structured inference uses its dedicated endpoint.".into()));
        }
    }
    let (mut request, replay) = requests::submit(
        &state.pool,
        &catalog,
        None,
        providers.as_deref(),
        Some(&seals),
        &access,
        key,
        AdmissionInput {
            selection: QuoteSelection::Consumer {
                quote_id: run.quote_id,
                funding: run.funding,
            },
            input: run.input,
            pinned_offer_id: None,
            client_ref: run.client_ref,
            app_ref: run.app_ref,
            webhook_subscription_id: None,
            messages,
            image_prompt,
            video_prompt,
            audio_prompt,
            mesh_prompt,
            chat_options: Default::default(),
            chat_parameters: Default::default(),
            inference: None,
            stream: false,
        },
    )
    .await?;
    let scope = access.scope();
    request.status_url = format!(
        "/v1/model-requests/{}?account_id={}&project_id={}",
        request.id, scope.account, scope.project
    );
    handlers::receipt(request, replay)
}

pub(super) fn routes(managed_credits: bool) -> Router<AppState> {
    let router = Router::new()
        .route("/v1/consumer-providers", get(list))
        .route(
            "/v1/consumer-providers/:provider",
            put(connect)
                .delete(disconnect)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/provider-runs/quote",
            post(preview).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route("/v1/consumer-image/quote", post(preview).layer(DefaultBodyLimit::max(8 * 1024)))
        .route("/v1/consumer-image", post(submit).layer(DefaultBodyLimit::max(32 * 1024)))
        .route(
            "/v1/provider-runs",
            post(submit).layer(DefaultBodyLimit::max(32 * 1024)),
        );
    if managed_credits {
        router.route("/v1/consumer-credits", get(credits))
    } else {
        router
    }
}
