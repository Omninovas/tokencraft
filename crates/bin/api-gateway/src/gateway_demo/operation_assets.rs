use axum::{body::to_bytes, extract::{Path, Query, Request, State}, http::{HeaderMap, StatusCode}, Extension, Json};
use chrono::{DateTime, Utc};
use db_queries::gateway_requests::{artifacts as stored_artifacts, assets as stored_uploads, RequestScope};
use ids::{GatewayAssetId, GatewayRequestId};
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use utoipa::ToSchema;

use super::access::{self, parse_id, Access, GatewayCaller, Permission, ReadRecheck, ScopeQuery};
use super::artifacts::{self, ScopedDownload};
use super::capabilities::{AssetReference, AssetSource, Dimensions, InputKind, InputMetadata, OperationInput, OperationKind};
use super::catalog::digest;
use super::handlers::single_header;
use super::providers::{connector::ConnectorAsset, ProviderRuntime};
use super::read_capacity::{input_asset_read, ReadCapacity};
use super::CLIENT_REF;
use crate::{error::{ApiError, ApiResult}, state::AppState};

const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;
const CHECKSUM: &str = "x-tokencraft-content-sha256";
static UPLOAD_CAPACITY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

#[derive(Serialize, ToSchema)]
pub(super) struct UploadReceipt {
    #[schema(value_type = String)]
    id: GatewayAssetId,
    content_type: String,
    byte_length: i32,
    sha256: String,
    expires_at: DateTime<Utc>,
    /// Verified pixel width, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    image_width: Option<i32>,
    /// Verified pixel height, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    image_height: Option<i32>,
}

#[utoipa::path(
    post, path = "/v1/assets", operation_id = "uploadGenerationAsset", tag = "media",
    summary = "Upload a scoped generation input",
    description = "Send raw asset bytes with a declared type, length and SHA-256. Uploads are private to the project and client.",
    security(("project_api_key" = []), ("session_cookie" = []), ("api_key" = [])),
    params(ScopeQuery,
        ("X-TokenCraft-Client-Ref" = Option<String>, Header, description = "Authorized client reference."),
        ("Content-Length" = usize, Header, description = "Byte length of the original asset."),
        ("X-TokenCraft-Content-Sha256" = String, Header, description = "Lowercase SHA-256 of the original asset.")),
    request_body(content = String, content_type = "application/octet-stream"),
    responses((status = 201, description = "Private asset reference.", body = UploadReceipt),
        (status = "default", response = super::RequestErrorResponse))
)]
pub(super) async fn upload(
    State(state): State<AppState>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    caller: GatewayCaller,
    Query(query): Query<ScopeQuery>,
    request: Request,
) -> ApiResult<(StatusCode, Json<UploadReceipt>)> {
    let access = access::resolve(&state, caller, query, Permission::SubmitRequests).await?;
    let runtime = providers.ok_or_else(|| ApiError::ServiceUnavailable("asset storage is unavailable".into()))?;
    let (parts, body) = request.into_parts();
    let scope = access.for_client(single_header(&parts.headers, CLIENT_REF)?)?;
    let (content_type, byte_length, sha256) = upload_metadata(&parts.headers)?;
    let _permit = UPLOAD_CAPACITY.try_acquire()
        .map_err(|_| ApiError::ServiceUnavailable("asset upload capacity is busy".into()))?;
    let invalid = || ApiError::BadRequest("asset bytes do not match their type, length or digest".into());
    let bytes = tokio::time::timeout(Duration::from_secs(30), to_bytes(body, byte_length))
        .await.map_err(|_| invalid())?.map_err(|_| invalid())?;
    if bytes.len() != byte_length || digest(&bytes) != sha256 {
        return Err(invalid());
    }
    let image_dimensions = if content_type.starts_with("image/") {
        Some(crate::image_input::process(bytes.clone(), Some(content_type.to_owned()), |_, image| {
            Ok((image.width() as i32, image.height() as i32))
        }).await?)
    } else {
        if !super::workflows::asset_matches_type(content_type, &bytes) {
            return Err(invalid());
        }
        None
    };
    let asset_id = GatewayAssetId::generate();
    let field = upload_label(scope, content_type, sha256);
    let payload = runtime.payloads.seal(asset_id.as_str(), &field, bytes.into())
        .ok_or_else(|| ApiError::Internal("could not seal the asset".into()))?;
    let mut tx = state.pool.begin().await?;
    let byte_length = byte_length as i32;
    let (id, expires_at) = stored_uploads::save(&mut tx, stored_uploads::NewAsset {
        scope, id: &asset_id, content_type, byte_length, sha256, image_dimensions, payload: &payload,
    }).await?.ok_or(ApiError::ActiveRequestLimit { retry_after_seconds: None })?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(UploadReceipt {
        id, content_type: content_type.into(), byte_length, sha256: sha256.into(), expires_at,
        image_width: image_dimensions.map(|(width, _)| width),
        image_height: image_dimensions.map(|(_, height)| height),
    })))
}

