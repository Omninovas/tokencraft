//! `POST /v1/files` stores an account image in R2 under `uploads/` and returns its file ID
//! and public CDN URL.

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::{IntoParams, ToSchema};

use bucket_client::UploadBytesArgs;
use bucket_paths::{cdn_url, mint_bucket_hash, object_key, BucketFolder, ObjectKeyParts};
use db_queries::files;
use ids::{AccountId, FileId};

use crate::error::{ApiError, ApiResult};
use crate::image_input;
use crate::middleware::AuthContext;
use crate::state::AppState;

/// 30 MiB — comfortably above the providers' input limits.
const MAX_UPLOAD_BYTES: usize = 30 * 1024 * 1024;

#[derive(Debug, Deserialize, IntoParams)]
pub struct UploadFileParams {
  /// The account that owns the upload.
  pub account_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UploadFileResponse {
  /// ID of the stored account file.
  #[schema(value_type = String, example = "file_01k0…")]
  pub file_id: FileId,
  /// Public CDN URL of the stored object.
  pub cdn_url: String,
  pub mime: String,
  pub bytes: i64,
  pub width: u32,
  pub height: u32,
}

/// Raw image bytes in the body (png/jpeg/webp/gif) — `fetch(url, { body: file })`.
#[utoipa::path(
  post, path = "/v1/files",
  tag = "files",
  security(("session_cookie" = [])),
  params(UploadFileParams),
  request_body(content = Vec<u8>, content_type = "application/octet-stream",
    description = "Raw image bytes (png/jpeg/webp/gif)"),
  responses(
    (status = 200, description = "Stored image with its file ID and public CDN URL", body = UploadFileResponse),
    (status = 400, description = "Empty, oversized, undecodable, or unsupported image"),
    (status = 404, description = "Unknown account, or the caller is not a member"),
    (status = 503, description = "Image processing is busy", body = crate::error::GatewayError,
      headers(("Retry-After" = u8, description = "Seconds to wait before retrying the upload.")))
  )
)]
pub async fn upload_file_handler(
  State(state): State<AppState>,
  auth: AuthContext,
  Query(params): Query<UploadFileParams>,
  body: Bytes,
) -> ApiResult<Json<UploadFileResponse>> {
  let account_id: AccountId =
    params.account_id.parse().map_err(|_| ApiError::BadRequest("invalid account id".into()))?;
  db_queries::members::find_active_membership(&state.pool, &account_id, &auth.user.id)
    .await?
    .ok_or_else(|| ApiError::NotFound("account not found".into()))?;

  if body.is_empty() {
    return Err(ApiError::BadRequest("empty upload".into()));
  }
  if body.len() > MAX_UPLOAD_BYTES {
    return Err(ApiError::BadRequest(format!("upload exceeds {} MiB", MAX_UPLOAD_BYTES / (1024 * 1024))));
  }

  let (kind, width, height) = image_input::process(body.clone(), None, |kind, image| {
    Ok((kind, image.width(), image.height()))
  }).await?;
  let image_input::ImageType { extension, mime } = kind;

  let bucket = state
    .bucket
    .as_ref()
    .ok_or_else(|| ApiError::Internal("upload storage is not configured on this server".into()))?;
  let hash = mint_bucket_hash();
  let key = object_key(ObjectKeyParts {
    folder: BucketFolder::Uploads,
    hash: &hash,
    prefix: None,
    suffix: None,
    version: None,
    extension: Some(extension),
  });
  bucket
    .upload_bytes(UploadBytesArgs { object_key: &key, bytes: &body, content_type: Some(mime) })
    .await
    .map_err(|e| ApiError::Internal(format!("upload failed: {e}")))?;

  let file = files::create_file(
    &state.pool,
    files::NewFile {
      account_id: &account_id,
      purpose: "input",
      origin: "upload",
      bucket_folder: BucketFolder::Uploads.as_str(),
      bucket_hash: &hash,
      bucket_extension: Some(extension),
      mime,
      bytes: body.len() as i64,
      checksum_sha256: &hex::encode(Sha256::digest(&body)),
    },
  )
  .await?;

  Ok(Json(UploadFileResponse {
    file_id: file.id,
    cdn_url: cdn_url(&state.cdn_base_url, &key),
    mime: mime.to_string(),
    bytes: body.len() as i64,
    width,
    height,
  }))
}
