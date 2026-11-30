//! `GET /v1/accounts/{account_id}/members` — the roster.

use axum::extract::{Path, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;
use utoipa::ToSchema;

use db_queries::members;
use enums::MemberRole;
use ids::{AccountId, UserId};

use crate::avatar_links::{avatar_infos, AvatarInfo};
use crate::authz::require_account_role_on;
use crate::error::{ApiError, ApiResult};
use crate::gateway_demo::scope_read;
use crate::middleware::AuthContext;
use crate::state::AppState;

#[derive(Debug, Serialize, ToSchema)]
pub struct MemberItem {
  #[schema(value_type = String, example = "user_01j9…")]
  pub user_id: UserId,
  pub display_name: Option<String>,
  pub email: String,
  /// The member's chosen avatar (custom upload, gravatar, or monogram — accounts.md §2),
  /// resolved exactly as `/v1/auth/me` reports their own.
  pub avatar: AvatarInfo,
  #[schema(example = "member")]
  pub role: String,
  pub joined_at: DateTime<Utc>,
  /// Marks the caller's own row.
  pub is_you: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MembersResponse {
  pub members: Vec<MemberItem>,
  #[schema(example = "admin")]
  pub your_role: String,
}

/// Any member may view it; outsiders get the same 404 an unknown account would (no existence
/// leak).
#[utoipa::path(
  get, path = "/v1/accounts/{account_id}/members",
  tag = "org",
  security(("session_cookie" = [])),
  params(("account_id" = String, Path, description = "Account id (`acct_…`)")),
  responses(
    (status = 200, description = "The roster, oldest member (the owner) first", body = MembersResponse),
    (status = 400, description = "Invalid account id"),
    (status = 404, description = "Unknown account, or the caller is not a member")
  )
)]
pub async fn list_account_members_handler(
  State(state): State<AppState>,
  auth: AuthContext,
  Path(account_id): Path<String>,
) -> ApiResult<Json<MembersResponse>> {
  let account_id: AccountId = account_id.parse().map_err(|_| ApiError::BadRequest("invalid account id".into()))?;
  let (my_membership, roster) = scope_read(&state.pool, async |connection| {
    let membership = require_account_role_on(&mut *connection, &auth.user.id, &account_id, MemberRole::ALL).await?;
    let roster = members::list_members_of_account(connection, &account_id).await?;
    Ok((membership, roster))
  }).await?;
  let ids: Vec<UserId> = roster.iter().map(|m| m.user_id.clone()).collect();
  let mut avatars = avatar_infos(&state, &ids).await?;
  let members = roster
    .into_iter()
    .map(|m| MemberItem {
      is_you: m.user_id == auth.user.id,
      avatar: avatars.remove(&m.user_id).unwrap_or_else(crate::avatar_links::letter_only),
      user_id: m.user_id,
      display_name: m.display_name,
      email: m.email,
      role: m.role.to_string(),
      joined_at: m.created_at,
    })
    .collect();
  Ok(Json(MembersResponse { members, your_role: my_membership.role.to_string() }))
}
