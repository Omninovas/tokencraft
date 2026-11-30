use std::sync::LazyLock;

use enums::MemberRole;
use ids::{AccountId, AccountMemberId, GatewayProjectId, UserId};
use sqlx::PgExecutor;

use super::ProjectAccess;

static ADMIN_ROLE_NAMES: LazyLock<Vec<String>> =
    LazyLock::new(|| MemberRole::ADMINS.iter().map(|role| role.as_str().to_owned()).collect());

#[derive(Default)]
pub struct ProjectFilter<'a> {
    pub project: Option<&'a GatewayProjectId>,
    pub membership: Option<&'a AccountMemberId>,
    pub admin: bool,
    pub default_only: bool,
}

pub async fn list_projects<'e, E: PgExecutor<'e>>(
    exec: E,
    account: &AccountId,
    filter: ProjectFilter<'_>,
) -> sqlx::Result<Vec<ProjectAccess>> {
    sqlx::query_as!(
        ProjectAccess,
        r#"SELECT p.id AS "id: GatewayProjectId", p.name, p.is_default,
             CASE WHEN $4 THEN 'admin' WHEN p.is_default THEN 'developer' ELSE g.role END AS "role!",
             CASE WHEN $4 OR p.is_default THEN NULL ELSE g.client_ref END AS "client_ref?"
           FROM gateway_projects p LEFT JOIN gateway_project_grants g
             ON g.account_id = p.account_id AND g.project_id = p.id AND g.membership_id = $3
           WHERE p.account_id = $1 AND ($2::text IS NULL OR p.id = $2)
             AND (NOT $5 OR p.is_default) AND ($4 OR p.is_default OR g.role IS NOT NULL)
           ORDER BY p.is_default DESC, p.name, p.id"#,
        account.as_str(), filter.project.map(GatewayProjectId::as_str),
        filter.membership.map(AccountMemberId::as_str), filter.admin, filter.default_only,
    ).fetch_all(exec).await
}

/// Read membership, project grants and the effective role in one statement.
/// A live member with no visible projects returns an empty list.
pub async fn list_member_projects<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
    user: &UserId,
    project: Option<&GatewayProjectId>,
    default_only: bool,
) -> sqlx::Result<Option<Vec<ProjectAccess>>> {
    let rows = sqlx::query!(
        r#"SELECT visible.id AS "id?: GatewayProjectId", visible.name AS "name?",
                  visible.is_default AS "is_default?", visible.role AS "role?", visible.client_ref
           FROM account_members m JOIN accounts a ON a.id = m.account_id
           LEFT JOIN LATERAL (
               SELECT p.id, p.name, p.is_default,
                      CASE WHEN m.role = ANY($5) THEN 'admin'
                           WHEN p.is_default THEN 'developer' ELSE g.role END AS role,
                      CASE WHEN m.role = ANY($5) OR p.is_default THEN NULL ELSE g.client_ref END AS client_ref
               FROM gateway_projects p LEFT JOIN gateway_project_grants g
                 ON g.account_id = p.account_id AND g.project_id = p.id AND g.membership_id = m.id
               WHERE p.account_id = m.account_id AND ($3::text IS NULL OR p.id = $3)
                 AND (NOT $4 OR p.is_default) AND (m.role = ANY($5) OR p.is_default OR g.role IS NOT NULL)
           ) visible ON true
           WHERE m.account_id = $1 AND m.user_id = $2 AND a.status = 'active' AND a.deleted_at IS NULL
           ORDER BY visible.is_default DESC, visible.name, visible.id"#,
        account.as_str(),
        user.as_str(),
        project.map(GatewayProjectId::as_str),
        default_only,
        ADMIN_ROLE_NAMES.as_slice(),
    )
    .fetch_all(exec)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut projects = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(id) = row.id else { continue };
        let (Some(name), Some(is_default), Some(role)) = (row.name, row.is_default, row.role) else {
            return Err(sqlx::Error::Protocol("incomplete project access row".into()));
        };
        projects.push(ProjectAccess { id, name, is_default, role, client_ref: row.client_ref });
    }
    Ok(Some(projects))
}
