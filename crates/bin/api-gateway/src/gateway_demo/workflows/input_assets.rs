use std::collections::BTreeSet;

use db_queries::{gateway_requests::{artifacts as stored, RequestScope}, workflows as db};
use ids::GatewayRequestId;

use super::super::{artifacts::{self, ScopedDownload}, operation_assets::WorkflowAssetOrigin};
use super::graph::{Graph, InputValues, MediaReference, Output, Value};
use super::{management, runner::{self, Runtime}, tool_execution, tool_plugins::upload_kind, Security};
use crate::error::{ApiError, ApiResult};

#[derive(Clone, Copy)]
pub(super) struct Authority<'a> {
    pub scope: db::Scope<'a>,
    pub actor: &'a str,
    pub client_ref: Option<&'a str>,
    pub published: bool,
}

impl Authority<'_> {
    fn request_scope(&self) -> RequestScope<'_> {
        RequestScope {
            account: self.scope.account,
            project: self.scope.project,
            client_ref: self.client_ref.or_else(|| self.published.then_some(self.actor)),
        }
    }

    fn check(&self, reference: &MediaReference) -> ApiResult<()> {
        match (self.published, reference) {
            (false, MediaReference::Artifact { .. }) | (true, MediaReference::WorkflowOutput { .. }) => Ok(()),
            (true, _) => Err(ApiError::Forbidden("workflow applications must use a named workflow output".into())),
            (false, _) => Err(ApiError::BadRequest("use an artifact request ID and slot for a draft run".into())),
        }
    }
}

enum Source {
    Native { request: GatewayRequestId, slot: i16 },
    Tool { node: String },
}

fn unavailable() -> ApiError {
    ApiError::NotFound("workflow input artifact is unavailable".into())
}

async fn source<'e>(
    exec: impl sqlx::PgExecutor<'e>, security: &Security, authority: Authority<'_>, reference: &MediaReference,
) -> ApiResult<(Source, Option<db::Run>)> {
    authority.check(reference)?;
    match reference {
        MediaReference::Artifact { request_id, slot } => {
            Ok((Source::Native { request: request_id.clone(), slot: *slot }, None))
        }
        MediaReference::WorkflowOutput { run_id, output } => {
            let row = db::find_run(exec, authority.scope, run_id).await?
                .filter(|row| row.version.is_some() && row.status == "succeeded"
                    && row.actor_id == authority.actor && row.client_ref.as_deref() == authority.client_ref)
                .ok_or_else(unavailable)?;
            let graph = management::decode(row.graph.clone())?;
            let checkpoint = runner::State::read(security, &row)?.ok_or_else(unavailable)?;
            let artifact = match graph.outputs.get(output).and_then(|node| checkpoint.outputs.get(node)) {
                Some(Output::Image { request_id } | Output::Video { request_id } | Output::Audio { request_id }) => {
                    Source::Native { request: request_id.clone(), slot: 0 }
                }
                Some(Output::Tool { node, .. }) => Source::Tool { node: node.clone() },
                _ => return Err(unavailable()),
            };
            Ok((artifact, Some(row)))
        }
    }
}

pub(super) async fn validate(
    tx: &mut sqlx::PgConnection, security: &Security, authority: Authority<'_>, graph: &Graph,
    inputs: &InputValues, required: Option<&BTreeSet<&str>>,
) -> ApiResult<()> {
    for (name, value) in inputs {
        let Value::MediaReference(reference) = value else { continue; };
        if required.is_some_and(|fields| !fields.contains(name.as_str())) {
            continue;
        }
        let (asset, run) = source(&mut *tx, security, authority, reference).await?;
        let content_type = match asset {
            Source::Native { request, slot } => stored::input_metadata(&mut *tx, authority.request_scope(), &request, slot)
                .await?.map(|record| record.content_type),
            Source::Tool { node } => {
                let run = run.as_ref().ok_or_else(unavailable)?;
                db::tool_artifact_type(&mut *tx, &run.id, &node).await?
            }
        }.ok_or_else(unavailable)?;
        if !upload_kind(&content_type).is_some_and(|kind| graph.inputs[name].kind.accepts(kind)) {
            return Err(ApiError::BadRequest(format!("Use a compatible media artifact for {name}.")));
        }
    }
    Ok(())
}

pub(super) async fn read(
    runtime: &Runtime, row: &db::Run, reference: &MediaReference,
) -> ApiResult<((Vec<u8>, String, String), WorkflowAssetOrigin)> {
    let authority = Authority {
        scope: db::Scope { account: &row.account_id, project: &row.project_id, workflow: &row.workflow_id },
        actor: &row.actor_id,
        client_ref: row.client_ref.as_deref(),
        published: row.version.is_some(),
    };
    let (source, prior) = source(&runtime.pool, &runtime.security, authority, reference).await?;
    let (bytes, origin) = match source {
        Source::Native { request, slot } => {
            let bytes = artifacts::read_input_verified(ScopedDownload {
                pool: &runtime.pool, scope: authority.request_scope(), runtime: runtime.providers.as_deref(),
                request: &request, slot,
            }).await?;
            (bytes, WorkflowAssetOrigin::Artifact { request_id: request, slot })
        }
        Source::Tool { node } => {
            let source_run = prior.as_ref().ok_or_else(unavailable)?;
            let bytes = tool_execution::read_artifact(&runtime.pool, &runtime.security, source_run, &node).await?;
            (bytes, WorkflowAssetOrigin::ToolOutput { run_id: source_run.id.clone(), node })
        }
    };
    if let Some(prior) = prior {
        if !db::output_available(&runtime.pool, authority.scope, &prior.id, prior.revision, Some(authority.actor)).await? {
            return Err(unavailable());
        }
    }
    Ok((bytes, origin))
}
