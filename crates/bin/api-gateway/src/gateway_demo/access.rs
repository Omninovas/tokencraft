use std::str::FromStr;

use axum::{
    async_trait,
    extract::FromRequestParts,
    http::{request::Parts, HeaderMap},
};
use db_queries::{
    api_keys, gateway_routing_policies, ApiKey,
    gateway_projects::{self, CredentialScope, ProjectAccess, ProjectFilter},
    gateway_requests::RequestScope,
};
use enums::MemberRole;
use ids::{AccountId, ApiKeyId, GatewayPrincipalId, GatewayProjectId, GatewayProjectKeyId, UserId};
use serde::{Deserialize, Serialize};

use super::{
    read_capacity::{credential_read, scope_read, CredentialRead},
    requests::validate_client_ref,
    write_capacity::WriteKind,
};
use crate::{
    auth::service::sha256_hex,
    authz::{lock_account_role, require_account_role_on},
    error::{ApiError, ApiResult},
    middleware::{api_caller::{presented_key, PresentedKey}, AuthContext, Caller},
    state::AppState,
};

mod mutation;
use mutation::Authority;
pub(super) use mutation::{
    lock_browser_account_admin, lock_browser_account_write, lock_browser_project, lock_browser_session, lock_browser_subject,
    lock_staff, recheck_browser_account_admin, recheck_staff,
};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Permission {
    #[serde(rename = "requests:read")]
    ReadRequests,
    #[serde(rename = "requests:submit")]
    SubmitRequests,
    #[serde(rename = "requests:cancel")]
    CancelRequests,
    #[serde(rename = "usage:read")]
    ReadUsage,
    #[serde(rename = "exports:read")]
    ReadExports,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadRequests => "requests:read",
            Self::SubmitRequests => "requests:submit",
            Self::CancelRequests => "requests:cancel",
            Self::ReadUsage => "usage:read",
            Self::ReadExports => "exports:read",
        }
    }
}

pub enum GatewayCaller {
    Account(Caller),
    Project(CredentialScope),
}

impl GatewayCaller {
    pub(super) async fn authenticate(headers: &HeaderMap, state: &AppState) -> ApiResult<Self> {
        let key = presented_key(headers)?;
        if let Some(PresentedKey::Project(token)) = key {
            let hash = sha256_hex(token);
            return credential_read(&state.pool, CredentialRead::ProjectKey, async |connection| {
                gateway_projects::find_credential(connection, &hash)
                    .await?
                    .map(Self::Project)
                    .ok_or_else(|| ApiError::Unauthorized("invalid project credential".into()))
            }).await;
        }
        Ok(Self::Account(Caller::from_key(key, headers, state).await?))
    }
}

#[async_trait]
impl FromRequestParts<AppState> for GatewayCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        Self::authenticate(&parts.headers, state).await
    }
}

#[derive(Default, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ScopeQuery {
    /// Account ID for session callers. A bearer key already carries its account.
    pub account_id: Option<String>,
    /// Project ID. Sessions without this value use their account's default project.
    pub project_id: Option<String>,
}

pub struct Access {
    account: AccountId,
    project: GatewayProjectId,
    pub actor_id: String,
    pub(super) admitting_key_id: Option<String>,
    client_ref: Option<String>,
    authority: Authority,
    pub(super) can_read_requests: bool,
    pub(super) can_restore_content: bool,
}

impl Access {
    pub(super) fn workflow(scope: RequestScope<'_>, actor_id: String) -> Self {
        Self {
            account: scope.account.clone(),
            project: scope.project.clone(),
            actor_id,
            admitting_key_id: None,
            client_ref: scope.client_ref.map(str::to_owned),
            authority: Authority::Workflow,
            can_read_requests: true,
            can_restore_content: false,
        }
    }

    pub fn scope(&self) -> RequestScope<'_> {
        RequestScope {
            account: &self.account,
            project: &self.project,
            client_ref: self.client_ref.as_deref(),
        }
    }

    pub fn for_client<'a>(&'a self, client_ref: Option<&'a str>) -> ApiResult<RequestScope<'a>> {
        validate_client_ref(client_ref)?;
        let mut scope = self.scope();
        if let (Some(bound), Some(requested)) = (scope.client_ref, client_ref) {
            if bound != requested {
                return Err(ApiError::NotFound("client not found".into()));
            }
        }
        scope.client_ref = scope.client_ref.or(client_ref);
        Ok(scope)
    }

    pub(super) fn confirm_read_scope(&self, expected: RequestScope<'_>) -> ApiResult<()> {
        let visible = self.for_client(expected.client_ref)?;
        if visible.account != expected.account
            || visible.project != expected.project
            || visible.client_ref != expected.client_ref
        {
            return Err(ApiError::NotFound("request scope is unavailable".into()));
        }
        Ok(())
    }
}

