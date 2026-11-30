use db_queries::{api_keys, gateway_mcp, gateway_projects, gateway_requests::RequestScope,
    gateway_routing_policies, members, sessions, users};
use enums::MemberRole;
use ids::{AccountId, ApiKeyId, GatewayMcpGrantId, GatewayPrincipalId, GatewayProjectKeyId, SessionId, UserId};
use sqlx::{Postgres, Transaction};

use super::{role_allows, Access, Permission};
use crate::{authz::lock_account_role, error::{ApiError, ApiResult}, middleware::AuthContext};

pub(super) enum Authority {
    AccountKey(ApiKeyId),
    ProjectKey { key: GatewayProjectKeyId, principal: GatewayPrincipalId },
    Session { user: UserId, session: SessionId, version: i32 },
    Delegated { user: UserId, grant: GatewayMcpGrantId, access_hash: String },
    Workflow,
}

impl Access {
    /// Account management locks the user before the account. Keep that order
    /// while deferring the session or token lock until admission has finished waiting.
    pub(in crate::gateway_demo) async fn lock_mutation_subject(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        match &self.authority {
            Authority::Session { user, version, .. } => {
                lock_user_version(tx, user, *version).await?;
            }
            Authority::Delegated { user, .. } => {
                if users::lock_session_version(tx, user).await?.is_none() {
                    return Err(ApiError::Unauthorized("invalid MCP credential".into()));
                }
            }
            // An admitted workflow uses its parent run's authority.
            Authority::Workflow => return Ok(()),
            _ => {}
        }
        lock_account(tx, &self.account).await
    }

    pub(in crate::gateway_demo) async fn lock_submission_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        self.lock_authority(tx, Permission::SubmitRequests).await.map(|_| ())
    }

    pub(in crate::gateway_demo) async fn lock_request_read_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        self.lock_authority(tx, Permission::ReadRequests).await.map(|_| ())
    }

    pub(in crate::gateway_demo) async fn lock_content_read_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<bool> {
        self.lock_mutation_subject(tx).await.map_err(|error| {
            match (&self.authority, &error) {
                (Authority::ProjectKey { .. }, ApiError::NotFound(_)) => {
                    ApiError::Unauthorized("invalid project credential".into())
                }
                (Authority::AccountKey(_), ApiError::NotFound(_)) => {
                    ApiError::Unauthorized("invalid API key".into())
                }
                _ => error,
            }
        })?;
        self.lock_authority(tx, Permission::ReadRequests).await
    }

    pub(in crate::gateway_demo) async fn lock_archive_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        self.lock_authority(tx, Permission::ReadExports).await.map(|_| ())
    }

    pub(in crate::gateway_demo) async fn lock_content_admin(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        let Authority::Session { user, session, .. } = &self.authority else {
            return Err(ApiError::Forbidden("archive restore requires an administrator session".into()));
        };
        let project = lock_member_project(tx, self.scope(), user).await?;
        if project.role != "admin" {
            return Err(ApiError::Forbidden("archive restore requires a project administrator".into()));
        }
        self.require_client_scope(project.client_ref.as_deref(), None)?;
        lock_session(tx, user, session).await
    }

    pub(in crate::gateway_demo) async fn lock_cancellation_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        if matches!(&self.authority, Authority::Workflow) {
            return Err(ApiError::Internal("invalid cancellation authority".into()));
        }
        self.lock_mutation_subject(tx).await?;
        self.lock_authority(tx, Permission::CancelRequests).await.map(|_| ())
    }

    // Only an administrator session can schedule a content restore.
    async fn lock_authority(&self, tx: &mut Transaction<'_, Postgres>, permission: Permission) -> ApiResult<bool> {
        match &self.authority {
            Authority::Session { user, session, .. } => {
                let project = self.lock_member(tx, user, permission).await?;
                self.require_client_scope(project.client_ref.as_deref(), None)?;
                lock_session(tx, user, session).await?;
                return Ok(project.role == "admin");
            }
            Authority::Delegated { user, grant, access_hash } => {
                let project = self.lock_member(tx, user, permission).await?;
                let client_ref = gateway_mcp::lock_access(
                    tx, self.scope(), grant, user, access_hash, permission.as_str(),
                )
                .await?
                .ok_or_else(|| ApiError::Unauthorized("invalid MCP credential".into()))?;
                self.require_client_scope(project.client_ref.as_deref(), client_ref.as_deref())?;
            }
            Authority::AccountKey(key) => {
                if !api_keys::lock_gateway_key(tx, self.scope(), key).await? {
                    return Err(ApiError::Unauthorized("invalid API key".into()));
                }
            }
            Authority::ProjectKey { key, principal } => {
                if !gateway_projects::lock_credential(tx, self.scope(), key, principal, permission.as_str()).await? {
                    return Err(ApiError::Unauthorized("invalid project credential".into()));
                }
            }
            Authority::Workflow => {}
        }
        Ok(false)
    }

    async fn lock_member(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        user: &UserId,
        permission: Permission,
    ) -> ApiResult<gateway_projects::MemberAccess> {
        let project = lock_member_project(tx, self.scope(), user).await?;
        if !role_allows(&project.role, permission) {
            return Err(ApiError::Forbidden(format!("requires {}", permission.as_str())));
        }
        Ok(project)
    }

    fn require_client_scope(&self, project_client: Option<&str>, delegated_client: Option<&str>) -> ApiResult<()> {
        if (delegated_client.is_some() && project_client.is_some() && delegated_client != project_client)
            || delegated_client.or(project_client) != self.client_ref.as_deref()
        {
            return Err(ApiError::Forbidden("client scope changed".into()));
        }
        Ok(())
    }
}

