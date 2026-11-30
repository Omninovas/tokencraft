use ids::{AccountId, GatewayProjectId, GatewayRequestId};
use sqlx::{PgConnection, PgExecutor};

pub enum Reservation {
    Reserved,
    Paused,
    Insufficient,
}

pub async fn reserve(
    conn: &mut PgConnection,
    request: &GatewayRequestId,
) -> sqlx::Result<Reservation> {
    let decision = sqlx::query_scalar!(
        r#"SELECT gateway_credit_reserve($1) AS "decision!""#,
        request.as_str(),
    )
    .fetch_one(conn)
    .await?;
    match decision.as_str() {
        "reserved" => Ok(Reservation::Reserved),
        "paused" => Ok(Reservation::Paused),
        "insufficient" => Ok(Reservation::Insufficient),
        _ => Err(sqlx::Error::Protocol("unknown managed credit reservation outcome".into())),
    }
}

pub struct Balance {
    pub posted: i64,
    pub reserved: i64,
    pub paused: bool,
}

pub async fn balance<'e>(exec: impl PgExecutor<'e>, account: &AccountId) -> sqlx::Result<Balance> {
    sqlx::query_as!(
        Balance,
        r#"SELECT coalesce(a.posted_usd_nanos, 0) AS "posted!",
                  coalesce(a.reserved_usd_nanos, 0) AS "reserved!", c.paused
           FROM gateway_credit_admission_control c
           LEFT JOIN gateway_credit_accounts a ON a.account_id = $1
           WHERE c.singleton"#,
        account.as_str(),
    )
    .fetch_one(exec)
    .await
}

pub struct RequestCharge {
    pub amount: i64,
    pub status: String,
    pub debit: Option<i64>,
}

#[derive(sqlx::FromRow)]
pub struct CreditDebit {
    pub request_id: String,
    pub amount_usd_nanos: i64,
    pub posted_at: chrono::DateTime<chrono::Utc>,
}

pub async fn recent_debits(
    conn: &mut PgConnection,
    account: &AccountId,
    project: &GatewayProjectId,
) -> sqlx::Result<Vec<CreditDebit>> {
    sqlx::query_as(
        "SELECT p.request_id, -p.amount_usd_nanos AS amount_usd_nanos, p.posted_at
         FROM gateway_credit_postings p
         JOIN gateway_credit_holds h ON h.request_id = p.request_id AND h.account_id = p.account_id
         WHERE p.account_id = $1 AND h.project_id = $2
         ORDER BY p.posted_at DESC, p.source_ref DESC LIMIT 50",
    )
    .bind(account.as_str())
    .bind(project.as_str())
    .fetch_all(conn)
    .await
}

pub async fn charge<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
    project: &GatewayProjectId,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<RequestCharge>> {
    sqlx::query_as!(
        RequestCharge,
        r#"SELECT h.amount_usd_nanos AS amount, h.status, -p.amount_usd_nanos AS "debit?"
           FROM gateway_credit_holds h
           LEFT JOIN gateway_credit_postings p ON p.request_id = h.request_id AND p.account_id = h.account_id
           WHERE h.account_id = $1 AND h.project_id = $2 AND h.request_id = $3"#,
        account.as_str(), project.as_str(), request.as_str(),
    )
    .fetch_optional(exec)
    .await
}
