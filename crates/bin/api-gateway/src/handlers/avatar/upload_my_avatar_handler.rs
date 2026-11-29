//! `POST /v1/auth/avatar` — upload/replace the custom avatar, with an optional crop.
//!
//! Uploads store TWO immutable `user_avatar_files` rows: the original as received, and a baked
//! 512×512 display crop linked through `original_user_avatar_file_id`; the display pointer
//! (`user_avatars.custom_file_id`) references the baked row.

use std::io::Cursor;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::Json;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use utoipa::IntoParams;

use bucket_client::UploadBytesArgs;
use bucket_paths::{mint_bucket_hash, object_key, BucketFolder, ObjectKeyParts};
use db_queries::{user_avatar_files, user_avatars};
use enums::AvatarFileSource;

use super::support::{avatar_response, AvatarResponse};
use crate::error::{ApiError, ApiResult};
use crate::image_input;
use crate::middleware::AuthContext;
use crate::state::AppState;

/// Display size of the baked avatar crop.
const AVATAR_SIZE: u32 = 512;

/// Optional crop rect in SOURCE-image pixels. A square viewport's crop rect encodes zoom +
/// translate: zooming in shrinks `crop_size`, panning moves `crop_x`/`crop_y`. All three come
/// together or not at all; without them we center-crop the largest square.
#[derive(Debug, Deserialize, IntoParams)]
pub struct CropParams {
  pub crop_x: Option<u32>,
  pub crop_y: Option<u32>,
  pub crop_size: Option<u32>,
}

/// Decodes, optionally crops, bakes a 512×512 PNG, uploads original + baked to R2, records both
/// `user_avatar_files` rows, and points the display at the baked crop.
#[utoipa::path(
  post, path = "/v1/auth/avatar",
  tag = "avatar",
  security(("session_cookie" = [])),
  params(CropParams),
  request_body(content = Vec<u8>, content_type = "application/octet-stream",
    description = "Raw image bytes (png/jpeg/webp/gif) — `fetch(url, { body: file })`"),
  responses(
    (status = 200, description = "Uploaded; the new avatar (source + CDN links)", body = AvatarResponse),
    (status = 400, description = "Empty, oversized, undecodable, or unsupported image, or bad crop rect"),
    (status = 503, description = "Image processing is busy", body = crate::error::GatewayError,
      headers(("Retry-After" = u8, description = "Seconds to wait before retrying the upload.")))
  )
)]
pub async fn upload_my_avatar_handler(
  State(state): State<AppState>,
  auth: AuthContext,
  Query(crop): Query<CropParams>,
  body: Bytes,
) -> ApiResult<Json<AvatarResponse>> {
  if body.is_empty() {
    return Err(ApiError::BadRequest("empty upload".into()));
  }

  let (kind, w, h, baked_png) = image_input::process(body.clone(), None, move |kind, image| {
    let (width, height) = (image.width(), image.height());
    Ok((kind, width, height, bake_crop(image, crop)?))
  }).await?;
  let image_input::ImageType { extension: orig_ext, mime: orig_mime } = kind;

  // Inputs are valid — storage is the last gate, so bad requests report 400 even when R2 is off.
  let bucket = state
    .bucket
    .as_ref()
    .ok_or_else(|| ApiError::Internal("avatar storage is not configured on this server".into()))?;

  // Upload both objects (outside the tx; orphans on late failure are harmless — unguessable keys).
  let orig_hash = mint_bucket_hash();
  let baked_hash = mint_bucket_hash();
  let orig_key = object_key(ObjectKeyParts {
    folder: BucketFolder::Avatars,
    hash: &orig_hash,
    prefix: None,
    suffix: None,
    version: None,
    extension: Some(orig_ext),
  });
  let baked_key = object_key(ObjectKeyParts {
    folder: BucketFolder::Avatars,
    hash: &baked_hash,
    prefix: None,
    suffix: Some("_512"),
    version: None,
    extension: Some(".png"),
  });
  bucket
    .upload_bytes(UploadBytesArgs { object_key: &orig_key, bytes: &body, content_type: Some(orig_mime) })
    .await
    .map_err(|e| ApiError::Internal(format!("avatar upload failed: {e}")))?;
  bucket
    .upload_bytes(UploadBytesArgs { object_key: &baked_key, bytes: &baked_png, content_type: Some("image/png") })
    .await
    .map_err(|e| ApiError::Internal(format!("avatar upload failed: {e}")))?;

  // Record both rows + point the display at the baked crop, atomically.
  let mut tx = state.pool.begin().await?;
  let original = user_avatar_files::create_user_avatar_file(
    &mut *tx,
    user_avatar_files::NewUserAvatarFile {
      user_id: &auth.user.id,
      original_user_avatar_file_id: None,
      avatar_source: AvatarFileSource::CustomUpload,
      bucket_hash: &orig_hash,
      content_hash: &hex::encode(Sha256::digest(&body)),
      bucket_suffix: None,
      bucket_extension: orig_ext,
      width: Some(w as i32),
      height: Some(h as i32),
      bytes: body.len() as i64,
    },
  )
  .await?;
  let baked_row = user_avatar_files::create_user_avatar_file(
    &mut *tx,
    user_avatar_files::NewUserAvatarFile {
      user_id: &auth.user.id,
      original_user_avatar_file_id: Some(&original.id),
      avatar_source: AvatarFileSource::CustomUpload,
      bucket_hash: &baked_hash,
      content_hash: &hex::encode(Sha256::digest(&baked_png)),
      bucket_suffix: Some("_512"),
      bucket_extension: ".png",
      width: Some(AVATAR_SIZE as i32),
      height: Some(AVATAR_SIZE as i32),
      bytes: baked_png.len() as i64,
    },
  )
  .await?;
  user_avatars::set_custom_avatar(&mut *tx, &auth.user.id, &baked_row.id).await?;
  tx.commit().await?;

  avatar_response(&state, &auth).await
}

fn bake_crop(image: DynamicImage, crop: CropParams) -> ApiResult<Vec<u8>> {
  let (width, height) = (image.width(), image.height());
  let (x, y, size) = match (crop.crop_x, crop.crop_y, crop.crop_size) {
    (Some(x), Some(y), Some(size)) => {
      if size == 0 || x.saturating_add(size) > width || y.saturating_add(size) > height {
        return Err(ApiError::BadRequest(format!(
          "crop rect ({x},{y}) size {size} is outside the {width}x{height} image"
        )));
      }
      (x, y, size)
    }
    (None, None, None) => {
      let size = width.min(height);
      ((width - size) / 2, (height - size) / 2, size)
    }
    _ => return Err(ApiError::BadRequest("crop_x, crop_y, and crop_size must be supplied together".into())),
  };

  let cropped = if size == width && size == height {
    image
  } else {
    image.crop_imm(x, y, size, size)
  };
  let baked = cropped.resize_exact(AVATAR_SIZE, AVATAR_SIZE, FilterType::Lanczos3);
  let mut bytes = Cursor::new(Vec::new());
  baked.write_to(&mut bytes, ImageFormat::Png)
    .map_err(|e| ApiError::Internal(format!("could not encode avatar: {e}")))?;
  Ok(bytes.into_inner())
}
