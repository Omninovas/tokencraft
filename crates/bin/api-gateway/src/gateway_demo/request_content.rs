use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use db_queries::gateway_requests::{remove_content, ContentRemoval, RequestScope};
use enums::AuditEvent;
use serde::Serialize;

use super::{access, handlers::parse_request_id, write_capacity::WriteKind};
use super::projects::{audit, managed_project, OrganizationQuery};
use crate::error::{ApiError, ApiResult};
use crate::middleware::AuthContext;
use crate::state::AppState;

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct RemovedContent {
    content_removed_at: DateTime<Utc>,
}

#[utoipa::path(
    delete, path = "/v1/projects/{project}/requests/{request}/content",
    tag = "generation", security(("session_cookie" = [])),
    params(
        ("project" = String, Path, description = "Project ID"),
        ("request" = String, Path, description = "Request ID"),
        ("account_id" = String, Query, description = "Organization account ID"),
    ),
    responses(
        (status = 200, description = "Stored content removed. The first removal emits a scoped request.content_removed export event.", body = RemovedContent),
        (status = 401, description = "Administrator session required"),
        (status = 403, description = "Administrator role required"),
        (status = 404, description = "Project or request unavailable"),
        (status = 409, description = "Only terminal provider requests are eligible"),
        (status = 503, description = "Content removal is busy. Retry the same removal.", body = crate::error::GatewayError,
            headers(("Retry-After" = u32, description = "Seconds to wait before retrying."))),
    ),
)]
pub(crate) async fn delete(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<OrganizationQuery>,
    Path((project, raw)): Path<(String, String)>,
) -> ApiResult<Json<RemovedContent>> {
    let (account, project) = managed_project(&state, &auth, &query, &project).await?;
    let request = parse_request_id(&raw)?;
    let scope = RequestScope {
        account: &account,
        project: &project.id,
        client_ref: None,
    };
    let capacity = WriteKind::ContentMutation;
    let removed = async {
        let mut write = capacity.begin(&state.pool, &account).await?;
        let tx = write.transaction();
        access::lock_browser_subject(tx, &auth, &account).await?;
        let at = match remove_content(tx, scope, &request).await? {
            ContentRemoval::Missing => {
                return Err(ApiError::NotFound("request not found in this project".into()));
            }
            ContentRemoval::Ineligible => {
                return Err(ApiError::Conflict(
                    "content removal requires a succeeded, failed, or canceled provider request".into(),
                ));
            }
            ContentRemoval::Removed { at, first } => {
                if first {
                    audit(
                        tx,
                        &account,
                        &auth.user.id,
                        AuditEvent::GatewayRequestContentRemoved,
                        "gateway_request",
                        request.as_str(),
                    )
                    .await?;
                }
                at
            }
        };
        if access::lock_browser_project(tx, &auth, scope).await?.role != "admin" {
            return Err(ApiError::Forbidden("content removal requires a project administrator".into()));
        }
        write.commit().await?;
        Ok(Json(RemovedContent { content_removed_at: at }))
    }.await;
    removed.map_err(|error| capacity.backpressure(error))
}
