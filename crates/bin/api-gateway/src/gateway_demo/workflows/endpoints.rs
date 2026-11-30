use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use db_queries::{
    gateway_requests::{self, submission_limits, RequestScope},
    gateway_routing_policies, gateway_webhooks, workflows as db,
};
use ids::{AccountId, GatewayProjectId, WorkflowAppId, WorkflowId, WorkflowKeyId, WorkflowRunId};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

use super::super::{
    access as native_access, artifacts, catalog_refresh::CatalogStore, handlers, providers::ProviderRuntime, requests,
    read_capacity::{content_read, credential_read, CredentialRead, LockingRead},
    routing_policy::Policies, write_capacity::WriteKind,
};
use super::graph::{Graph, InputValues, MediaReference, Output, Value, ValueType};
use super::management::{self, ConsoleQuery, Project};
use super::{
    budget, execution, input_assets, planner, reuse, runner, uploads, Security, MAX_ACTIVE_RUNS_PER_APP,
    MAX_ACTIVE_RUNS_PER_WORKFLOW,
};
use crate::{
    error::{ApiError, ApiResult},
    middleware::{AuthContext, Caller},
    state::AppState,
};

#[derive(Deserialize)]
pub(super) struct WorkflowPath {
    project: GatewayProjectId,
    workflow: WorkflowId,
}

#[derive(Deserialize)]
pub(super) struct RunPath {
    project: GatewayProjectId,
    workflow: WorkflowId,
    run: WorkflowRunId,
}

#[derive(Deserialize)]
pub(super) struct AssetPath {
    project: GatewayProjectId,
    workflow: WorkflowId,
    run: WorkflowRunId,
    name: String,
}

#[derive(Deserialize)]
pub(super) struct ReadQuery {
    account_id: Option<AccountId>,
    #[serde(default)]
    include_execution: bool,
}

#[derive(Clone, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
enum Permission {
    #[serde(rename = "runs:submit")]
    Submit,
    #[serde(rename = "runs:read")]
    Read,
    #[serde(rename = "runs:cancel")]
    Cancel,
    #[serde(rename = "outputs:read")]
    Outputs,
}

impl Permission {
    fn value(&self) -> &'static str {
        match self {
            Self::Submit => "runs:submit",
            Self::Read => "runs:read",
            Self::Cancel => "runs:cancel",
            Self::Outputs => "outputs:read",
        }
    }
}

const KEY_PREFIX: &str = "tc_workflow_";

fn invalid_credential() -> ApiError {
    ApiError::Unauthorized("invalid workflow credential".into())
}

fn require_scope(scopes: &[String], permission: Permission) -> ApiResult<()> {
    if !scopes.iter().any(|scope| scope == permission.value()) {
        return Err(ApiError::Forbidden(format!("requires {}", permission.value())));
    }
    Ok(())
}

fn require_reuse(scopes: &[String]) -> ApiResult<()> {
    if [Permission::Read, Permission::Outputs]
        .into_iter()
        .any(|permission| !scopes.iter().any(|scope| scope == permission.value()))
    {
        return Err(ApiError::Forbidden("reuse requires runs:read and outputs:read".into()));
    }
    Ok(())
}

struct AppKey {
    principal: WorkflowAppId,
    key: WorkflowKeyId,
}

impl AppKey {
    async fn lock(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        scope: db::Scope<'_>,
        permission: Permission,
        reusing: bool,
    ) -> ApiResult<()> {
        let scopes = db::lock_credential(tx, scope, &self.principal, &self.key)
            .await?
            .ok_or_else(invalid_credential)?;
        require_scope(&scopes, permission)?;
        if reusing {
            require_reuse(&scopes)?;
        }
        Ok(())
    }
}

struct App {
    account: AccountId,
    key: AppKey,
    scopes: Vec<String>,
}

enum RunAuthority<'a> {
    App(&'a AppKey),
    Browser(&'a AuthContext),
}

impl RunAuthority<'_> {
    async fn lock_subject(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        scope: db::Scope<'_>,
        missing_app_account: fn() -> ApiError,
    ) -> ApiResult<()> {
        if let Self::Browser(auth) = self {
            return native_access::lock_browser_subject(tx, auth, scope.account).await;
        }
        if !gateway_routing_policies::lock_active_for_admission(&mut **tx, scope.account).await? {
            return Err(missing_app_account());
        }
        Ok(())
    }

    async fn lock_write(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        scope: db::Scope<'_>,
        permission: Permission,
        reusing: bool,
    ) -> ApiResult<()> {
        match self {
            Self::App(key) => key.lock(tx, scope, permission, reusing).await,
            Self::Browser(auth) => management::lock_console_write(
                tx, auth, RequestScope { account: scope.account, project: scope.project, client_ref: None }, false,
            ).await,
        }
    }

    async fn recheck_read(&self, tx: &mut Transaction<'_, Postgres>, scope: db::Scope<'_>) -> ApiResult<()> {
        self.lock_subject(tx, scope, management::missing).await?;
        self.lock_write(tx, scope, Permission::Read, false).await
    }

    fn actor(&self) -> &str {
        match self {
            Self::App(key) => key.principal.as_str(),
            Self::Browser(auth) => auth.user.id.as_str(),
        }
    }
}

