use chrono::{DateTime, Utc};
use ids::{AccountId, GatewayProjectId};
use sqlx::PgConnection;

pub struct AdminWindow {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

#[derive(serde::Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct AccountUsage {
    pub id: String,
    pub name: String,
    pub status: String,
    pub requests: i64,
    pub estimated_usd_nanos: String,
    pub supplier_settled_usd_nanos: Option<String>,
}

#[derive(serde::Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct ProjectUsage {
    pub id: String,
    pub name: String,
    pub requests: i64,
    pub estimated_usd_nanos: String,
    pub supplier_settled_usd_nanos: Option<String>,
    pub historical_project_key_requests: i64,
}

#[derive(serde::Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct KeyUsage {
    pub id: String,
    pub api_key_ref: String,
    pub label: String,
    pub created_by_user_id: Option<String>,
    pub status: String,
    pub last_used_at: Option<DateTime<Utc>>,
    pub requests: i64,
    pub estimated_usd_nanos: String,
    pub supplier_settled_usd_nanos: Option<String>,
}

pub async fn accounts(
    connection: &mut PgConnection,
    window: AdminWindow,
    after: Option<&str>,
    limit: i64,
) -> sqlx::Result<Vec<AccountUsage>> {
    sqlx::query_as(
        r#"WITH page AS (
             SELECT id, coalesce(business_name, name, placeholder_business_name) AS name, status
             FROM accounts WHERE deleted_at IS NULL AND ($1::text IS NULL OR id > $1)
             ORDER BY id LIMIT $2
           )
           SELECT a.id, a.name, a.status, count(r.id) AS requests,
                  coalesce(sum(r.estimated_usd_nanos), 0)::text AS estimated_usd_nanos,
                  sum(settled.amount_usd_nanos)::text AS supplier_settled_usd_nanos
           FROM page a
           LEFT JOIN gateway_requests r ON r.account_id = a.id AND r.created_at >= $3 AND r.created_at < $4
           LEFT JOIN LATERAL (
             SELECT amount_usd_nanos FROM gateway_supplier_settlements
             WHERE request_id = r.id ORDER BY revision DESC LIMIT 1
           ) settled ON true
           GROUP BY a.id, a.name, a.status ORDER BY a.id"#,
    )
    .bind(after)
    .bind(limit)
    .bind(window.from)
    .bind(window.to)
    .fetch_all(connection)
    .await
}

pub async fn projects(
    connection: &mut PgConnection,
    account: &AccountId,
    window: AdminWindow,
    after: Option<&str>,
    limit: i64,
) -> sqlx::Result<Vec<ProjectUsage>> {
    sqlx::query_as(
        r#"WITH page AS (
             SELECT p.id, p.name
             FROM gateway_projects p JOIN accounts a ON a.id = p.account_id
             WHERE p.account_id = $1 AND a.deleted_at IS NULL AND ($2::text IS NULL OR p.id > $2)
             ORDER BY p.id LIMIT $3
           )
           SELECT p.id, p.name, count(r.id) AS requests,
                  coalesce(sum(r.estimated_usd_nanos), 0)::text AS estimated_usd_nanos,
                  sum(settled.amount_usd_nanos)::text AS supplier_settled_usd_nanos,
                  count(*) FILTER (
                    WHERE left(r.actor_id, 4) = 'svc_' AND r.admitting_key_id IS NULL
                  ) AS historical_project_key_requests
           FROM page p
           LEFT JOIN gateway_requests r ON r.account_id = $1 AND r.project_id = p.id
             AND r.created_at >= $4 AND r.created_at < $5
           LEFT JOIN LATERAL (
             SELECT amount_usd_nanos FROM gateway_supplier_settlements
             WHERE request_id = r.id ORDER BY revision DESC LIMIT 1
           ) settled ON true
           GROUP BY p.id, p.name ORDER BY p.id"#,
    )
    .bind(account.as_str())
    .bind(after)
    .bind(limit)
    .bind(window.from)
    .bind(window.to)
    .fetch_all(connection)
    .await
}