#[utoipa::path(
    get, path = "/v1/assets/{asset_id}", operation_id = "getGenerationAsset", tag = "media",
    summary = "Read scoped generation asset metadata",
    description = "Return the upload receipt for an unexpired asset in the caller's exact project and client scope. Requires requests:submit.",
    security(("project_api_key" = []), ("session_cookie" = []), ("api_key" = [])),
    params(ScopeQuery,
        ("asset_id" = String, Path, description = "Asset ID from the upload receipt."),
        ("X-TokenCraft-Client-Ref" = Option<String>, Header, description = "Authorized client reference.")),
    responses(
        (status = 200, description = "Private asset metadata.", body = UploadReceipt,
            headers(("Cache-Control" = String, description = "Private, no-store."))),
        (status = 404, description = "Asset unavailable or expired in this scope.", body = crate::error::GatewayError),
        (status = 503, description = "Asset metadata is busy. Retry the same read.", body = crate::error::GatewayError,
            headers(("Retry-After" = u32, description = "Seconds to wait before retrying."))),
        (status = "default", response = super::RequestErrorResponse))
)]
pub(super) async fn metadata(
    State(state): State<AppState>,
    Extension(reads): Extension<ReadCapacity>,
    caller: GatewayCaller,
    Query(query): Query<ScopeQuery>,
    Path(asset_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<UploadReceipt>> {
    let access = access::resolve(&state, caller, query, Permission::SubmitRequests).await?;
    let client_ref = single_header(&headers, CLIENT_REF)?.map(str::to_owned);
    let scope = access.for_client(client_ref.as_deref())?;
    let (id, asset) = reads.routing(&state.pool, async |connection| {
        scoped_upload(connection, scope, &asset_id, false).await
    }).await?;
    ReadRecheck { state: &state, headers }.confirm(scope, Permission::SubmitRequests).await?;
    Ok(Json(UploadReceipt {
        id,
        content_type: asset.content_type,
        byte_length: asset.byte_length,
        sha256: asset.sha256,
        expires_at: asset.expires_at,
        image_width: asset.image_width,
        image_height: asset.image_height,
    }))
}

fn upload_metadata(headers: &HeaderMap) -> ApiResult<(&str, usize, &str)> {
    let invalid = || ApiError::BadRequest("asset upload requires a valid content type, length and SHA-256".into());
    let content_type = single_header(headers, "content-type")?.filter(|mime| {
        [InputKind::SourceImage, InputKind::ReferenceAudio, InputKind::ReferenceVideo, InputKind::Document]
            .into_iter().any(|kind| kind.accepts(mime))
    }).ok_or_else(invalid)?;
    let byte_length = single_header(headers, "content-length")?.and_then(|value| value.parse().ok())
        .filter(|size| (1..=MAX_UPLOAD_BYTES).contains(size)).ok_or_else(invalid)?;
    let sha256 = single_header(headers, CHECKSUM)?
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()))
        .ok_or_else(invalid)?;
    Ok((content_type, byte_length, sha256))
}

fn upload_label(scope: RequestScope<'_>, content_type: &str, sha256: &str) -> String {
    format!("generation-asset/{}/{}/{}/{content_type}/{sha256}", scope.account, scope.project,
        scope.client_ref.unwrap_or_default())
}

