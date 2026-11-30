use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{
    header::{CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS},
    HeaderMap, HeaderValue,
};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use db_queries::gateway_requests::artifacts::{self as db_artifacts, ArtifactData, NewArtifact};
use ids::GatewayRequestId;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::access::{self, GatewayCaller, Permission, ScopeQuery};
use super::archive_blobs::{BAD_OBJECT, IO_ERROR};
use super::artifact_storage::ArtifactStorage;
use super::catalog::digest;
use super::handlers::parse_request_id;
use super::providers::ProviderRuntime;
use super::read_capacity::input_asset_read;
use super::response_bytes;
use super::sealed::SealedKeyRing;
use super::SHA256_HEADER;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

pub(super) const PNG: &str = "image/png";
pub(super) const MP4: &str = "video/mp4";
pub(super) const WAV: &str = "audio/wav";
pub(super) const GLB: &str = "model/gltf-binary";
pub(super) const MAX_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_VIDEO_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_AUDIO_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_MESH_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct DownloadCapacity {
    warm: Arc<Semaphore>,
    tools: Arc<Semaphore>,
}

impl DownloadCapacity {
    pub(super) fn new() -> Self {
        Self {
            // A request can publish up to eight images.
            warm: Arc::new(Semaphore::new(8)),
            // Workflow tool outputs can be up to 32 MiB each.
            tools: Arc::new(Semaphore::new(2)),
        }
    }

    fn acquire(slots: &Arc<Semaphore>) -> ApiResult<OwnedSemaphorePermit> {
        Arc::clone(slots).try_acquire_owned().map_err(|_| ApiError::ArtifactDownloadCapacity)
    }

    pub(super) fn tool(&self) -> ApiResult<OwnedSemaphorePermit> {
        Self::acquire(&self.tools)
    }
}

pub(super) struct FetchedImage {
    pub slot: i16,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
}

pub(super) struct FetchedVideo {
    pub width: u32,
    pub height: u32,
    pub duration_ms: u32,
    pub bytes: Vec<u8>,
}

pub(super) struct FetchedAudio {
    pub duration_ms: u32,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bytes: Vec<u8>,
}

pub(super) struct FetchedMesh {
    pub mesh_count: usize,
    pub primitive_count: usize,
    pub bytes: Vec<u8>,
}