pub async fn keys(
    connection: &mut PgConnection,
    account: &AccountId,
    project: &GatewayProjectId,
    window: AdminWindow,
    after: Option<&str>,
    limit: i64,
) -> sqlx::Result<Vec<KeyUsage>> {
    sqlx::query_as(
        r#"WITH eligible_project AS (
             SELECT p.id, p.account_id, p.is_default
             FROM gateway_projects p JOIN accounts a ON a.id = p.account_id
             WHERE p.account_id = $1 AND p.id = $2 AND a.deleted_at IS NULL
           ), inventory AS (
             SELECT k.id, k.principal_id AS api_key_ref, p.name AS label,
                    (SELECT actor_user_id FROM account_audit_logs
                     WHERE account_id = k.account_id AND target_id = k.id
                       AND event = 'api_key_created' AND target_type = 'gateway_project_key'
                     ORDER BY sid DESC LIMIT 1) AS created_by_user_id, k.expires_at,
                    coalesce(k.revoked_at, p.revoked_at) AS revoked_at,
                    NULL::timestamptz AS last_used_at
             FROM eligible_project s
             JOIN gateway_project_keys k ON k.account_id = s.account_id AND k.project_id = s.id
             JOIN gateway_service_principals p ON p.account_id = k.account_id
               AND p.project_id = k.project_id AND p.id = k.principal_id
             UNION ALL
             SELECT k.id, k.id, k.title, k.created_by_user_id, k.expires_at, k.revoked_at, k.last_used_at
             FROM eligible_project s JOIN api_keys k ON k.account_id = s.account_id
             WHERE s.is_default
           ), page AS (
             SELECT * FROM inventory WHERE ($3::text IS NULL OR id > $3) ORDER BY id LIMIT $4
           )
           SELECT k.id, k.api_key_ref, k.label, k.created_by_user_id,
                  CASE WHEN k.revoked_at IS NOT NULL THEN 'revoked'
                       WHEN k.expires_at <= now() THEN 'expired'
                       ELSE 'active' END AS status,
                  CASE WHEN left(k.id, 4) = 'key_' THEN greatest(k.last_used_at, (
                    SELECT max(r.created_at) FROM gateway_requests r
                    WHERE r.account_id = $1 AND r.project_id = $2 AND r.actor_id = k.id
                  )) ELSE (
                    SELECT r.created_at FROM gateway_requests r
                    WHERE r.account_id = $1 AND r.project_id = $2 AND r.admitting_key_id = k.id
                    ORDER BY r.created_at DESC LIMIT 1
                  ) END AS last_used_at,
                  activity.requests, activity.estimated_usd_nanos, activity.supplier_settled_usd_nanos
           FROM page k
           CROSS JOIN LATERAL (
             SELECT count(*) AS requests,
                    coalesce(sum(r.estimated_usd_nanos), 0)::text AS estimated_usd_nanos,
                    sum(settled.amount_usd_nanos)::text AS supplier_settled_usd_nanos
             FROM gateway_requests r
             LEFT JOIN LATERAL (
               SELECT amount_usd_nanos FROM gateway_supplier_settlements
               WHERE request_id = r.id
               ORDER BY revision DESC LIMIT 1
             ) settled ON true
             WHERE r.account_id = $1 AND r.project_id = $2 AND r.created_at >= $5 AND r.created_at < $6 AND (
               (left(k.id, 4) = 'key_' AND r.actor_id = k.id) OR r.admitting_key_id = k.id
             )
           ) activity
           ORDER BY k.id"#,
    )
    .bind(account.as_str())
    .bind(project.as_str())
    .bind(after)
    .bind(limit)
    .bind(window.from)
    .bind(window.to)
    .fetch_all(connection)
    .await
}
