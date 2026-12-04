use axum::{
    http::header::CACHE_CONTROL,
    response::IntoResponse,
    Extension, Json,
};
use serde::Serialize;
use utoipa::ToSchema;

pub(super) fn private_features_disabled() -> bool {
    std::env::var("TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS").as_deref() == Ok("true")
}

#[derive(Clone, Copy, Serialize, ToSchema)]
pub(super) struct Features {
    pub(super) byok: bool,
    pub(super) workflows: bool,
}

#[utoipa::path(
    get, path = "/v1/features", operation_id = "getGatewayFeatures", tag = "native",
    responses((status = 200, description = "Availability of optional gateway features.", body = Features)),
)]
pub(super) async fn capabilities(Extension(features): Extension<Features>) -> impl IntoResponse {
    ([(CACHE_CONTROL, "no-store")], Json(features))
}
