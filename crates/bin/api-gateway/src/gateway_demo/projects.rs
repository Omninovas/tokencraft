use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use db_queries::{
    account_audit_logs,
    gateway_projects::{self, ProjectAccess, ProjectFilter, ProjectGrant},
    members, AccountMember,
};
use enums::{AuditEvent, MemberRole};
use ids::{AccountId, GatewayProjectId, UserId};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

use super::{
    access::{self, parse_id},
    read_capacity::{scope_read, LockingRead},
    requests::validate_client_ref,
};
use crate::{
    authz::{lock_account_role, require_account_role, require_account_role_on},
    error::{ApiError, ApiResult},
    middleware::AuthContext,
    state::AppState,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrganizationQuery {
    account_id: String,
}

impl OrganizationQuery {
    pub fn new(account_id: String) -> Self {
        Self { account_id }
    }

    pub fn account(&self) -> ApiResult<AccountId> {
        parse_id(&self.account_id, "account_id")
    }
}

#[derive(Serialize)]
pub struct ProjectView {
    id: GatewayProjectId,
    name: String,
    is_default: bool,
    role: String,
    client_ref: Option<String>,
}

impl From<ProjectAccess> for ProjectView {
    fn from(row: ProjectAccess) -> Self {
        Self {
            id: row.id,
            name: row.name,
            is_default: row.is_default,
            role: row.role,
            client_ref: row.client_ref,
        }
    }
}

pub async fn list(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<OrganizationQuery>,
) -> ApiResult<Json<Vec<ProjectView>>> {
    let account = query.account()?;
    let mut projects = list_current_projects(&state.pool, &auth, &account).await?;
    if !projects.iter().any(|project| project.is_default) {
        access::provision_session_default(&state.pool, &auth, &account).await?;
        projects = list_current_projects(&state.pool, &auth, &account).await?;
    }
    Ok(Json(projects.into_iter().map(ProjectView::from).collect()))
}

async fn list_current_projects(
    pool: &db::PgPool,
    auth: &AuthContext,
    account: &AccountId,
) -> ApiResult<Vec<ProjectAccess>> {
    let kind = LockingRead::Scope;
    kind.within_deadline(async {
        let mut read = kind.begin(pool).await?;
        let tx = read.transaction();
        access::lock_browser_subject(tx, auth, account).await?;
        let membership = lock_account_role(tx, &auth.user.id, account, MemberRole::ALL).await?;
        let projects = gateway_projects::list_projects(&mut **tx, account, ProjectFilter {
            membership: Some(&membership.id),
            admin: MemberRole::ADMINS.contains(&membership.role),
            ..Default::default()
        }).await?;
        access::lock_browser_session(tx, auth).await?;
        read.finish().await?;
        Ok(projects)
    }).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProject {
    name: String,
}

pub async fn create(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<OrganizationQuery>,
    Json(input): Json<CreateProject>,
) -> ApiResult<(StatusCode, Json<ProjectView>)> {
    let account = query.account()?;
    require_account_role(&state.pool, &auth.user.id, &account, MemberRole::ADMINS).await?;
    let name = validate_name(&input.name)?;
    let id = GatewayProjectId::generate();
    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    access::lock_browser_subject(&mut tx, &auth, &account).await?;
    gateway_projects::create_project(&mut *tx, &account, &id, name).await?;
    audit(
        &mut tx,
        &account,
        &auth.user.id,
        AuditEvent::GatewayProjectCreated,
        "gateway_project",
        id.as_str(),
    )
    .await?;
    access::lock_browser_account_admin(&mut tx, &auth, &account).await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(ProjectView {
            id,
            name: name.to_owned(),
            is_default: false,
            role: "admin".into(),
            client_ref: None,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GrantRole {
    Developer,
    BillingViewer,
    ClientViewer,
}

impl GrantRole {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Developer => "developer",
            Self::BillingViewer => "billing_viewer",
            Self::ClientViewer => "client_viewer",
        }
    }
}

#[derive(Serialize)]
pub struct GrantView {
    user_id: UserId,
    role: String,
    client_ref: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantInput {
    role: GrantRole,
    client_ref: Option<String>,
}

pub async fn grants(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<OrganizationQuery>,
    Path(raw): Path<String>,
) -> ApiResult<Json<Vec<GrantView>>> {
    let (account, project) = managed_project(&state, &auth, &query, &raw).await?;
    let rows = gateway_projects::list_grants(&state.pool, &account, &project.id).await?;
    access::recheck_browser_account_admin(&state.pool, &auth, &account).await?;
    Ok(Json(
        rows.into_iter()
            .map(|row| GrantView {
                user_id: row.user_id,
                role: row.role,
                client_ref: row.client_ref,
            })
            .collect(),
    ))
}

pub async fn set_grant(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<OrganizationQuery>,
    Path((raw, user)): Path<(String, String)>,
    Json(input): Json<GrantInput>,
) -> ApiResult<StatusCode> {
    let (account, project) = managed_project(&state, &auth, &query, &raw).await?;
    if project.is_default {
        return Err(ApiError::BadRequest(
            "the default project uses organization membership".into(),
        ));
    }
    let user = parse_id(&user, "user_id")?;
    let membership = members::find_membership(&state.pool, &account, &user)
        .await?
        .ok_or_else(|| ApiError::NotFound("member not found".into()))?;
    validate_client_ref(input.client_ref.as_deref())?;
    if matches!(input.role, GrantRole::ClientViewer) != input.client_ref.is_some() {
        return Err(ApiError::BadRequest(
            "client_viewer requires a client_ref; other roles have project-wide access".into(),
        ));
    }

    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    access::lock_browser_subject(&mut tx, &auth, &account).await?;
    lock_grantee(&mut tx, &membership).await?;
    gateway_projects::put_grant(
        &mut *tx,
        ProjectGrant {
            account: &account,
            project: &project.id,
            membership: &membership.id,
            role: input.role.as_str(),
            client_ref: input.client_ref.as_deref(),
        },
    )
    .await?;
    audit(
        &mut tx,
        &account,
        &auth.user.id,
        AuditEvent::GatewayProjectGrantChanged,
        "gateway_project",
        project.id.as_str(),
    )
    .await?;
    access::lock_browser_account_admin(&mut tx, &auth, &account).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn revoke_grant(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<OrganizationQuery>,
    Path((raw, user)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let (account, project) = managed_project(&state, &auth, &query, &raw).await?;
    let user = parse_id(&user, "user_id")?;
    let membership = members::find_membership(&state.pool, &account, &user)
        .await?
        .ok_or_else(|| ApiError::NotFound("member not found".into()))?;
    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    access::lock_browser_subject(&mut tx, &auth, &account).await?;
    lock_grantee(&mut tx, &membership).await?;
    if gateway_projects::delete_grant(&mut *tx, &account, &project.id, &membership.id).await? {
        audit(
            &mut tx,
            &account,
            &auth.user.id,
            AuditEvent::GatewayProjectGrantChanged,
            "gateway_project",
            project.id.as_str(),
        )
        .await?;
    }
    access::lock_browser_account_admin(&mut tx, &auth, &account).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Serialize grant changes with removal of this membership and its grants.
async fn lock_grantee(tx: &mut Transaction<'_, Postgres>, expected: &AccountMember) -> ApiResult<()> {
    members::lock_active_membership(tx, &expected.account_id, &expected.user_id)
        .await?
        .filter(|current| current.id == expected.id)
        .ok_or_else(|| ApiError::NotFound("member not found".into()))?;
    Ok(())
}

pub async fn managed_project(
    state: &AppState,
    auth: &AuthContext,
    query: &OrganizationQuery,
    raw: &str,
) -> ApiResult<(AccountId, ProjectAccess)> {
    let account = query.account()?;
    let project = parse_id(&raw, "project_id")?;
    let mut rows = scope_read(&state.pool, async |connection| {
        require_account_role_on(&mut *connection, &auth.user.id, &account, MemberRole::ADMINS).await?;
        Ok(gateway_projects::list_projects(connection, &account, ProjectFilter {
            project: Some(&project), admin: true, ..Default::default()
        }).await?)
    }).await?;
    Ok((
        account,
        rows.pop()
            .ok_or_else(|| ApiError::NotFound("project not found".into()))?,
    ))
}

pub fn validate_name(name: &str) -> ApiResult<&str> {
    let name = name.trim();
    if !(1..=80).contains(&name.chars().count()) || name.chars().any(char::is_control) {
        return Err(ApiError::BadRequest(
            "name must be 1–80 characters without control characters".into(),
        ));
    }
    Ok(name)
}

pub async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account: &AccountId,
    actor: &UserId,
    event: AuditEvent,
    target_type: &str,
    target_id: &str,
) -> ApiResult<()> {
    account_audit_logs::create_account_audit_log(
        &mut **tx,
        account_audit_logs::NewAccountAuditLog {
            account_id: account,
            actor_user_id: Some(actor),
            user_id: None,
            event,
            target_type: Some(target_type),
            target_id: Some(target_id),
            data: None,
            ip: None,
        },
    )
    .await?;
    Ok(())
}