pub(super) fn validate_key_filters(api_key_ref: Option<&str>, credential_id: Option<&str>) -> ApiResult<()> {
    if api_key_ref.is_some_and(|id| id.parse::<GatewayPrincipalId>().is_err() && id.parse::<ApiKeyId>().is_err()) {
        return Err(ApiError::BadRequest("invalid api_key_ref".into()));
    }
    if credential_id.is_some_and(|id| id.parse::<GatewayProjectKeyId>().is_err() && id.parse::<ApiKeyId>().is_err()) {
        return Err(ApiError::BadRequest("invalid credential_id".into()));
    }
    Ok(())
}

pub(super) struct ReadRecheck<'a> {
    pub state: &'a AppState,
    pub headers: HeaderMap,
}

impl ReadRecheck<'_> {
    pub async fn authorize(self, initial: RequestScope<'_>, permission: Permission) -> ApiResult<Access> {
        let caller = GatewayCaller::authenticate(&self.headers, self.state).await?;
        // Pin the original account and project while evaluating current permissions.
        let scope = ScopeQuery {
            account_id: Some(initial.account.as_str().to_owned()),
            project_id: Some(initial.project.as_str().to_owned()),
        };
        resolve(self.state, caller, scope, permission).await
    }

    pub(super) async fn confirm(self, scope: RequestScope<'_>, permission: Permission) -> ApiResult<()> {
        self.authorize(scope, permission).await?.confirm_read_scope(scope)
    }

    /// Reuse a bounded read snapshot for the credential and project checks so
    /// delivery can continue while an event publisher holds the project row.
    pub(super) async fn confirm_export(
        self,
        connection: &mut sqlx::PgConnection,
        scope: RequestScope<'_>,
    ) -> ApiResult<()> {
        let permission = Permission::ReadExports;
        let missing = || ApiError::NotFound("export scope is unavailable".into());
        let denied = || ApiError::Forbidden(format!("requires {}", permission.as_str()));
        let client_ref = match presented_key(&self.headers)? {
            Some(PresentedKey::Project(token)) => {
                let key = gateway_projects::find_credential(connection, &sha256_hex(token))
                    .await?
                    .ok_or_else(|| ApiError::Unauthorized("invalid project credential".into()))?;
                if &key.account_id != scope.account || &key.project_id != scope.project {
                    return Err(missing());
                }
                if !key.scopes.iter().any(|value| value == permission.as_str()) {
                    return Err(denied());
                }
                key.client_ref
            }
            Some(PresentedKey::Account(_)) => return Err(denied()),
            None => {
                let auth = AuthContext::authenticate_on(&mut *connection, &self.headers, self.state).await?;
                let project = member_projects_on(
                    connection, &auth.user.id, scope.account, Some(scope.project), false,
                ).await.map_err(|error| match error {
                    ApiError::NotFound(_) => missing(),
                    other => other,
                })?
                .pop()
                .ok_or_else(missing)?;
                if !role_allows(&project.role, permission) {
                    return Err(denied());
                }
                project.client_ref
            }
        };
        if client_ref.is_some() && client_ref.as_deref() != scope.client_ref {
            return Err(missing());
        }
        Ok(())
    }

    pub(super) async fn confirm_quote(self, scope: RequestScope<'_>, require_request_read: bool) -> ApiResult<()> {
        let current = self.authorize(scope, Permission::SubmitRequests).await?;
        current.confirm_read_scope(scope)?;
        if require_request_read && !current.can_read_requests {
            return Err(ApiError::Forbidden("quote evidence requires requests:read".into()));
        }
        Ok(())
    }
}

