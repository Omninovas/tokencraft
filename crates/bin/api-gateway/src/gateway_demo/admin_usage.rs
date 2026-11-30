use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue},
    Extension, Json,
};
use chrono::{NaiveDate, NaiveTime};
mod report;

use self::report::{AccountUsage, AdminWindow, KeyUsage, ProjectUsage};
use ids::{AccountId, ApiKeyId, GatewayProjectId, GatewayProjectKeyId};
use serde::{Deserialize, Serialize};

use super::{access::{parse_id, recheck_staff}, read_capacity::ReadCapacity, usage::ReportWindow};
use crate::{error::{ApiError, ApiResult}, middleware::AuthContext, state::AppState};

const PAGE_SIZE: usize = 40;

#[derive(Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct AdminQuery {
    /// Inclusive UTC date. Defaults to seven days before to.
    from: Option<NaiveDate>,
    /// Exclusive UTC date. Defaults to tomorrow in UTC.
    to: Option<NaiveDate>,
    /// The previous page's next_after, with the same account, project and dates.
    after: Option<String>,
}

impl AdminQuery {
    fn window(&self) -> ApiResult<AdminWindow> {
        let window = ReportWindow::resolve(self.from, self.to)?;
        Ok(AdminWindow {
            from: window.from.and_time(NaiveTime::MIN).and_utc(),
            to: window.to.and_time(NaiveTime::MIN).and_utc(),
        })
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct AdminPage<T> {
    rows: Vec<T>,
    next_after: Option<String>,
}

type PageResponse<T> = (HeaderMap, Json<AdminPage<T>>);

fn page<T>(mut rows: Vec<T>, id: impl FnOnce(&T) -> &str) -> PageResponse<T> {
    let next_after = if rows.len() > PAGE_SIZE {
        rows.truncate(PAGE_SIZE);
        rows.last().map(|row| id(row).to_owned())
    } else {
        None
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    (headers, Json(AdminPage { rows, next_after }))
}

fn require_operator(auth: &AuthContext) -> ApiResult<()> {
    if auth.user.is_staff && !auth.is_impersonation() {
        Ok(())
    } else {
        Err(ApiError::Forbidden("operator access required".into()))
    }
}

#[utoipa::path(
    get, path = "/v1/admin/accounts", operation_id = "listAdminAccountUsage", tag = "admin",
    summary = "List account usage on this instance", security(("session_cookie" = [])),
    params(AdminQuery),
    responses((status = 200, body = AdminPage<AccountUsage>), (status = "default", response = super::RequestErrorResponse)),
)]
pub async fn accounts(
    State(state): State<AppState>,
    Extension(capacity): Extension<ReadCapacity>,
    auth: AuthContext,
    Query(query): Query<AdminQuery>,
) -> ApiResult<PageResponse<AccountUsage>> {
    require_operator(&auth)?;
    let after = query.after.as_deref().map(|id| parse_id::<AccountId>(id, "after")).transpose()?;
    let window = query.window()?;
    let rows = capacity
        .usage(&state.pool, async |connection| {
            report::accounts(connection, window, after.as_ref().map(AccountId::as_str), (PAGE_SIZE + 1) as i64).await
        })
        .await?;
    recheck_staff(&state.pool, &auth).await?;
    Ok(page(rows, |row| &row.id))
}

#[utoipa::path(
    get, path = "/v1/admin/accounts/{account_id}/projects", operation_id = "listAdminProjectUsage", tag = "admin",
    summary = "List project usage in an account", security(("session_cookie" = [])),
    params(("account_id" = String, Path, description = "Account ID"), AdminQuery),
    responses((status = 200, body = AdminPage<ProjectUsage>), (status = "default", response = super::RequestErrorResponse)),
)]
pub async fn projects(
    State(state): State<AppState>,
    Extension(capacity): Extension<ReadCapacity>,
    auth: AuthContext,
    Path(account): Path<String>,
    Query(query): Query<AdminQuery>,
) -> ApiResult<PageResponse<ProjectUsage>> {
    require_operator(&auth)?;
    let account = parse_id::<AccountId>(&account, "account_id")?;
    let after = query.after.as_deref().map(|id| parse_id::<GatewayProjectId>(id, "after")).transpose()?;
    let window = query.window()?;
    let rows = capacity
        .usage(&state.pool, async |connection| {
            report::projects(connection, &account, window, after.as_ref().map(GatewayProjectId::as_str), (PAGE_SIZE + 1) as i64).await
        })
        .await?;
    recheck_staff(&state.pool, &auth).await?;
    Ok(page(rows, |row| &row.id))
}

#[utoipa::path(
    get, path = "/v1/admin/accounts/{account_id}/projects/{project_id}/keys", operation_id = "listAdminCredentialUsage", tag = "admin",
    summary = "List API credentials and their usage in a project", security(("session_cookie" = [])),
    params(("account_id" = String, Path, description = "Account ID"), ("project_id" = String, Path, description = "Project ID"), AdminQuery),
    responses((status = 200, body = AdminPage<KeyUsage>), (status = "default", response = super::RequestErrorResponse)),
)]
pub async fn keys(
    State(state): State<AppState>,
    Extension(capacity): Extension<ReadCapacity>,
    auth: AuthContext,
    Path((account, project)): Path<(String, String)>,
    Query(query): Query<AdminQuery>,
) -> ApiResult<PageResponse<KeyUsage>> {
    require_operator(&auth)?;
    let account = parse_id::<AccountId>(&account, "account_id")?;
    let project = parse_id::<GatewayProjectId>(&project, "project_id")?;
    if query.after.as_ref().is_some_and(|id| id.parse::<ApiKeyId>().is_err() && id.parse::<GatewayProjectKeyId>().is_err()) {
        return Err(ApiError::BadRequest("invalid after".into()));
    }
    let window = query.window()?;
    let rows = capacity
        .usage(&state.pool, async |connection| {
            report::keys(connection, &account, &project, window, query.after.as_deref(), (PAGE_SIZE + 1) as i64).await
        })
        .await?;
    recheck_staff(&state.pool, &auth).await?;
    Ok(page(rows, |row| &row.id))
}