struct AccessInput<'a> {
    pool: &'a sqlx::PgPool,
    security: &'a Security,
    headers: &'a HeaderMap,
    project: &'a GatewayProjectId,
    workflow: &'a WorkflowId,
}

impl AccessInput<'_> {
    async fn app(&self, permission: Permission) -> ApiResult<App> {
        let value = handlers::single_header(self.headers, "authorization")?.ok_or_else(invalid_credential)?;
        let (scheme, secret) = value.split_once(' ').ok_or_else(invalid_credential)?;
        let raw = secret
            .strip_prefix(KEY_PREFIX)
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(invalid_credential)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(invalid_credential());
        }
        let digest = self.security.digest(raw.as_bytes());
        let app = credential_read(self.pool, CredentialRead::WorkflowKey, async |connection| {
            db::find_credential(connection, &digest).await?.ok_or_else(invalid_credential)
        }).await?;
        if &app.project_id != self.project || &app.workflow_id != self.workflow {
            return Err(management::missing());
        }
        require_scope(&app.scopes, permission)?;
        Ok(App {
            account: app.account_id,
            key: AppKey { principal: app.app_id, key: app.key_id },
            scopes: app.scopes,
        })
    }

    async fn session(&self, state: &AppState) -> ApiResult<Option<AuthContext>> {
        if self.headers.contains_key(header::AUTHORIZATION) {
            return Ok(None);
        }
        match AuthContext::authenticate(self.headers, state).await {
            Ok(session) => Ok(Some(session)),
            Err(ApiError::Unauthorized(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn reader(
        &self,
        session: Option<&AuthContext>,
        query: ReadQuery,
        permission: Permission,
    ) -> ApiResult<Reader> {
        if self.headers.contains_key(header::AUTHORIZATION) {
            let app = self.app(permission).await?;
            return Ok(Reader {
                account: app.account,
                key: Some(app.key),
                read_outputs: app.scopes.iter().any(|scope| scope == Permission::Outputs.value()),
            });
        }
        let auth = session
            .ok_or_else(|| ApiError::Unauthorized("sign in or provide a workflow key".into()))?;
        let query = ConsoleQuery {
            account_id: query
                .account_id
                .ok_or_else(|| ApiError::BadRequest("account_id is required".into()))?,
        };
        Project {
            pool: self.pool,
            auth,
            query: &query,
            project: self.project,
        }
        .authorize(false)
        .await?;
        Ok(Reader {
            account: query.account_id,
            key: None,
            read_outputs: true,
        })
    }

    fn scope<'a>(&'a self, account: &'a AccountId) -> db::Scope<'a> {
        db::Scope {
            account,
            project: self.project,
            workflow: self.workflow,
        }
    }
}

struct Reader {
    account: AccountId,
    key: Option<AppKey>,
    read_outputs: bool,
}

impl Reader {
    fn actor(&self) -> Option<&str> {
        self.key.as_ref().map(|key| key.principal.as_str())
    }

    fn can_read(&self, row: &db::Run) -> bool {
        self.actor().is_none_or(|actor| row.version.is_some() && row.actor_id == actor)
    }

    fn authority<'a>(&'a self, session: Option<&'a AuthContext>) -> ApiResult<RunAuthority<'a>> {
        if let Some(key) = self.key.as_ref() {
            return Ok(RunAuthority::App(key));
        }
        Ok(RunAuthority::Browser(session.ok_or_else(runner::unavailable)?))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Invocation {
    inputs: InputValues,
    reuse_run_id: Option<WorkflowRunId>,
    client_ref: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Trial {
    revision: i64,
    inputs: InputValues,
    reuse_run_id: Option<WorkflowRunId>,
    client_ref: Option<String>,
}

enum Origin<'a> {
    Test { revision: i64, auth: &'a AuthContext },
    App(&'a App),
}

impl Origin<'_> {
    fn authority(&self) -> RunAuthority<'_> {
        match self {
            Self::Test { auth, .. } => RunAuthority::Browser(auth),
            Self::App(app) => RunAuthority::App(&app.key),
        }
    }

    fn revision(&self) -> Option<i64> {
        match self {
            Self::Test { revision, .. } => Some(*revision),
            Self::App(_) => None,
        }
    }
}

struct Admit<'a> {
    scope: db::Scope<'a>,
    pool: &'a sqlx::PgPool,
    security: &'a Security,
    origin: Origin<'a>,
    idempotency_key: &'a str,
    catalog: &'a CatalogStore,
    providers: Option<&'a ProviderRuntime>,
}

#[derive(Serialize)]
pub(super) struct Receipt {
    id: WorkflowRunId,
    workflow_version: Option<i32>,
    status_url: String,
    replayed: bool,
}

fn run_url(scope: db::Scope<'_>, run: &WorkflowRunId) -> String {
    format!(
        "/v1/projects/{}/workflow-endpoints/{}/runs/{run}",
        scope.project, scope.workflow
    )
}

fn receipt(
    scope: db::Scope<'_>,
    id: WorkflowRunId,
    workflow_version: Option<i32>,
    replayed: bool,
) -> ApiResult<Response> {
    let mut status_url = run_url(scope, &id);
    if workflow_version.is_none() {
        status_url.push_str(&format!("?account_id={}", scope.account));
    }
    let location = HeaderValue::from_str(&status_url).map_err(|_| runner::unavailable())?;
    let response = Receipt {
        id,
        workflow_version,
        status_url,
        replayed,
    };
    let status = if replayed {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((
        status,
        [
            (header::LOCATION, location),
            (header::RETRY_AFTER, HeaderValue::from_static("2")),
        ],
        Json(response),
    )
        .into_response())
}

async fn admit(
    args: Admit<'_>, inputs: InputValues, client_ref: Option<&str>, reuse_run_id: Option<WorkflowRunId>,
) -> ApiResult<Response> {
    requests::validate_client_ref(client_ref)?;
    if !requests::valid_idempotency_key(args.idempotency_key) {
        return Err(ApiError::BadRequest("invalid Idempotency-Key".into()));
    }
    let key_digest = args.security.digest(args.idempotency_key.as_bytes());
    // Existing invocations retain their original intent digests across upgrades.
    let revision = args.origin.revision();
    let intent = match (client_ref, &reuse_run_id) {
        (_, Some(source)) => serde_json::to_vec(&(revision, &inputs, client_ref, source)),
        (Some(reference), None) => serde_json::to_vec(&(revision, &inputs, reference)),
        (None, None) => serde_json::to_vec(&(revision, &inputs)),
    }.map_err(|_| runner::unavailable())?;
    let intent_digest = args.security.digest(&intent);
    let authority = args.origin.authority();
    let actor = authority.actor();
    let mut admission = WriteKind::Admission.begin(args.pool, args.scope.account).await?;
    let tx = admission.transaction();
    authority.lock_subject(tx, args.scope, management::missing).await?;
    let row = db::lock_workflow(&mut **tx, args.scope)
        .await?
        .ok_or_else(management::missing)?;
    let mut requires_output_access = reuse_run_id.is_some();
    let application = if let Origin::App(app) = &args.origin {
        for input in inputs.values() {
            match input {
                Value::MediaReference(MediaReference::Artifact { .. }) => {
                    return Err(ApiError::Forbidden("workflow applications must use a named workflow output".into()));
                }
                Value::MediaReference(MediaReference::WorkflowOutput { .. }) => requires_output_access = true,
                _ => {}
            }
        }
        if requires_output_access {
            require_reuse(&app.scopes)?;
        }
        Some(&app.key.principal)
    } else {
        None
    };
    if let Some(replay) = db::find_replay(
        &mut **tx,
        db::ReplayLookup {
            scope: args.scope,
            actor,
            digest: &key_digest,
        },
    )
    .await?
    {
        authority.lock_write(tx, args.scope, Permission::Submit, requires_output_access).await?;
        if replay.intent_digest != intent_digest {
            return Err(ApiError::Conflict(
                "the idempotency key belongs to a different invocation".into(),
            ));
        }
        return receipt(args.scope, replay.id, replay.version, true);
    }
    if ::db::admission_control::lock_and_read_pause(tx).await? {
        return Err(ApiError::AdmissionsPaused);
    }

    let (version, revision, mut definition) = match args.origin.revision() {
        Some(revision) if revision == row.revision => (None, revision, row.draft),
        Some(_) => {
            return Err(ApiError::Conflict(
                "the draft changed before the test was submitted".into(),
            ))
        }
        None => {
            if row.paused {
                return Err(ApiError::Conflict("the workflow endpoint is paused".into()));
            }
            let version = row
                .active_version
                .ok_or_else(|| ApiError::Conflict("publish a workflow version first".into()))?;
            let release = db::find_version(&mut **tx, args.scope, version)
                .await?
                .ok_or_else(management::missing)?;
            (Some(version), release.draft_revision, release.graph)
        }
    };
    let graph = management::decode(definition.clone())?;
    let inputs = graph.resolve_inputs(inputs).map_err(ApiError::BadRequest)?;
    let plan = graph.compile().map_err(ApiError::BadRequest)?;
    args.security.tools.validate(&graph, args.scope.account, args.scope.project)?;
    let mut progress = runner::State::new(inputs, args.security)?;
    let mut budget_reserved = plan.budget_reserved_usd_nanos;
    let required_uploads = if let Some(source) = reuse_run_id {
        let row = db::find_run(&mut **tx, args.scope, &source).await?
            .filter(|prior| prior.actor_id == actor && prior.client_ref.as_deref() == client_ref)
            .ok_or_else(management::missing)?;
        if row.status != "succeeded" || row.version != version || row.draft_revision != revision {
            return Err(reuse::unavailable());
        }
        let previous = runner::State::read(args.security, &row)?.ok_or_else(reuse::unavailable)?;
        let reuse = reuse::prepare(source, previous, &progress, &plan)?;
        budget_reserved = 0;
        let mut required = BTreeSet::new();
        for node in &plan.nodes {
            if !reuse.pending.contains_key(&node.id) {
                budget_reserved += node.max_usd_nanos;
                required.extend(node.request_inputs());
            }
        }
        progress.reuse = Some(reuse);
        definition["schema"] = serde_json::json!(reuse::STORED_GRAPH_SCHEMA);
        Some(required)
    } else {
        None
    };
    uploads::validate(tx, args.scope, actor, &graph, &progress.inputs, required_uploads.as_ref()).await?;
    input_assets::validate(
        tx, args.security,
        input_assets::Authority { scope: args.scope, actor, client_ref, published: application.is_some() },
        &graph, &progress.inputs, required_uploads.as_ref(),
    ).await?;
    let application_ref = application.map(WorkflowAppId::as_str);
    let request_scope = RequestScope {
        account: args.scope.account,
        project: args.scope.project,
        client_ref: client_ref.or(application_ref),
    };
    let policies = Policies::load(&mut **tx, request_scope).await?;
    planner::validate_models(&graph, &args.catalog.current(), args.providers, request_scope, &policies)
        .map_err(ApiError::BadRequest)?;
    let active = db::count_active_runs(&mut **tx, args.scope, application, MAX_ACTIVE_RUNS_PER_WORKFLOW)
        .await?;
    if active.workflow >= MAX_ACTIVE_RUNS_PER_WORKFLOW || active.application >= MAX_ACTIVE_RUNS_PER_APP {
        return Err(ApiError::ActiveRequestLimit { retry_after_seconds: Some(2) });
    }
    let id = WorkflowRunId::generate();
    let content = progress.seal(args.security, &id)?;
    let webhook_subscription_id = match application {
        Some(app) => gateway_webhooks::active_workflow_subscription(&mut **tx, args.scope, app).await?,
        None => None,
    };
    db::create_run(
        &mut **tx,
        db::NewRun {
            scope: args.scope,
            id: &id,
            actor,
            version,
            client_ref,
            webhook_subscription_id: webhook_subscription_id.as_deref(),
            budget_reserved_usd_nanos: budget_reserved,
            draft_revision: revision,
            idempotency_digest: &key_digest,
            intent_digest: &intent_digest,
            graph: &definition,
            content: &content,
        },
    )
    .await?;
    if budget_reserved > 0 {
        budget::verify_reservation(tx, request_scope, &policies, application_ref).await?;
    }
    let retry_after = submission_limits::consume(tx, args.scope.account).await?;
    authority.lock_write(tx, args.scope, Permission::Submit, requires_output_access).await?;
    if retry_after > 0 {
        return Err(ApiError::SubmissionRateLimit(retry_after));
    }
    admission.commit().await?;
    receipt(args.scope, id, version, false)
}

pub(super) async fn upload(
    State(state): State<AppState>,
    Query(query): Query<ReadQuery>,
    Path(path): Path<WorkflowPath>,
    Extension(security): Extension<Arc<Security>>,
    request: Request,
) -> ApiResult<Response> {
    let (parts, body) = request.into_parts();
    let access = AccessInput {
        pool: &state.pool, security: &security, headers: &parts.headers,
        project: &path.project, workflow: &path.workflow,
    };
    let auth = access.session(&state).await?;
    let reader = access.reader(auth.as_ref(), query, Permission::Submit).await?;
    let authority = reader.authority(auth.as_ref())?;
    let scope = access.scope(&reader.account);
    // Hold the slot through encryption and commit as those operations also retain upload bytes.
    let Ok(_slot) = security.upload_slots.try_acquire() else {
        let error = ApiError::ServiceUnavailable("workflow uploads are busy; retry this file".into());
        return Ok(([(header::RETRY_AFTER, HeaderValue::from_static("2"))], error).into_response());
    };
    let pending = uploads::receive(&parts.headers, body).await?;
    let mut tx = state.pool.begin().await?;
    authority.lock_subject(&mut tx, scope, invalid_credential).await?;
    let workflow = db::lock_workflow(&mut *tx, scope).await?.ok_or_else(management::missing)?;
    let definition = if reader.key.is_some() {
        let version = workflow.active_version.filter(|_| !workflow.paused)
            .ok_or_else(|| ApiError::Conflict("the workflow endpoint is unavailable".into()))?;
        db::find_version(&mut *tx, scope, version).await?.ok_or_else(management::missing)?.graph
    } else {
        workflow.draft
    };
    if !pending.compatible(&management::decode(definition)?) {
        return Err(ApiError::BadRequest("the workflow has no request input for this media type".into()));
    }
    let receipt = pending.store(&mut tx, &security, scope, authority.actor()).await?;
    authority.lock_write(&mut tx, scope, Permission::Submit, false).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(receipt)).into_response())
}

pub(super) async fn invoke(
    State(state): State<AppState>,
    Path(path): Path<WorkflowPath>,
    headers: HeaderMap,
    Extension(security): Extension<Arc<Security>>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    Json(input): Json<Invocation>,
) -> ApiResult<Response> {
    let access = AccessInput {
        pool: &state.pool,
        security: &security,
        headers: &headers,
        project: &path.project,
        workflow: &path.workflow,
    };
    let app = access.app(Permission::Submit).await?;
    admit(
        Admit {
            scope: access.scope(&app.account),
            pool: &state.pool,
            security: &security,
            origin: Origin::App(&app),
            idempotency_key: handlers::idempotency_key(&headers)?,
            catalog: &catalog,
            providers: providers.as_deref(),
        },
        input.inputs,
        input.client_ref.as_deref(),
        input.reuse_run_id,
    )
    .await
    .map_err(|error| WriteKind::Admission.backpressure(error))
}

pub(super) async fn test(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ConsoleQuery>,
    Path(path): Path<WorkflowPath>,
    headers: HeaderMap,
    Extension(security): Extension<Arc<Security>>,
    Extension(catalog): Extension<Arc<CatalogStore>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    Json(input): Json<Trial>,
) -> ApiResult<Response> {
    let project = Project {
        pool: &state.pool,
        auth: &auth,
        query: &query,
        project: &path.project,
    };
    project.authorize(false).await?;
    let uses_artifact = input.inputs.values().any(|value| matches!(value,
        Value::MediaReference(MediaReference::Artifact { .. })
    ));
    let native = if uses_artifact || input.client_ref.is_some() {
        Some(native_access::resolve(
            &state, native_access::GatewayCaller::Account(Caller::Session(auth.clone())),
            native_access::ScopeQuery {
                account_id: Some(query.account_id.as_str().to_owned()),
                project_id: Some(path.project.as_str().to_owned()),
            },
            native_access::Permission::ReadRequests,
        ).await?)
    } else {
        None
    };
    let client_ref = native.as_ref()
        .map(|access| access.for_client(input.client_ref.as_deref()))
        .transpose()?.and_then(|scope| scope.client_ref);
    admit(
        Admit {
            scope: project.scope(&path.workflow),
            pool: &state.pool,
            security: &security,
            catalog: &catalog,
            providers: providers.as_deref(),
            origin: Origin::Test {
                revision: input.revision,
                auth: &auth,
            },
            idempotency_key: handlers::idempotency_key(&headers)?,
        },
        input.inputs,
        client_ref,
        input.reuse_run_id,
    )
    .await
    .map_err(|error| WriteKind::Admission.backpressure(error))
}

pub(super) async fn test_receipt(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ConsoleQuery>,
    Path(path): Path<WorkflowPath>,
    headers: HeaderMap,
    Extension(security): Extension<Arc<Security>>,
) -> ApiResult<Response> {
    let project = Project { pool: &state.pool, auth: &auth, query: &query, project: &path.project };
    project.authorize(false).await?;
    let key = handlers::idempotency_key(&headers)?;
    if !requests::valid_idempotency_key(key) {
        return Err(ApiError::BadRequest("invalid Idempotency-Key".into()));
    }
    let digest = security.digest(key.as_bytes());
    let scope = project.scope(&path.workflow);
    let capacity = LockingRead::Receipt;
    let (replay, checked_at) = capacity.within_deadline(async {
        let mut read = capacity.begin(&state.pool).await?;
        let tx = read.transaction();
        project.lock_subject(tx).await?;
        // Admission holds the workflow row until commit. Check the session and then read the receipt.
        db::lock_workflow(&mut **tx, scope).await?.ok_or_else(management::missing)?;
        project.lock_write(tx, false).await?;
        let checked_at = Utc::now();
        let replay = db::find_replay(&mut **tx, db::ReplayLookup {
            scope, actor: auth.user.id.as_str(), digest: &digest,
        }).await?;
        read.finish().await?;
        Ok((replay, checked_at))
    }).await?;
    match replay.filter(|run| run.version.is_none()) {
        Some(run) => receipt(scope, run.id, None, true),
        None => handlers::missing_receipt(checked_at),
    }
}

pub(super) async fn list_runs(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ConsoleQuery>,
    Path(path): Path<WorkflowPath>,
) -> ApiResult<Json<Vec<db::RunSummary>>> {
    let project = Project {
        pool: &state.pool,
        auth: &auth,
        query: &query,
        project: &path.project,
    };
    project.authorize(false).await?;
    let scope = project.scope(&path.workflow);
    let runs = db::list_runs(&state.pool, scope).await?;
    project.recheck_read().await?;
    Ok(Json(runs))
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PublicOutput {
    Text {
        text: String,
    },
    Boolean { value: bool },
    Media {
        kind: ValueType,
        download_url: String,
    },
    Fixture {
        kind: ValueType,
    },
}

#[derive(Serialize)]
struct RunView {
    id: WorkflowRunId,
    status: String,
    workflow_version: Option<i32>,
    draft_revision: i64,
    created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_ref: Option<String>,
    steps: Vec<runner::Step>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    skipped_steps: BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    tools: BTreeMap<String, super::tool_execution::StepStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reuse: Option<RunReuse>,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    outputs: Option<BTreeMap<String, PublicOutput>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<execution::Execution>,
}

#[derive(Serialize)]
struct RunReuse {
    source_run_id: WorkflowRunId,
    steps: BTreeSet<String>,
}

fn published_results(
    graph: &Graph,
    progress: &runner::State,
    location: &str,
) -> BTreeMap<String, PublicOutput> {
    graph
        .outputs
        .iter()
        .filter_map(|(name, source)| {
            let url = || format!("{location}/outputs/{name}");
            let output = match progress.outputs.get(source)? {
                Output::Text { text } => PublicOutput::Text { text: text.clone() },
                Output::Boolean { value } => PublicOutput::Boolean { value: *value },
                Output::Image { .. } => PublicOutput::Media {
                    kind: ValueType::Image,
                    download_url: url(),
                },
                Output::Video { .. } => PublicOutput::Media {
                    kind: ValueType::Video,
                    download_url: url(),
                },
                Output::Audio { .. } => PublicOutput::Media {
                    kind: ValueType::Audio,
                    download_url: url(),
                },
                Output::Fixture { kind } => PublicOutput::Fixture { kind: *kind },
                Output::Tool { kind, .. } => PublicOutput::Media { kind: *kind, download_url: url() },
            };
            Some((name.clone(), output))
        })
        .collect()
}

pub(super) async fn status(
    State(state): State<AppState>,
    Query(query): Query<ReadQuery>,
    Path(path): Path<RunPath>,
    headers: HeaderMap,
    Extension(security): Extension<Arc<Security>>,
) -> ApiResult<Response> {
    let include_execution = query.include_execution;
    let access = AccessInput {
        pool: &state.pool,
        security: &security,
        headers: &headers,
        project: &path.project,
        workflow: &path.workflow,
    };
    let auth = access.session(&state).await?;
    let reader = access
        .reader(auth.as_ref(), query, Permission::Read)
        .await?;
    let scope = access.scope(&reader.account);
    let authority = reader.authority(auth.as_ref())?;
    let capacity = LockingRead::Status;
    capacity.within_deadline(async {
        let mut read = capacity.begin(&state.pool).await?;
        let response = render_status(
            read.transaction(), scope, &path.run, &reader, authority, &headers, &security, include_execution,
        ).await;
        read.finish().await?;
        response
    }).await
}

async fn render_status(
    tx: &mut Transaction<'_, Postgres>,
    scope: db::Scope<'_>,
    run: &WorkflowRunId,
    reader: &Reader,
    authority: RunAuthority<'_>,
    headers: &HeaderMap,
    security: &Security,
    include_execution: bool,
) -> ApiResult<Response> {
    let row = db::find_run(&mut **tx, scope, run)
        .await?
        .filter(|row| reader.can_read(row))
        .ok_or_else(management::missing)?;
    let include_execution = include_execution && reader.key.is_none();
    let etag = format!(
        "\"{}-{}-{}-{}\"",
        row.id,
        row.revision,
        reader.read_outputs,
        row.content.is_some()
    );
    let tag = HeaderValue::from_str(&etag).map_err(|_| runner::unavailable())?;
    if !include_execution && headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value == &tag)
    {
        authority.recheck_read(tx, scope).await?;
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, tag)]).into_response());
    }
    let expired = row.status == "expired";
    let progress = match runner::State::read(security, &row) {
        Err(_) if expired => None,
        result => result?,
    };
    let graph = management::decode(row.graph.clone())?;
    let execution = if include_execution {
        Some(execution::read(tx, &row, &graph, progress.as_ref()).await?)
    } else {
        None
    };
    let location = run_url(scope, &row.id);
    let outputs = if row.status == "succeeded" && reader.read_outputs {
        progress
            .as_ref()
            .map(|progress| published_results(&graph, progress, &location))
    } else {
        None
    };
    let mut view = RunView {
        id: row.id,
        workflow_version: row.version,
        draft_revision: row.draft_revision,
        status: row.status,
        created_at: row.created_at,
        client_ref: row.client_ref,
        steps: Vec::new(),
        skipped_steps: BTreeSet::new(),
        tools: BTreeMap::new(),
        reuse: None,
        error: None,
        outputs,
        execution,
    };
    if let Some(progress) = progress {
        view.steps = progress.steps;
        view.skipped_steps = progress.skipped;
        view.tools = progress.tools.into_iter().map(|(node, step)| {
            let status = step.into_status(&view.id, &node);
            (node, status)
        }).collect();
        view.reuse = progress.reuse.map(|reuse| RunReuse {
            source_run_id: reuse.source_run_id,
            steps: reuse.completed,
        });
        view.error = progress.error;
    }
    if expired {
        view.error = Some("run_deadline_exceeded".into());
    }
    if reader.key.is_none() {
        if let Some(outputs) = &mut view.outputs {
            for output in outputs.values_mut() {
                if let PublicOutput::Media { download_url, .. } = output {
                    download_url.push_str(&format!("?account_id={}", scope.account));
                }
            }
        }
    }
    authority.recheck_read(tx, scope).await?;
    if include_execution {
        Ok(([(header::CACHE_CONTROL, "private, no-store")], Json(view)).into_response())
    } else {
        Ok(([(header::ETAG, tag)], Json(view)).into_response())
    }
}

