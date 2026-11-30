use db_queries::{api_keys, gateway_mcp, gateway_projects, gateway_routing_policies, members, sessions, users};
use enums::MemberRole;
use ids::{ApiKeyId, GatewayMcpGrantId, GatewayPrincipalId, GatewayProjectKeyId, SessionId, UserId};
use sqlx::{Postgres, Transaction};

use super::{role_allows, Access, Permission};
use crate::error::{ApiError, ApiResult};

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
                if users::lock_session_version(tx, user).await? != Some(*version) {
                    return Err(ApiError::Unauthorized("invalid session".into()));
                }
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
        if !gateway_routing_policies::lock_active_for_admission(&mut **tx, &self.account).await? {
            return Err(ApiError::NotFound("account not found".into()));
        }
        Ok(())
    }

    pub(in crate::gateway_demo) async fn lock_submission_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        self.lock_authority(tx, Permission::SubmitRequests).await
    }

    pub(in crate::gateway_demo) async fn lock_receipt_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        self.lock_authority(tx, Permission::ReadRequests).await
    }

    pub(in crate::gateway_demo) async fn lock_cancellation_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        if matches!(&self.authority, Authority::Workflow) {
            return Err(ApiError::Internal("invalid cancellation authority".into()));
        }
        self.lock_mutation_subject(tx).await?;
        self.lock_authority(tx, Permission::CancelRequests).await
    }

    async fn lock_authority(&self, tx: &mut Transaction<'_, Postgres>, permission: Permission) -> ApiResult<()> {
        match &self.authority {
            Authority::Session { user, session, .. } => {
                let project_client = self.lock_member(tx, user, permission).await?;
                self.require_client_scope(project_client.as_deref(), None)?;
                if !sessions::lock_live_session(tx, user, session).await? {
                    return Err(ApiError::Unauthorized("invalid session".into()));
                }
            }
            Authority::Delegated { user, grant, access_hash } => {
                let project_client = self.lock_member(tx, user, permission).await?;
                let client_ref = gateway_mcp::lock_access(
                    tx, self.scope(), grant, user, access_hash, permission.as_str(),
                )
                .await?
                .ok_or_else(|| ApiError::Unauthorized("invalid MCP credential".into()))?;
                self.require_client_scope(project_client.as_deref(), client_ref.as_deref())?;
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
        Ok(())
    }

    async fn lock_member(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        user: &UserId,
        permission: Permission,
    ) -> ApiResult<Option<String>> {
        let member = members::lock_active_membership(tx, &self.account, user)
            .await?
            .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
        let project = gateway_projects::lock_member_access(
            tx, self.scope(), &member.id, MemberRole::ADMINS.contains(&member.role),
        )
        .await?
        .ok_or_else(|| ApiError::NotFound("project not found".into()))?;
        if !role_allows(&project.role, permission) {
            return Err(ApiError::Forbidden(format!("requires {}", permission.as_str())));
        }
        Ok(project.client_ref)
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