fn require_asset_read(access: &Access) -> ApiResult<()> {
    if access.can_read_requests {
        Ok(())
    } else {
        Err(ApiError::Forbidden("reading a prior result requires requests:read".into()))
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct ArtifactInputMetadata {
    content_type: String,
    byte_length: i32,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_width: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_height: Option<i32>,
}

#[utoipa::path(
    get, path = "/v1/requests/{id}/artifacts/{slot}/metadata",
    operation_id = "getGenerationArtifactMetadata", tag = "media",
    summary = "Read metadata for a reusable result artifact",
    description = "Reads metadata for a warm or retained artifact in the exact project and client scope.",
    security(("project_api_key" = []), ("session_cookie" = []), ("api_key" = [])),
    params(ScopeQuery,
        ("id" = String, Path, description = "Source request ID."),
        ("slot" = i16, Path, description = "Artifact slot."),
        ("X-TokenCraft-Client-Ref" = Option<String>, Header, description = "Authorized client reference.")),
    responses((status = 200, description = "Reusable artifact metadata.", body = ArtifactInputMetadata),
        (status = 503, description = "Artifact metadata is busy. Retry the same read.", body = crate::error::GatewayError,
            headers(("Retry-After" = u32, description = "Seconds to wait before retrying."))),
        (status = "default", response = super::RequestErrorResponse))
)]
pub(super) async fn artifact_metadata(
    State(state): State<AppState>,
    Extension(reads): Extension<ReadCapacity>,
    caller: GatewayCaller,
    Query(query): Query<ScopeQuery>,
    Path((raw, slot)): Path<(String, i16)>,
    headers: HeaderMap,
) -> ApiResult<Json<ArtifactInputMetadata>> {
    let access = access::resolve(&state, caller, query, Permission::ReadRequests).await?;
    let client_ref = single_header(&headers, CLIENT_REF)?.map(str::to_owned);
    let scope = access.for_client(client_ref.as_deref())?;
    let id = parse_id(&raw, "asset request_id")?;
    let record = reads.routing(&state.pool, async |connection| {
        input_artifact(connection, scope, &id, slot).await
    }).await?;
    ReadRecheck { state: &state, headers }.confirm(scope, Permission::ReadRequests).await?;
    Ok(Json(ArtifactInputMetadata {
        content_type: record.content_type,
        byte_length: record.byte_length,
        sha256: record.sha256,
        image_width: record.image_width,
        image_height: record.image_height,
    }))
}

async fn input_artifact<'db>(
    executor: impl sqlx::PgExecutor<'db>, scope: RequestScope<'_>, request: &GatewayRequestId, slot: i16,
) -> ApiResult<stored_artifacts::InputArtifactMetadata> {
    stored_artifacts::input_metadata(executor, scope, request, slot).await?
        .ok_or_else(|| ApiError::NotFound("request artifact is unavailable or expired".into()))
}

async fn scoped_upload<'db>(
    executor: impl sqlx::PgExecutor<'db>, scope: RequestScope<'_>, id: &str, with_payload: bool,
) -> ApiResult<(GatewayAssetId, stored_uploads::Asset)> {
    let id = parse_id(id, "asset id")?;
    let record = stored_uploads::read(executor, scope, &id, with_payload).await?
        .ok_or_else(|| ApiError::NotFound("asset is unavailable or expired".into()))?;
    Ok((id, record))
}

pub(super) async fn verify(
    pool: &db::PgPool,
    scope: RequestScope<'_>,
    access: &Access,
    operation: Option<&mut OperationInput>,
) -> ApiResult<()> {
    let Some(operation) = operation.filter(|operation| !operation.assets.is_empty()) else {
        return Ok(());
    };
    operation.validate()?;
    input_asset_read(pool, async |connection| verify_inputs(connection, scope, access, operation).await).await
}

pub(super) async fn verify_in(
    connection: &mut sqlx::PgConnection,
    scope: RequestScope<'_>,
    access: &Access,
    operation: Option<&mut OperationInput>,
) -> ApiResult<()> {
    let Some(operation) = operation.filter(|operation| !operation.assets.is_empty()) else {
        return Ok(());
    };
    operation.validate()?;
    verify_inputs(connection, scope, access, operation).await
}

async fn verify_inputs(
    connection: &mut sqlx::PgConnection,
    scope: RequestScope<'_>,
    access: &Access,
    operation: &mut OperationInput,
) -> ApiResult<()> {
    let mut verified = Vec::new();
    let mut total = 0usize;
    for asset in &operation.assets {
        let (media_type, byte_length, dimensions) = match &asset.source {
            AssetSource::Upload { id } => {
                let (_, upload) = scoped_upload(&mut *connection, scope, id, false).await?;
                (upload.content_type, upload.byte_length, dimensions(upload.image_width, upload.image_height))
            }
            AssetSource::Artifact { request_id, slot } => {
                require_asset_read(access)?;
                let id = parse_id(request_id, "asset request_id")?;
                let artifact = input_artifact(&mut *connection, scope, &id, *slot).await?;
                (artifact.content_type, artifact.byte_length, dimensions(artifact.image_width, artifact.image_height))
            }
        };
        if !asset.kind.accepts(&media_type) {
            return Err(ApiError::BadRequest("asset content type does not match its input role".into()));
        }
        total = total.saturating_add(byte_length as usize);
        if total > MAX_UPLOAD_BYTES {
            return Err(ApiError::BadRequest("operation assets exceed 16 MiB in total".into()));
        }
        verified.push(InputMetadata {
            kind: asset.kind,
            media_type,
            dimensions,
            byte_length: u32::try_from(byte_length)
                .map_err(|_| ApiError::Internal("invalid artifact size".into()))?,
        });
    }
    operation.verified_inputs.extend(verified);
    Ok(())
}