pub(super) async fn cancel(
    State(state): State<AppState>,
    Query(query): Query<ReadQuery>,
    Path(path): Path<RunPath>,
    headers: HeaderMap,
    Extension(security): Extension<Arc<Security>>,
) -> ApiResult<StatusCode> {
    let access = AccessInput {
        pool: &state.pool,
        security: &security,
        headers: &headers,
        project: &path.project,
        workflow: &path.workflow,
    };
    let auth = access.session(&state).await?;
    let reader = access
        .reader(auth.as_ref(), query, Permission::Cancel)
        .await?;
    let scope = access.scope(&reader.account);
    let authority = reader.authority(auth.as_ref())?;
    let kind = WriteKind::Cancellation;
    async {
        let mut cancellation = kind.begin(&state.pool, scope.account).await?;
        let tx = cancellation.transaction();
        authority.lock_subject(tx, scope, invalid_credential).await?;
        let outcome = db::cancel_run(
            tx,
            db::CancelRun {
                scope,
                id: &path.run,
                actor: reader.actor(),
            },
        )
        .await?;
        if let db::CancelOutcome::Canceled { client_ref } = &outcome {
            gateway_requests::cancel_workflow_children(
                tx,
                RequestScope { account: scope.account, project: scope.project, client_ref: client_ref.as_deref() },
                scope.workflow,
                &path.run,
            )
            .await?;
        }
        authority.lock_write(tx, scope, Permission::Cancel, false).await?;
        match outcome {
            db::CancelOutcome::Canceled { .. } => {
                cancellation.commit().await?;
                Ok(StatusCode::NO_CONTENT)
            }
            db::CancelOutcome::Finished => Err(ApiError::Conflict("the run has already finished".into())),
            db::CancelOutcome::Missing => Err(management::missing()),
        }
    }.await.map_err(|error| kind.backpressure(error))
}