/// Keep the account and user stable while the write waits on application rows.
pub(in crate::gateway_demo) async fn lock_browser_subject(
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthContext,
    account: &AccountId,
) -> ApiResult<()> {
    lock_user_version(tx, &auth.user.id, auth.user.session_version).await?;
    lock_account(tx, account).await
}

/// Take the account write lock directly after the user lock, without a shared-lock upgrade.
pub(in crate::gateway_demo) async fn lock_browser_account_write(
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthContext,
    account: &AccountId,
) -> ApiResult<()> {
    lock_user_version(tx, &auth.user.id, auth.user.session_version).await?;
    gateway_routing_policies::lock_for_update(&mut **tx, account).await?;
    Ok(())
}

/// Recheck an organization administrator after the subject locks and application work.
pub(in crate::gateway_demo) async fn lock_browser_account_admin(
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthContext,
    account: &AccountId,
) -> ApiResult<()> {
    lock_account_role(tx, &auth.user.id, account, MemberRole::ADMINS).await?;
    lock_browser_session(tx, auth).await
}

pub(in crate::gateway_demo) async fn lock_browser_session(
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthContext,
) -> ApiResult<()> {
    lock_session(tx, &auth.user.id, &auth.session_id).await
}

/// Check current authority after releasing a read snapshot.
pub(in crate::gateway_demo) async fn recheck_browser_account_admin(
    pool: &sqlx::PgPool,
    auth: &AuthContext,
    account: &AccountId,
) -> ApiResult<()> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    lock_browser_subject(&mut tx, auth, account).await?;
    lock_browser_account_admin(&mut tx, auth, account).await?;
    tx.commit().await?;
    Ok(())
}

/// Resolve the browser's current project role and session before committing a write.
pub(in crate::gateway_demo) async fn lock_browser_project(
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthContext,
    scope: RequestScope<'_>,
) -> ApiResult<gateway_projects::MemberAccess> {
    let project = lock_member_project(tx, scope, &auth.user.id).await?;
    lock_browser_session(tx, auth).await?;
    Ok(project)
}

async fn lock_account(tx: &mut Transaction<'_, Postgres>, account: &AccountId) -> ApiResult<()> {
    if !gateway_routing_policies::lock_active_for_admission(&mut **tx, account).await? {
        return Err(ApiError::NotFound("account not found".into()));
    }
    Ok(())
}

async fn lock_user_version(tx: &mut Transaction<'_, Postgres>, user: &UserId, version: i32) -> ApiResult<()> {
    if users::lock_session_version(tx, user).await? != Some(version) {
        return Err(ApiError::Unauthorized("invalid session".into()));
    }
    Ok(())
}

async fn lock_session(tx: &mut Transaction<'_, Postgres>, user: &UserId, session: &SessionId) -> ApiResult<()> {
    if !sessions::lock_live_session(tx, user, session).await? {
        return Err(ApiError::Unauthorized("invalid session".into()));
    }
    Ok(())
}

async fn lock_member_project(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    user: &UserId,
) -> ApiResult<gateway_projects::MemberAccess> {
    let member = members::lock_active_membership(tx, scope.account, user)
        .await?
        .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
    gateway_projects::lock_member_access(tx, scope, &member.id, MemberRole::ADMINS.contains(&member.role))
        .await?
        .ok_or_else(|| ApiError::NotFound("project not found".into()))
}

pub(in crate::gateway_demo) async fn lock_staff(
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthContext,
) -> ApiResult<()> {
    let current: Option<(bool, i32)> = sqlx::query_as(
        "SELECT is_staff, session_version FROM users WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(auth.user.id.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    let (is_staff, _) = current
        .filter(|(_, version)| *version == auth.user.session_version)
        .ok_or_else(|| ApiError::Unauthorized("invalid session".into()))?;
    lock_browser_session(tx, auth).await?;
    if !is_staff || auth.is_impersonation() {
        return Err(ApiError::Forbidden("staff session required".into()));
    }
    Ok(())
}

pub(in crate::gateway_demo) async fn recheck_staff(pool: &db::PgPool, auth: &AuthContext) -> ApiResult<()> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    lock_staff(&mut tx, auth).await?;
    tx.commit().await?;
    Ok(())
}
