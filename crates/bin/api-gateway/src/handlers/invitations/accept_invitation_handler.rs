//! `POST /v1/invitations/{id}/accept` — authenticated; creates the membership.

use axum::extract::{Path, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use ids::InvitationId;

use crate::auth::service;
use crate::error::{ApiError, ApiResult};
use crate::middleware::AuthContext;
use crate::state::AppState;

#[derive(Debug, Deserialize, ToSchema)]
pub struct AcceptInvitationBody {
  /// Short code or magic-link token. Optional when the session has verified the invited email.
  pub invitation: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AcceptInvitationResponse {
  pub ok: bool,
  #[schema(value_type = String, example = "inv_01j9…")]
  pub invitation_id: InvitationId,
}

#[utoipa::path(
  post, path = "/v1/invitations/{id}/accept",
  tag = "invitations",
  security(("session_cookie" = [])),
  params(("id" = String, Path, description = "Invitation id (`inv_…`)")),
  request_body = Option<AcceptInvitationBody>,
  responses(
    (status = 200, description = "Membership created", body = AcceptInvitationResponse),
    (status = 400, description = "Invalid ID or invitation no longer open"),
    (status = 403, description = "Session email does not match the invitation"),
    (status = 404, description = "Invitation or recipient proof unavailable")
  )
)]
pub async fn accept_invitation_handler(
  State(state): State<AppState>,
  auth: AuthContext,
  Path(id): Path<String>,
  body: Option<Json<Option<AcceptInvitationBody>>>,
) -> ApiResult<Json<AcceptInvitationResponse>> {
  let invitation_id: InvitationId = id
    .parse()
    .map_err(|_| ApiError::BadRequest("invalid invitation id".into()))?;
  let credential = body.and_then(|Json(body)| body).and_then(|body| body.invitation);
  service::accept_invitation(&state.pool, &invitation_id, &auth.user, credential.as_deref()).await?;
  Ok(Json(AcceptInvitationResponse { ok: true, invitation_id }))
}