pub(super) async fn asset(
    State(state): State<AppState>,
    Query(query): Query<ReadQuery>,
    Path(path): Path<AssetPath>,
    headers: HeaderMap,
    Extension(security): Extension<Arc<Security>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    Extension(downloads): Extension<artifacts::DownloadCapacity>,
) -> ApiResult<Response> {
    let access = AccessInput {
        pool: &state.pool,
        security: &security,
        headers: &headers,
        project: &path.project,
        workflow: &path.workflow,
    };
    let auth = access.session(&state).await?;
    let reader = access
        .reader(auth.as_ref(), query, Permission::Outputs)
        .await?;
    let scope = access.scope(&reader.account);
    let authority = reader.authority(auth.as_ref())?;
    let row = content_read(&state.pool, async |connection| {
        db::find_run(connection, scope, &path.run).await?
            .filter(|row| row.status == "succeeded" && reader.can_read(row))
            .ok_or_else(management::missing)
    }).await?;
    let graph = management::decode(row.graph.clone())?;
    let progress = runner::State::read(&security, &row)?.ok_or_else(management::missing)?;
    let response = match graph
        .outputs
        .get(&path.name)
        .and_then(|source| progress.outputs.get(source))
    {
        Some(Output::Image { request_id } | Output::Video { request_id } | Output::Audio { request_id }) => {
            artifacts::download_workflow_output(
                artifacts::ScopedDownload {
                    pool: &state.pool,
                    scope: runner::scope(&row),
                    runtime: providers.as_deref(),
                    request: request_id,
                    slot: 0,
                },
                &downloads,
            )
            .await
        }
        Some(Output::Tool { node, .. }) => {
            let permit = downloads.tool()?;
            super::tool_execution::download(&state.pool, &security, &row, node, &path.name, permit).await
        }
        _ => return Err(management::missing()),
    };
    let capacity = LockingRead::Content;
    capacity.within_deadline(async {
        let mut read = capacity.begin(&state.pool).await?;
        let tx = read.transaction();
        authority.lock_subject(tx, scope, invalid_credential).await?;
        authority.lock_write(tx, scope, Permission::Outputs, false).await?;
        if !db::output_available(&mut **tx, scope, &path.run, row.revision, reader.actor()).await? {
            return Err(management::missing());
        }
        read.finish().await?;
        Ok(())
    }).await?;
    response
}

