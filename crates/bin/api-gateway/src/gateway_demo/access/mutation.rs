use db_queries::{api_keys, gateway_mcp, gateway_projects, gateway_routing_policies, members};
use enums::MemberRole;
use ids::{ApiKeyId, GatewayMcpGrantId, GatewayPrincipalId, GatewayProjectKeyId, SessionId, UserId};
use sqlx::{Postgres, Transaction};

use super::{role_allows, Access, Permission};
use crate::{error::{ApiError, ApiResult}, middleware::AuthContext};

pub(super) enum Authority {
    AccountKey(ApiKeyId),
    ProjectKey { key: GatewayProjectKeyId, principal: GatewayPrincipalId },
    Session { user: UserId, session: SessionId, version: i32 },
    Delegated { user: UserId, grant: GatewayMcpGrantId, access_hash: String },
    Workflow,
}

impl Access {
    /// The caller holds the active account and reaches this check after admission waits.
    pub(in crate::gateway_demo) async fn lock_submission_key(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        self.lock_api_key(tx, Permission::SubmitRequests).await
    }

    pub(in crate::gateway_demo) async fn lock_receipt_key(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        self.lock_api_key(tx, Permission::ReadRequests).await
    }

    pub(in crate::gateway_demo) async fn lock_cancellation_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> ApiResult<()> {
        match &self.authority {
            Authority::AccountKey(_) | Authority::ProjectKey { .. } => {
                if !gateway_routing_policies::lock_active_for_admission(&mut **tx, &self.account).await? {
                    return Err(ApiError::NotFound("account not found".into()));
                }
                self.lock_api_key(tx, Permission::CancelRequests).await
            }
            Authority::Session { user, session, version } => {
                AuthContext::lock_session_identity(tx, user, session, *version).await?;
                self.lock_member(tx, user, None).await
            }
            Authority::Delegated { user, grant, access_hash } => {
                let client_ref = gateway_mcp::lock_access(
                    tx, self.scope(), grant, user, access_hash, Permission::CancelRequests.as_str(),
                )
                .await?
                .ok_or_else(|| ApiError::Unauthorized("invalid MCP credential".into()))?;
                self.lock_member(tx, user, client_ref.as_deref()).await
            }
            Authority::Workflow => Err(ApiError::Internal("invalid cancellation authority".into())),
        }
    }

    async fn lock_api_key(&self, tx: &mut Transaction<'_, Postgres>, permission: Permission) -> ApiResult<()> {
        let (live, message) = match &self.authority {
            Authority::AccountKey(key) => (
                api_keys::lock_gateway_key(tx, self.scope(), key).await?,
                "invalid API key",
            ),
            Authority::ProjectKey { key, principal } => (
                gateway_projects::lock_credential(tx, self.scope(), key, principal, permission.as_str()).await?,
                "invalid project credential",
            ),
            _ => return Ok(()),
        };
        if !live {
            return Err(ApiError::Unauthorized(message.into()));
        }
        Ok(())
    }

    async fn lock_member(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        user: &UserId,
        delegated_client: Option<&str>,
    ) -> ApiResult<()> {
        let member = members::lock_active_membership(tx, &self.account, user)
            .await?
            .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
        let project = gateway_projects::lock_member_access(
            tx, self.scope(), &member.id, MemberRole::ADMINS.contains(&member.role),
        )
        .await?
        .ok_or_else(|| ApiError::NotFound("project not found".into()))?;
        if !role_allows(&project.role, Permission::CancelRequests) {
            return Err(ApiError::Forbidden("requires requests:cancel".into()));
        }
        let project_client = project.client_ref.as_deref();
        if (delegated_client.is_some() && project_client.is_some() && delegated_client != project_client)
            || delegated_client.or(project_client) != self.client_ref.as_deref()
        {
            return Err(ApiError::Forbidden("client scope changed".into()));
        }
        Ok(())
    }
}