fn dimensions(image_width: Option<i32>, image_height: Option<i32>) -> Option<Dimensions> {
    Some(Dimensions { width: u32::try_from(image_width?).ok()?, height: u32::try_from(image_height?).ok()? })
}

pub(super) async fn read_asset(
    pool: &db::PgPool,
    scope: RequestScope<'_>,
    access: &Access,
    runtime: Option<&ProviderRuntime>,
    asset: &AssetReference,
) -> ApiResult<(Vec<u8>, String, String)> {
    match &asset.source {
        AssetSource::Upload { id } => {
            let (id, mut record) = input_asset_read(pool, async |connection| {
                scoped_upload(connection, scope, id, true).await
            }).await?;
            let field = upload_label(scope, &record.content_type, &record.sha256);
            let invalid = || ApiError::Internal("could not verify stored asset".into());
            let payload = record.payload.take().ok_or_else(invalid)?;
            let bytes = runtime.and_then(|runtime| runtime.payloads.open(id.as_str(), &field, &payload))
                .filter(|plain| plain.len() == record.byte_length as usize && digest(plain) == record.sha256)
                .ok_or_else(invalid)?;
            Ok((bytes, record.content_type, record.sha256))
        }
        AssetSource::Artifact { request_id, slot } => {
            require_asset_read(access)?;
            let request = parse_id(request_id, "asset request_id")?;
            artifacts::read_input_verified(ScopedDownload { pool, scope, runtime, request: &request, slot: *slot }).await
        }
    }
}

#[derive(Default)]
pub(super) struct Attachments {
    pub primary: Option<(&'static str, Vec<u8>)>,
    pub additional: Vec<ConnectorAsset>,
}

impl Attachments {
    fn append(&mut self, operation: OperationKind, role: InputKind, content_type: String, bytes: Vec<u8>) -> ApiResult<()> {
        if !role.accepts(&content_type) {
            return Err(ApiError::BadRequest("the asset type does not match its input role".into()));
        }
        let dedicated = primary_input(operation).filter(|(kind, _)| {
            *kind == role && self.primary.is_none() && content_type == artifacts::PNG
        });
        if let Some((_, purpose)) = dedicated {
            self.primary = Some((purpose, bytes));
        } else {
            self.additional.push(ConnectorAsset::from_bytes(role, content_type, &bytes));
        }
        Ok(())
    }
}

fn primary_input(operation: OperationKind) -> Option<(InputKind, &'static str)> {
    match operation {
        OperationKind::ImageToVideo => Some((InputKind::FirstFrame, "workflow-frame")),
        OperationKind::ImageEdit => Some((InputKind::SourceImage, "source-image")),
        _ => None,
    }
}

pub(super) async fn load_attachments(
    pool: &db::PgPool, scope: RequestScope<'_>, access: &Access,
    runtime: Option<&ProviderRuntime>, operation: Option<&OperationInput>,
) -> ApiResult<Attachments> {
    let mut attachments = Attachments::default();
    let Some(operation) = operation else { return Ok(attachments); };
    for asset in &operation.assets {
        let (bytes, content_type, _) = read_asset(pool, scope, access, runtime, asset).await?;
        attachments.append(operation.kind, asset.kind, content_type, bytes)?;
    }
    if primary_input(operation.kind).is_some_and(|(kind, _)| !operation.assets.iter().any(|asset| asset.kind == kind)) {
        return Err(ApiError::BadRequest("this operation requires a source asset".into()));
    }
    Ok(attachments)
}

/// Inputs resolved by the workflow runner from its private upload and result scopes.
pub(super) struct WorkflowAsset {
    pub role: InputKind,
    pub bytes: Vec<u8>,
    pub media_type: String,
    pub sha256: String,
    pub origin: WorkflowAssetOrigin,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum WorkflowAssetOrigin {
    Upload { upload_id: ids::WorkflowUploadId },
    Artifact { request_id: GatewayRequestId, slot: i16 },
    ToolOutput { run_id: ids::WorkflowRunId, node: String },
}

pub(super) async fn workflow_attachments(
    operation: &mut OperationInput, assets: Vec<WorkflowAsset>,
) -> ApiResult<Attachments> {
    let mut attachments = Attachments::default();
    for asset in assets {
        let byte_length = asset.bytes.len() as u32;
        let png = axum::body::Bytes::from(asset.bytes);
        let dimensions = crate::image_input::process(png.clone(), Some(artifacts::PNG.into()),
            |_, image| Ok(Dimensions { width: image.width(), height: image.height() })).await?;
        operation.verified_inputs.push(InputMetadata {
            kind: asset.role, media_type: artifacts::PNG.to_owned(), byte_length,
            dimensions: Some(dimensions),
        });
        attachments.append(operation.kind, asset.role, artifacts::PNG.into(), png.into())?;
    }
    Ok(attachments)
}