pub(super) async fn contract(
    State(state): State<AppState>,
    Query(query): Query<ReadQuery>,
    Path(path): Path<WorkflowPath>,
    headers: HeaderMap,
    Extension(security): Extension<Arc<Security>>,
) -> ApiResult<Response> {
    let access = AccessInput {
        pool: &state.pool,
        security: &security,
        headers: &headers,
        project: &path.project,
        workflow: &path.workflow,
    };
    let auth = access.session(&state).await?;
    let reader = access
        .reader(auth.as_ref(), query, Permission::Submit)
        .await?;
    let scope = access.scope(&reader.account);
    let row = db::find_workflow(&state.pool, scope)
        .await?
        .ok_or_else(management::missing)?;
    let version = row.active_version.ok_or_else(management::missing)?;
    let graph = management::decode(
        db::find_version(&state.pool, scope, version)
            .await?
            .ok_or_else(management::missing)?
            .graph,
    )?;
    let endpoint = format!("/v1/projects/{}/workflow-endpoints/{}", path.project, path.workflow);
    Ok(Json(super::contract::document(&graph, &endpoint, version)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateApp {
    name: String,
    scopes: Vec<Permission>,
    days: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rotate {
    days: i32,
}

#[derive(Serialize)]
pub(super) struct IssuedKey {
    app_id: WorkflowAppId,
    key_id: WorkflowKeyId,
    secret: String,
    expires_at: DateTime<Utc>,
}

struct Issue<'a> {
    scope: db::Scope<'a>,
    security: &'a Security,
    actor: &'a str,
    app: WorkflowAppId,
    days: i32,
}

async fn issue(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    args: Issue<'_>,
) -> ApiResult<IssuedKey> {
    if !(1..=90).contains(&args.days) {
        return Err(ApiError::BadRequest(
            "set an expiration between 1 and 90 days".into(),
        ));
    }
    let mut random = [0u8; 32];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| runner::unavailable())?;
    let encoded = hex::encode(random);
    let secret = format!("{KEY_PREFIX}{encoded}");
    let key_id = WorkflowKeyId::generate();
    let expires_at = db::insert_key(
        &mut **tx,
        db::NewKey {
            scope: args.scope,
            id: &key_id,
            app: &args.app,
            hash: &args.security.digest(encoded.as_bytes()),
            prefix: &secret[..KEY_PREFIX.len() + 8],
            days: args.days,
            actor: args.actor,
        },
    )
    .await?
    .ok_or_else(management::missing)?;
    Ok(IssuedKey {
        app_id: args.app,
        key_id,
        secret,
        expires_at,
    })
}

pub(super) async fn keys(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ConsoleQuery>,
    Path(path): Path<WorkflowPath>,
) -> ApiResult<Json<Vec<db::AppKey>>> {
    let project = Project {
        pool: &state.pool,
        auth: &auth,
        query: &query,
        project: &path.project,
    };
    project.authorize(true).await?;
    Ok(Json(
        db::list_keys(&state.pool, project.scope(&path.workflow)).await?,
    ))
}

pub(super) async fn create_app(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ConsoleQuery>,
    Path(path): Path<WorkflowPath>,
    Extension(security): Extension<Arc<Security>>,
    Json(mut input): Json<CreateApp>,
) -> ApiResult<(StatusCode, Json<IssuedKey>)> {
    let project = Project {
        pool: &state.pool,
        auth: &auth,
        query: &query,
        project: &path.project,
    };
    project.authorize(true).await?;
    let name = input.name.trim();
    input.scopes.sort();
    input.scopes.dedup();
    if name.is_empty() || name.len() > 80 || input.scopes.is_empty() {
        return Err(ApiError::BadRequest(
            "supply a name and at least one scope".into(),
        ));
    }
    let mut tx = state.pool.begin().await?;
    let scope = project.scope(&path.workflow);
    project.lock_subject(&mut tx).await?;
    db::lock_workflow(&mut *tx, scope)
        .await?
        .ok_or_else(management::missing)?;
    let app = WorkflowAppId::generate();
    let actor = auth.user.id.as_str();
    let scopes = input
        .scopes
        .into_iter()
        .map(|permission| permission.value().to_owned())
        .collect::<Vec<_>>();
    db::insert_app(
        &mut *tx,
        db::NewApp {
            scope,
            id: &app,
            name,
            scopes: &scopes,
            actor,
        },
    )
    .await?;
    let key = issue(
        &mut tx,
        Issue {
            scope,
            security: &security,
            actor,
            app,
            days: input.days,
        },
    )
    .await?;
    project.lock_write(&mut tx, true).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(key)))
}