pub(super) enum FetchedMedia {
    Images(Vec<FetchedImage>),
    Video(FetchedVideo),
    Audio(FetchedAudio),
    Mesh(FetchedMesh),
    Structured(super::plugin_inference::StructuredResult),
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
#[serde(untagged)]
pub enum MediaResult {
    Images { images: Vec<MediaOutput> },
    Video { video: MediaOutput },
    Audio { audio: AudioOutput },
    Mesh { mesh: MeshOutput },
    Structured { inference: super::plugin_inference::StructuredResult },
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
pub struct MediaOutput {
    #[serde(flatten)]
    file: ArtifactOutput,
    width: u32,
    height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u32>,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
pub struct AudioOutput {
    #[serde(flatten)]
    file: ArtifactOutput,
    duration_ms: u32,
    sample_rate_hz: u32,
    channels: u16,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
pub struct MeshOutput {
    #[serde(flatten)]
    file: ArtifactOutput,
    mesh_count: usize,
    primitive_count: usize,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
struct ArtifactOutput {
    url: String,
    content_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact: Option<ArtifactRef>,
}

#[derive(Deserialize, Serialize, utoipa::ToSchema)]
struct ArtifactRef {
    slot: i16,
    byte_length: i32,
    sha256: String,
}

fn binding(request: &str, slot: i16, content_type: &str, sha256: &str) -> String {
    format!("{request}/{slot}/{content_type}/{sha256}")
}

pub(super) async fn prepare(
    pool: &db::PgPool,
    storage: Option<&ArtifactStorage>,
    cipher: &SealedKeyRing,
    request: &GatewayRequestId,
    media: FetchedMedia,
) -> Option<(MediaResult, Vec<NewArtifact>)> {
    match media {
        FetchedMedia::Images(images) => {
            let mut outputs = Vec::with_capacity(images.len());
            let mut stored = Vec::with_capacity(images.len());
            for image in images {
                let (file, mut row) =
                    store_file(pool, storage, cipher, request, image.slot, PNG, image.bytes).await?;
                row.image_dimensions = Some((i32::try_from(image.width).ok()?, i32::try_from(image.height).ok()?));
                outputs.push(MediaOutput {
                    file,
                    width: image.width,
                    height: image.height,
                    duration_ms: None,
                });
                stored.push(row);
            }
            Some((MediaResult::Images { images: outputs }, stored))
        }
        FetchedMedia::Video(video) => {
            let (file, row) = store_file(pool, storage, cipher, request, 0, MP4, video.bytes).await?;
            let video = MediaOutput {
                file,
                width: video.width,
                height: video.height,
                duration_ms: Some(video.duration_ms),
            };
            Some((MediaResult::Video { video }, vec![row]))
        }
        FetchedMedia::Audio(audio) => {
            let (file, row) = store_file(pool, storage, cipher, request, 0, WAV, audio.bytes).await?;
            let audio = AudioOutput {
                file,
                duration_ms: audio.duration_ms,
                sample_rate_hz: audio.sample_rate_hz,
                channels: audio.channels,
            };
            Some((MediaResult::Audio { audio }, vec![row]))
        }
        FetchedMedia::Mesh(mesh) => {
            let (file, row) = store_file(pool, storage, cipher, request, 0, GLB, mesh.bytes).await?;
            let mesh = MeshOutput {
                file,
                mesh_count: mesh.mesh_count,
                primitive_count: mesh.primitive_count,
            };
            Some((MediaResult::Mesh { mesh }, vec![row]))
        }
        FetchedMedia::Structured(inference) => Some((MediaResult::Structured { inference }, Vec::new())),
    }
}

async fn store_file(
    pool: &db::PgPool,
    storage: Option<&ArtifactStorage>,
    cipher: &SealedKeyRing,
    request: &GatewayRequestId,
    slot: i16,
    content_type: &'static str,
    bytes: Vec<u8>,
) -> Option<(ArtifactOutput, NewArtifact)> {
    let sha256 = digest(&bytes);
    let byte_length = i32::try_from(bytes.len()).ok()?;
    let payload = cipher.seal(
        &binding(request.as_str(), slot, content_type, &sha256),
        bytes,
    )?;
    let data = match storage {
        Some(storage) => match storage.write(pool, request, payload).await {
            Ok(data) => data,
            Err(_) => {
                tracing::warn!("artifact storage write deferred");
                return None;
            }
        },
        None => ArtifactData::Inline(payload),
    };
    let file = ArtifactOutput {
        url: format!("/v1/requests/{request}/artifacts/{slot}"),
        content_type: content_type.into(),
        artifact: Some(ArtifactRef {
            slot,
            byte_length,
            sha256: sha256.clone(),
        }),
    };
    Some((
        file,
        NewArtifact {
            slot,
            content_type,
            byte_length,
            sha256,
            image_dimensions: None,
            data,
        },
    ))
}

struct ArtifactBytes;

impl utoipa::PartialSchema for ArtifactBytes {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{KnownFormat, ObjectBuilder, SchemaFormat, Type};
        ObjectBuilder::new()
            .schema_type(Type::String)
            .format(Some(SchemaFormat::KnownFormat(KnownFormat::Binary)))
            .into()
    }
}

impl utoipa::ToSchema for ArtifactBytes {}

#[utoipa::path(
    get, path = "/v1/requests/{id}/artifacts/{slot}", operation_id = "downloadGatewayRequestArtifact", tag = "native",
    security(("project_api_key" = []), ("session_cookie" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Durable request ID."), ("slot" = i16, Path, description = "Zero-based artifact slot."), ScopeQuery),
    responses(
        (status = 200, description = "Verified artifact bytes.",
            content(
                (ArtifactBytes = "image/png"),
                (ArtifactBytes = "video/mp4"),
                (ArtifactBytes = "audio/wav"),
                (ArtifactBytes = "model/gltf-binary"),
            ),
            headers(
                ("Content-Disposition" = String, description = "Suggested download filename."),
                ("X-TokenCraft-Content-Sha256" = String, description = "SHA-256 hash of the returned bytes."),
            )
        ),
        (status = 404, description = "Artifact unavailable, expired, removed, or outside scope.", body = crate::error::GatewayError),
        (status = 503, description = "Artifact download capacity or storage temporarily unavailable.", body = crate::error::GatewayError,
         headers(("Retry-After" = u8, description = "Seconds to wait when download slots are busy."))),
        (status = "default", response = super::RequestErrorResponse),
    ),
)]
pub(super) async fn download(
    State(state): State<AppState>,
    Extension(runtime): Extension<Option<Arc<ProviderRuntime>>>,
    Extension(capacity): Extension<DownloadCapacity>,
    caller: GatewayCaller,
    Query(scope): Query<ScopeQuery>,
    Path((raw, slot)): Path<(String, i16)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let access = access::resolve(&state, caller, scope, Permission::ReadRequests).await?;
    let request = parse_request_id(&raw)?;
    download_for_scope(
        ScopedDownload {
            pool: &state.pool,
            scope: access.scope(),
            runtime: runtime.as_deref(),
            request: &request,
            slot,
        },
        &capacity,
        Some(access::ReadRecheck { state: &state, headers }),
    )
    .await
}

#[derive(Clone, Copy)]
pub(super) struct ScopedDownload<'a> {
    pub pool: &'a db::PgPool,
    pub scope: db_queries::gateway_requests::RequestScope<'a>,
    pub runtime: Option<&'a ProviderRuntime>,
    pub request: &'a GatewayRequestId,
    pub slot: i16,
}

#[derive(Clone, Copy)]
enum ArtifactRead {
    ProjectDownload,
    ClientDownload,
    ReusableInput,
}

pub(super) async fn download_for_scope(
    input: ScopedDownload<'_>,
    capacity: &DownloadCapacity,
    recheck: Option<access::ReadRecheck<'_>>,
) -> ApiResult<Response> {
    let permit = DownloadCapacity::acquire(&capacity.warm)?;
    let (bytes, content_type, sha256) = read_warm_verified(input, ArtifactRead::ProjectDownload, recheck).await?;
    respond(content_type, sha256, response_bytes::from_vec(bytes, permit))
}

pub(super) async fn read_input_verified(input: ScopedDownload<'_>) -> ApiResult<(Vec<u8>, String, String)> {
    match read_warm_verified(input, ArtifactRead::ReusableInput, None).await {
        Err(ApiError::NotFound(_)) => {
            let archived = read_archive_verified(input, ArtifactRead::ReusableInput, None).await?;
            Ok((archived.bytes, archived.content_type, archived.sha256))
        }
        result => result,
    }
}

pub(super) async fn download_workflow_output(
    input: ScopedDownload<'_>,
    capacity: &DownloadCapacity,
) -> ApiResult<Response> {
    let permit = DownloadCapacity::acquire(&capacity.warm)?;
    match read_warm_verified(input, ArtifactRead::ClientDownload, None).await {
        Err(ApiError::NotFound(_)) => {
            drop(permit);
            read_archive_verified(input, ArtifactRead::ClientDownload, None).await?.respond()
        }
        result => {
            let (bytes, content_type, sha256) = result?;
            respond(content_type, sha256, response_bytes::from_vec(bytes, permit))
        }
    }
}

async fn warm_record(
    input: ScopedDownload<'_>, read: ArtifactRead, with_payload: bool,
) -> ApiResult<Option<db_artifacts::Artifact>> {
    let ScopedDownload { pool, scope, request, slot, .. } = input;
    match read {
        ArtifactRead::ProjectDownload => Ok(db_artifacts::read(pool, scope, request, slot, with_payload).await?),
        ArtifactRead::ClientDownload => Ok(db_artifacts::read_for_input(pool, scope, request, slot, with_payload).await?),
        ArtifactRead::ReusableInput => input_asset_read(pool, async |connection| {
            Ok(db_artifacts::read_for_input(connection, scope, request, slot, with_payload).await?)
        }).await,
    }
}

async fn read_warm_verified(
    input: ScopedDownload<'_>,
    read: ArtifactRead,
    recheck: Option<access::ReadRecheck<'_>>,
) -> ApiResult<(Vec<u8>, String, String)> {
    let ScopedDownload { pool, scope, runtime, request, slot } = input;
    let missing = || ApiError::NotFound("request artifact is unavailable or expired".into());
    let runtime = runtime.ok_or_else(missing)?;
    let mut artifact = warm_record(input, read, true).await?.ok_or_else(missing)?;
    let invalid = || ApiError::Internal("could not verify stored artifact".into());
    let plain = warm_payload(pool, request, runtime.artifact_storage.as_deref(), &mut artifact)
        .await
        .map_err(|code| if code == BAD_OBJECT {
            invalid()
        } else {
            ApiError::ServiceUnavailable("stored artifact is unavailable".into())
        })
        .and_then(|payload| {
            verify_payload(
                runtime, request, slot, &artifact.content_type, artifact.byte_length, &artifact.sha256, &payload,
            ).ok_or_else(invalid)
        });
    // Confirm current access and retention after the storage read.
    let renewed = match recheck {
        Some(check) => Some(check.authorize(scope, Permission::ReadRequests).await?),
        None => None,
    };
    let current_scope = renewed.as_ref().map_or(scope, access::Access::scope);
    let current = warm_record(ScopedDownload { scope: current_scope, ..input }, read, false)
        .await?.ok_or_else(missing)?;
    if current.sha256 != artifact.sha256 || current.byte_length != artifact.byte_length
        || current.content_type != artifact.content_type
    {
        return Err(missing());
    }
    Ok((plain?, artifact.content_type, artifact.sha256))
}

pub(super) async fn warm_payload(
    pool: &db::PgPool,
    request: &GatewayRequestId,
    storage: Option<&ArtifactStorage>,
    artifact: &mut db_artifacts::Artifact,
) -> Result<Vec<u8>, &'static str> {
    let size = artifact.byte_length as usize + 28;
    match (artifact.payload.take(), &artifact.object_key, &artifact.bucket_key, &artifact.bucket_target) {
        (Some(payload), None, None, None) => Ok(payload),
        (None, Some(key), None, None) => storage.ok_or(BAD_OBJECT)?.read_file(pool, request, key, size).await,
        (None, None, Some(key), Some(target)) => storage.ok_or(IO_ERROR)?.read_bucket(pool, request, key, target, size).await,
        _ => Err(BAD_OBJECT),
    }
}

pub(super) fn verify_payload(
    runtime: &ProviderRuntime,
    request: &GatewayRequestId,
    slot: i16,
    content_type: &str,
    byte_length: i32,
    sha256: &str,
    payload: &[u8],
) -> Option<Vec<u8>> {
    runtime
        .payloads
        .media
        .open(
            &binding(request.as_str(), slot, content_type, sha256),
            payload,
        )
        .filter(|bytes| bytes.len() == byte_length as usize && digest(bytes) == sha256)
}

#[utoipa::path(
    get, path = "/v1/requests/{id}/content/artifacts/{slot}", operation_id = "downloadRetainedArtifact", tag = "native",
    security(("project_api_key" = []), ("session_cookie" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Request ID"), ("slot" = i16, Path, description = "Artifact slot"), ScopeQuery),
    responses((status = 200, description = "Verified archived media", body = ArtifactBytes),
              (status = 409, description = "Object requires storage-side retrieval", body = crate::error::GatewayError),
              (status = 503, description = "Retained artifact download capacity or storage temporarily unavailable.", body = crate::error::GatewayError,
               headers(("Retry-After" = u8, description = "Seconds to wait when download slots are busy."))),
              (status = "default", response = super::RequestErrorResponse)),
)]
pub(crate) async fn download_archived(
    State(state): State<AppState>,
    Extension(runtime): Extension<Option<Arc<ProviderRuntime>>>,
    caller: GatewayCaller,
    Query(scope): Query<ScopeQuery>,
    Path((raw, slot)): Path<(String, i16)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let access = access::resolve(&state, caller, scope, Permission::ReadRequests).await?;
    let request = parse_request_id(&raw)?;
    read_archive_verified(ScopedDownload {
        pool: &state.pool, scope: access.scope(), runtime: runtime.as_deref(), request: &request, slot,
    }, ArtifactRead::ProjectDownload, Some(access::ReadRecheck { state: &state, headers })).await?.respond()
}

struct VerifiedArchive {
    bytes: Vec<u8>,
    content_type: String,
    sha256: String,
    permit: OwnedSemaphorePermit,
}

impl VerifiedArchive {
    fn respond(self) -> ApiResult<Response> {
        respond(self.content_type, self.sha256, response_bytes::from_vec(self.bytes, self.permit))
    }
}

async fn archive_record(
    input: ScopedDownload<'_>, read: ArtifactRead,
) -> ApiResult<Option<db_artifacts::ArchivedArtifact>> {
    let ScopedDownload { pool, scope, request, slot, .. } = input;
    match read {
        ArtifactRead::ProjectDownload => Ok(db_artifacts::read_archived(pool, scope, request, slot).await?),
        ArtifactRead::ClientDownload => Ok(db_artifacts::read_archived_for_input(pool, scope, request, slot).await?),
        ArtifactRead::ReusableInput => input_asset_read(pool, async |connection| {
            Ok(db_artifacts::read_archived_for_input(connection, scope, request, slot).await?)
        }).await,
    }
}

async fn read_archive_verified(
    input: ScopedDownload<'_>, read: ArtifactRead, recheck: Option<access::ReadRecheck<'_>>,
) -> ApiResult<VerifiedArchive> {
    let ScopedDownload { scope, runtime, request, slot, .. } = input;
    let missing = || ApiError::NotFound("archived artifact is unavailable or expired".into());
    let invalid = || ApiError::Internal("could not verify archived artifact".into());
    let runtime = runtime.ok_or_else(missing)?;
    let record = archive_record(input, read).await?.ok_or_else(missing)?;
    let store = runtime.content_archive.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable("retained content storage is unavailable".into())
    })?;
    let permit = store.download_slot(&record.target)?;
    let plain = store
        .read_artifact(&record.target, request, slot, record.byte_length as usize + 28)
        .await
        .map_err(super::content_history::archive_error)
        .and_then(|payload| {
            if digest(&payload) != record.archive_sha256 {
                return Err(invalid());
            }
            verify_payload(
                runtime, request, slot, &record.content_type, record.byte_length, &record.sha256, &payload,
            )
            .ok_or_else(invalid)
        });
    let renewed = match recheck {
        Some(check) => Some(check.authorize(scope, Permission::ReadRequests).await?),
        None => None,
    };
    let current_scope = renewed.as_ref().map_or(scope, access::Access::scope);
    let current = archive_record(ScopedDownload { scope: current_scope, ..input }, read)
        .await?.ok_or_else(missing)?;
    if current.target != record.target || current.archive_sha256 != record.archive_sha256
        || current.sha256 != record.sha256 || current.byte_length != record.byte_length
        || current.content_type != record.content_type
    {
        return Err(missing());
    }
    Ok(VerifiedArchive { bytes: plain?, content_type: record.content_type, sha256: record.sha256, permit })
}

