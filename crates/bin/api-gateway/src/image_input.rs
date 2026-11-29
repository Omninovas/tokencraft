use std::io::Cursor;

use axum::body::Bytes;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use tokio::sync::Semaphore;

use crate::error::{ApiError, ApiResult};

const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 64 * 1024 * 1024;
static IMAGE_SLOTS: Semaphore = Semaphore::const_new(2);

#[derive(Clone, Copy)]
pub(crate) struct ImageType {
    pub mime: &'static str,
    pub extension: &'static str,
}

/// Keep the slot with the blocking work so cancellation cannot increase decode concurrency.
pub(crate) async fn process<T: Send + 'static>(
    bytes: Bytes,
    expected_type: Option<String>,
    process: impl FnOnce(ImageType, DynamicImage) -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    let permit = IMAGE_SLOTS.try_acquire().map_err(|_| ApiError::ImageCapacity)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let (kind, decoded) = decode(&bytes, expected_type.as_deref())?;
        process(kind, decoded)
    })
    .await
    .map_err(|error| ApiError::Internal(format!("image input worker failed: {error}")))?
}

fn decode(bytes: &[u8], expected_type: Option<&str>) -> ApiResult<(ImageType, DynamicImage)> {
    let invalid = || ApiError::BadRequest("image must be a decodable PNG, JPEG, WebP, or GIF within upload limits".into());
    let format = image::guess_format(bytes).map_err(|_| invalid())?;
    let extension = match format {
        ImageFormat::Png => ".png",
        ImageFormat::Jpeg => ".jpg",
        ImageFormat::WebP => ".webp",
        ImageFormat::Gif => ".gif",
        _ => return Err(invalid()),
    };
    let mime = format.to_mime_type();
    if expected_type.is_some_and(|expected| expected != mime) {
        return Err(ApiError::BadRequest("declared media type does not match the image".into()));
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(|_| invalid())?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(invalid());
    }
    limits.reserve(decoder.total_bytes()).map_err(|_| invalid())?;
    decoder.set_limits(limits).map_err(|_| invalid())?;
    let image = DynamicImage::from_decoder(decoder).map_err(|_| invalid())?;
    Ok((ImageType { mime, extension }, image))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_image_formats_retain_their_type_and_dimensions() {
        let original = DynamicImage::new_rgb8(12, 8);
        for (format, mime, extension) in [
            (ImageFormat::Png, "image/png", ".png"),
            (ImageFormat::Jpeg, "image/jpeg", ".jpg"),
            (ImageFormat::WebP, "image/webp", ".webp"),
            (ImageFormat::Gif, "image/gif", ".gif"),
        ] {
            let mut encoded = Cursor::new(Vec::new());
            original.write_to(&mut encoded, format).unwrap();
            let bytes = encoded.into_inner();
            let (kind, decoded) = decode(&bytes, Some(mime)).unwrap();
            assert_eq!((kind.mime, kind.extension), (mime, extension));
            assert_eq!((decoded.width(), decoded.height()), (12, 8));
            assert!(decode(&bytes, Some("image/bmp")).is_err());
        }
    }

    #[tokio::test]
    async fn image_processing_returns_a_retry_hint_at_capacity() {
        let _held = IMAGE_SLOTS.acquire_many(2).await.unwrap();
        let error = process(Bytes::new(), None, |_, _| Ok(())).await.unwrap_err();
        let response = axum::response::IntoResponse::into_response(error);
        assert_eq!(response.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "2");
    }
}