pub async fn resolve(
    state: &AppState,
    caller: GatewayCaller,
    query: ScopeQuery,
    permission: Permission,
) -> ApiResult<Access> {
    let account = query
        .account_id
        .as_deref()
        .map(|id| parse_id(id, "account_id"))
        .transpose()?;
    let project = query
        .project_id
        .as_deref()
        .map(|id| parse_id(id, "project_id"))
        .transpose()?;
    let missing = || ApiError::NotFound("project not found".into());
    let denied = || ApiError::Forbidden(format!("requires {}", permission.as_str()));

    match caller {
        GatewayCaller::Project(key) => {
            if account.as_ref().is_some_and(|id| id != &key.account_id)
                || project.as_ref().is_some_and(|id| id != &key.project_id)
            {
                return Err(missing());
            }
            if !key.scopes.iter().any(|value| value == permission.as_str()) {
                return Err(denied());
            }
            let can_read_requests = key.scopes.iter().any(|scope| scope == Permission::ReadRequests.as_str());
            Ok(Access {
                can_read_requests,
                can_restore_content: false,
                account: key.account_id,
                project: key.project_id,
                actor_id: key.principal_id.as_str().to_owned(),
                admitting_key_id: Some(key.key_id.as_str().to_owned()),
                client_ref: key.client_ref,
                authority: Authority::ProjectKey { key: key.key_id, principal: key.principal_id },
            })
        }
        GatewayCaller::Account(Caller::Session(auth)) => {
            let account =
                account.ok_or_else(|| ApiError::BadRequest("account_id is required".into()))?;
            let mut entries = session_projects(
                &state.pool,
                &auth,
                &account,
                project.as_ref(),
                project.is_none(),
            )
            .await?;
            let entry = entries.pop().ok_or_else(missing)?;
            if !role_allows(&entry.role, permission) {
                return Err(denied());
            }
            Ok(Access {
                account,
                project: entry.id,
                actor_id: auth.user.id.as_str().to_owned(),
                admitting_key_id: None,
                client_ref: entry.client_ref,
                authority: Authority::Session {
                    user: auth.user.id,
                    session: auth.session_id,
                    version: auth.user.session_version,
                },
                can_read_requests: role_allows(&entry.role, Permission::ReadRequests),
                can_restore_content: entry.role == "admin",
            })
        }
        GatewayCaller::Account(Caller::ApiKey(key)) => {
            if permission == Permission::ReadExports {
                return Err(denied());
            }
            if account.as_ref().is_some_and(|id| id != &key.account_id) {
                return Err(missing());
            }
            let entry = default_project(&state.pool, &key)
                .await?
                .filter(|entry| project.as_ref().is_none_or(|id| id == &entry.id))
                .ok_or_else(missing)?;
            Ok(Access {
                account: key.account_id,
                project: entry.id,
                actor_id: key.id.as_str().to_owned(),
                admitting_key_id: Some(key.id.as_str().to_owned()),
                client_ref: None,
                authority: Authority::AccountKey(key.id),
                can_read_requests: true,
                can_restore_content: false,
            })
        }
    }
}

async fn default_project(pool: &db::PgPool, key: &ApiKey) -> ApiResult<Option<ProjectAccess>> {
    let account = &key.account_id;
    let defaults = || ProjectFilter { default_only: true, ..Default::default() };
    let mut entries = scope_read(pool, async |connection| {
        Ok(gateway_projects::list_projects(connection, account, defaults()).await?)
    }).await?;
    if let Some(entry) = entries.pop() {
        return Ok(Some(entry));
    }
    let kind = WriteKind::DefaultProject;
    async {
        let invalid = || ApiError::Unauthorized("invalid API key".into());
        let mut write = kind.begin(pool, account).await?;
        let tx = write.transaction();
        if !gateway_routing_policies::lock_active_for_admission(&mut **tx, account).await? {
            return Err(invalid());
        }
        gateway_projects::ensure_default(&mut **tx, account).await?;
        let entry = gateway_projects::list_projects(&mut **tx, account, defaults()).await?
            .pop().ok_or_else(|| ApiError::NotFound("default project not found".into()))?;
        let scope = RequestScope { account, project: &entry.id, client_ref: None };
        if !api_keys::lock_gateway_key(tx, scope, &key.id).await? {
            return Err(invalid());
        }
        write.commit().await?;
        Ok(Some(entry))
    }.await.map_err(|error| kind.backpressure(error))
}

pub async fn session_projects(
    pool: &db::PgPool,
    auth: &AuthContext,
    account: &AccountId,
    project: Option<&GatewayProjectId>,
    default_only: bool,
) -> ApiResult<Vec<ProjectAccess>> {
    let entries = member_projects(pool, &auth.user.id, account, project, default_only).await?;
    if project.is_some() || entries.iter().any(|entry| entry.is_default) {
        return Ok(entries);
    }
    provision_session_default(pool, auth, account).await?;
    member_projects(pool, &auth.user.id, account, project, default_only).await
}