fn respond(content_type: String, sha256: String, plain: Bytes) -> ApiResult<Response> {
    let invalid = || ApiError::Internal("could not verify stored artifact".into());
    let mut headers = HeaderMap::new();
    let (content_type, disposition) = match content_type.as_str() {
        PNG => (PNG, "attachment; filename=\"tokencraft-image.png\""),
        MP4 => (MP4, "attachment; filename=\"tokencraft-video.mp4\""),
        WAV => (WAV, "attachment; filename=\"tokencraft-audio.wav\""),
        GLB => (GLB, "attachment; filename=\"tokencraft-mesh.glb\""),
        _ => return Err(invalid()),
    };
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CONTENT_DISPOSITION, HeaderValue::from_static(disposition));
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        SHA256_HEADER,
        HeaderValue::from_str(&sha256).map_err(|_| invalid())?,
    );
    Ok((headers, plain).into_response())
}

impl MediaResult {
    pub(super) fn archived_urls(&mut self, request: &GatewayRequestId) {
        match self {
            Self::Images { images } => images
                .iter_mut()
                .for_each(|image| image.file.archive_url(request)),
            Self::Video { video } => video.file.archive_url(request),
            Self::Audio { audio } => audio.file.archive_url(request),
            Self::Mesh { mesh } => mesh.file.archive_url(request),
            Self::Structured { .. } => {}
        }
    }
}

impl ArtifactOutput {
    fn archive_url(&mut self, request: &GatewayRequestId) {
        if let Some(file) = &self.artifact {
            self.url = format!("/v1/requests/{request}/content/artifacts/{}", file.slot);
        }
    }
}
