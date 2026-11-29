use chrono::{DateTime, Utc};
use ids::GatewayRequestId;
use sqlx::PgExecutor;

use crate::gateway_requests::RequestScope;

pub struct SettlementTarget {
    pub mode: SettlementMode,
    pub provider: String,
    pub estimated_usd_nanos: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum SettlementMode {
    Ineligible,
    Eligible,
    ReversalOnly,
}

impl SettlementMode {
    pub fn reversal_available(self, latest: Option<&Posting>) -> bool {
        self == Self::ReversalOnly && latest.is_some_and(|posting| posting.amount_usd_nanos > 0)
    }
}

pub async fn target<'e>(
    exec: impl PgExecutor<'e>,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<SettlementTarget>> {
    sqlx::query_as!(
        SettlementTarget,
        r#"SELECT public.gateway_supplier_settlement_mode(r) AS "mode!: SettlementMode",
                  provider, estimated_usd_nanos
           FROM gateway_requests r WHERE id = $1 AND account_id = $2 AND project_id = $3
           FOR UPDATE OF r"#,
        request.as_str(),
        scope.account.as_str(),
        scope.project.as_str(),
    )
    .fetch_optional(exec)
    .await
}

pub struct Posting {
    pub revision: i32,
    pub amount_usd_nanos: i64,
    pub delta_usd_nanos: i64,
    pub evidence_ref: String,
    pub recorded_at: DateTime<Utc>,
}

pub async fn history<'e>(
    exec: impl PgExecutor<'e>,
    request: &GatewayRequestId,
    limit: i64,
) -> sqlx::Result<Vec<Posting>> {
    sqlx::query_as!(
        Posting,
        "SELECT revision, amount_usd_nanos, delta_usd_nanos, evidence_ref, recorded_at
         FROM gateway_supplier_settlements WHERE request_id = $1 ORDER BY revision DESC LIMIT $2",
        request.as_str(),
        limit,
    )
    .fetch_all(exec)
    .await
}

pub async fn replay<'e>(
    exec: impl PgExecutor<'e>,
    request: &GatewayRequestId,
    key: &str,
) -> sqlx::Result<Option<Posting>> {
    sqlx::query_as!(
        Posting,
        "SELECT revision, amount_usd_nanos, delta_usd_nanos, evidence_ref, recorded_at
         FROM gateway_supplier_settlements WHERE request_id = $1 AND idempotency_digest = $2",
        request.as_str(),
        key,
    )
    .fetch_optional(exec)
    .await
}

pub struct NewPosting<'a> {
    pub request: &'a GatewayRequestId,
    pub revision: i32,
    pub amount_usd_nanos: i64,
    pub evidence_ref: &'a str,
    pub idempotency_digest: &'a str,
}

pub async fn append<'e>(
    exec: impl PgExecutor<'e>,
    posting: NewPosting<'_>,
) -> sqlx::Result<Posting> {
    sqlx::query_as!(
        Posting,
        "INSERT INTO gateway_supplier_settlements
           (request_id, revision, amount_usd_nanos, evidence_ref, idempotency_digest)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING revision, amount_usd_nanos, delta_usd_nanos, evidence_ref, recorded_at",
        posting.request.as_str(),
        posting.revision,
        posting.amount_usd_nanos,
        posting.evidence_ref,
        posting.idempotency_digest,
    )
    .fetch_one(exec)
    .await
}