pub(super) async fn rotate(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ConsoleQuery>,
    Path((project, workflow, app)): Path<(GatewayProjectId, WorkflowId, WorkflowAppId)>,
    Extension(security): Extension<Arc<Security>>,
    Json(input): Json<Rotate>,
) -> ApiResult<(StatusCode, Json<IssuedKey>)> {
    let project = Project {
        pool: &state.pool,
        auth: &auth,
        query: &query,
        project: &project,
    };
    project.authorize(true).await?;
    let mut tx = state.pool.begin().await?;
    project.lock_subject(&mut tx).await?;
    let key = issue(
        &mut tx,
        Issue {
            scope: project.scope(&workflow),
            security: &security,
            actor: auth.user.id.as_str(),
            app,
            days: input.days,
        },
    )
    .await?;
    project.lock_write(&mut tx, true).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(key)))
}

pub(super) async fn revoke(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<ConsoleQuery>,
    Path((project, workflow, key)): Path<(GatewayProjectId, WorkflowId, WorkflowKeyId)>,
) -> ApiResult<StatusCode> {
    let project = Project {
        pool: &state.pool,
        auth: &auth,
        query: &query,
        project: &project,
    };
    project.authorize(true).await?;
    let mut tx = state.pool.begin().await?;
    project.lock_subject(&mut tx).await?;
    if !db::revoke_key(&mut *tx, project.scope(&workflow), &key).await? {
        return Err(management::missing());
    }
    project.lock_write(&mut tx, true).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