pub(super) async fn provision_session_default(
    pool: &db::PgPool,
    auth: &AuthContext,
    account: &AccountId,
) -> ApiResult<()> {
    let kind = WriteKind::DefaultProject;
    async {
        let mut write = kind.begin(pool, account).await?;
        let tx = write.transaction();
        lock_browser_subject(tx, auth, account).await?;
        gateway_projects::ensure_default(&mut **tx, account).await?;
        lock_account_role(tx, &auth.user.id, account, MemberRole::ALL).await?;
        lock_browser_session(tx, auth).await?;
        write.commit().await
    }.await.map_err(|error| kind.backpressure(error))
}

pub(super) fn role_allows(role: &str, permission: Permission) -> bool {
    match role {
        "admin" => true,
        "developer" => permission != Permission::ReadExports,
        "billing_viewer" => permission == Permission::ReadUsage,
        "client_viewer" => matches!(permission, Permission::ReadRequests | Permission::ReadUsage),
        _ => false,
    }
}

pub(super) async fn delegated(
    pool: &db::PgPool,
    grant: &db_queries::gateway_mcp::Grant,
    permission: Permission,
) -> ApiResult<Access> {
    if !grant.scopes.iter().any(|scope| scope == permission.as_str()) {
        return Err(ApiError::Forbidden(format!("requires {}", permission.as_str())));
    }
    let mut entries = member_projects(
        pool, &grant.user_id, &grant.account_id, Some(&grant.project_id), false,
    ).await?;
    let entry = entries.pop().ok_or_else(|| ApiError::NotFound("project not found".into()))?;
    if !role_allows(&entry.role, permission) {
        return Err(ApiError::Forbidden("current project role does not allow this action".into()));
    }
    if let (Some(granted), Some(current)) = (&grant.client_ref, &entry.client_ref) {
        if granted != current {
            return Err(ApiError::Forbidden("client scope changed; reconnect TokenCraft".into()));
        }
    }
    Ok(Access {
        account: grant.account_id.clone(),
        project: grant.project_id.clone(),
        actor_id: format!("mcp:{}:{}", grant.oauth_client_id, grant.user_id),
        admitting_key_id: None,
        client_ref: grant.client_ref.clone().or(entry.client_ref),
        authority: Authority::Delegated {
            user: grant.user_id.clone(), grant: grant.id.clone(), access_hash: grant.access_hash.clone(),
        },
        can_restore_content: false,
        can_read_requests: role_allows(&entry.role, Permission::ReadRequests)
            && grant.scopes.iter().any(|scope| scope == Permission::ReadRequests.as_str()),
    })
}

async fn member_projects(
    pool: &db::PgPool,
    user: &UserId,
    account: &AccountId,
    project: Option<&GatewayProjectId>,
    default_only: bool,
) -> ApiResult<Vec<ProjectAccess>> {
    scope_read(pool, async |connection| {
        member_projects_on(connection, user, account, project, default_only).await
    }).await
}

async fn member_projects_on(
    connection: &mut sqlx::PgConnection,
    user: &UserId,
    account: &AccountId,
    project: Option<&GatewayProjectId>,
    default_only: bool,
) -> ApiResult<Vec<ProjectAccess>> {
    let membership = require_account_role_on(&mut *connection, user, account, MemberRole::ALL).await?;
    Ok(gateway_projects::list_projects(
        connection,
        account,
        ProjectFilter {
            project,
            membership: Some(&membership.id),
            admin: MemberRole::ADMINS.contains(&membership.role),
            default_only,
        },
    )
    .await?)
}

pub fn parse_id<T: FromStr>(value: &str, name: &'static str) -> ApiResult<T> {
    value
        .parse()
        .map_err(|_| ApiError::BadRequest(format!("invalid {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_authority_must_cover_the_full_scope_of_a_history_page() {
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let other_project = GatewayProjectId::generate();
        let other_account = AccountId::generate();
        let whole = RequestScope { account: &account, project: &project, client_ref: None };
        let specific = RequestScope { client_ref: Some("client-a"), ..whole };
        let restricted = Access::workflow(specific, "fixture".into());
        let broad = Access::workflow(whole, "fixture".into());

        assert!(restricted.confirm_read_scope(specific).is_ok());
        assert!(broad.confirm_read_scope(specific).is_ok());
        assert!(broad.confirm_read_scope(whole).is_ok());
        for outside in [
            whole,
            RequestScope { client_ref: Some("client-b"), ..specific },
            RequestScope { project: &other_project, ..specific },
            RequestScope { account: &other_account, ..specific },
        ] {
            assert!(matches!(restricted.confirm_read_scope(outside), Err(ApiError::NotFound(_))));
        }
    }
}
