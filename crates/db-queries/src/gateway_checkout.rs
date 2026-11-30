use chrono::{DateTime, Utc};
use ids::{AccountId, GatewayProjectId, SessionId, UserId};
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool};

pub async fn lock_browser_subject<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
    user: &UserId,
    version: i32,
) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT gateway_checkout_lock_subject($1, $2, $3, true)")
        .bind(account.as_str())
        .bind(user.as_str())
        .bind(version)
        .fetch_one(exec)
        .await
}

pub async fn lock_browser_owner<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
    project: &GatewayProjectId,
    user: &UserId,
    session: &SessionId,
    version: i32,
) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT gateway_checkout_lock_owner($1, $2, $3, $4, $5)")
        .bind(account.as_str())
        .bind(project.as_str())
        .bind(user.as_str())
        .bind(session.as_str())
        .bind(version)
        .fetch_one(exec)
        .await
}

pub async fn contains_test_funding(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM gateway_checkout_test_funding)")
        .fetch_one(pool)
        .await
}

#[derive(FromRow)]
pub struct Topup {
    pub id: String,
    pub account_id: String,
    pub processor: String,
    pub merchant: String,
    pub amount_cents: i64,
    pub order_id: Option<String>,
    pub checkout_url: Option<String>,
    pub payment_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub credited_at: Option<DateTime<Utc>>,
    pub refund_status: Option<String>,
    pub refund_id: Option<String>,
    pub refund_requested_at: Option<DateTime<Utc>>,
}

pub struct NewTopup<'a> {
    pub id: &'a str,
    pub account: &'a str,
    pub intent: &'a str,
    pub processor: &'a str,
    pub merchant: &'a str,
    pub cents: i64,
}

pub async fn record(conn: &mut PgConnection, intent: NewTopup<'_>) -> sqlx::Result<Topup> {
    sqlx::query("INSERT INTO gateway_checkout_topups (id, account_id, intent_key, processor, merchant, amount_cents)
                 VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (account_id, intent_key) DO NOTHING")
        .bind(intent.id).bind(intent.account).bind(intent.intent).bind(intent.processor)
        .bind(intent.merchant).bind(intent.cents).execute(&mut *conn).await?;
    sqlx::query_as(
        "SELECT * FROM gateway_checkout_topups WHERE account_id = $1 AND intent_key = $2",
    )
    .bind(intent.account)
    .bind(intent.intent)
    .fetch_one(conn)
    .await
}

#[derive(FromRow)]
pub struct ClaimedLink {
    pub return_url: String,
    pub lease: DateTime<Utc>,
}

pub async fn claim_link(
    conn: &mut PgConnection,
    topup: &Topup,
    return_url: &str,
) -> sqlx::Result<Option<ClaimedLink>> {
    sqlx::query_as(
        "UPDATE gateway_checkout_topups
         SET link_return_url = COALESCE(link_return_url, $3),
             link_lease_until = clock_timestamp() + interval '60 seconds'
         WHERE id = $1 AND account_id = $2 AND order_id IS NULL
           AND (link_lease_until IS NULL OR link_lease_until <= clock_timestamp())
         RETURNING link_return_url AS return_url, link_lease_until AS lease",
    )
    .bind(&topup.id)
    .bind(&topup.account_id)
    .bind(return_url)
    .fetch_optional(conn)
    .await
}

pub async fn store_link(
    conn: &mut PgConnection,
    topup: &Topup,
    claim: &ClaimedLink,
    order: &str,
    url: &str,
) -> sqlx::Result<Option<Topup>> {
    sqlx::query_as(
        "UPDATE gateway_checkout_topups
         SET order_id = $4, checkout_url = $5, link_lease_until = NULL
         WHERE id = $1 AND account_id = $2 AND order_id IS NULL
           AND link_lease_until = $3 AND link_lease_until > clock_timestamp()
         RETURNING *",
    )
    .bind(&topup.id)
    .bind(&topup.account_id)
    .bind(claim.lease)
    .bind(order)
    .bind(url)
    .fetch_optional(conn)
    .await
}

pub async fn get(pool: &PgPool, account: &str, id: &str) -> sqlx::Result<Option<Topup>> {
    sqlx::query_as("SELECT * FROM gateway_checkout_topups WHERE account_id = $1 AND id = $2")
        .bind(account)
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn find_intent(
    pool: &PgPool,
    account: &str,
    intent: &str,
) -> sqlx::Result<Option<Topup>> {
    sqlx::query_as(
        "SELECT * FROM gateway_checkout_topups WHERE account_id = $1 AND intent_key = $2",
    )
    .bind(account)
    .bind(intent)
    .fetch_optional(pool)
    .await
}

pub async fn history(pool: &PgPool, account: &str) -> sqlx::Result<Vec<Topup>> {
    sqlx::query_as(
        "SELECT * FROM gateway_checkout_topups WHERE account_id = $1
                    ORDER BY created_at DESC, id DESC LIMIT 50",
    )
    .bind(account)
    .fetch_all(pool)
    .await
}

pub async fn capture<'e>(
    exec: impl PgExecutor<'e>,
    row: &Topup,
    order: &str,
    payment: &str,
    cents: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT gateway_checkout_capture($1,$2,$3,$4,$5,$6)")
        .bind(&row.id)
        .bind(&row.processor)
        .bind(&row.merchant)
        .bind(order)
        .bind(payment)
        .bind(cents)
        .fetch_one(exec)
        .await
}

#[derive(FromRow)]
pub struct ClaimedRefund {
    #[sqlx(flatten)]
    pub topup: Topup,
    pub lease: DateTime<Utc>,
}

pub enum RefundHold {
    Unavailable,
    Existing,
    Claimed(Box<ClaimedRefund>),
}

pub async fn hold_refund(conn: &mut PgConnection, topup: &Topup) -> sqlx::Result<RefundHold> {
    // Lock the previous state so only the request that reserves funds can
    // claim immediately, before the legacy refund retry time.
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT refund_status FROM gateway_checkout_topups WHERE id = $1 AND account_id = $2 FOR UPDATE",
    )
    .bind(&topup.id)
    .bind(&topup.account_id)
    .fetch_one(&mut *conn)
    .await?;
    if existing.is_some() {
        return Ok(RefundHold::Existing);
    }
    let status: String = sqlx::query_scalar("SELECT gateway_checkout_hold_refund($1,$2)")
        .bind(&topup.id)
        .bind(&topup.account_id)
        .fetch_one(&mut *conn)
        .await?;
    match status.as_str() {
        "unpaid" | "insufficient" => Ok(RefundHold::Unavailable),
        "pending" => claim_refund(
            conn,
            &topup.processor,
            &topup.merchant,
            Some(&topup.id),
            true,
        )
        .await?
        .map(Box::new)
        .map(RefundHold::Claimed)
        .ok_or(sqlx::Error::RowNotFound),
        _ => Err(sqlx::Error::Protocol(
            "unexpected checkout refund hold status".into(),
        )),
    }
}

pub async fn observe_refund(
    conn: &mut PgConnection,
    claim: &ClaimedRefund,
    refund_id: &str,
    status: &str,
) -> sqlx::Result<()> {
    let locked = sqlx::query(
        "UPDATE gateway_checkout_topups
         SET refund_retry_at = clock_timestamp() + interval '15 seconds'
         WHERE id = $1 AND refund_status = 'pending'
           AND refund_retry_at = $2 AND refund_retry_at > clock_timestamp()",
    )
    .bind(&claim.topup.id)
    .bind(claim.lease)
    .execute(&mut *conn)
    .await?;
    if locked.rows_affected() == 0 {
        return Ok(());
    }
    sqlx::query("SELECT gateway_checkout_observe_refund($1,$2,$3)")
        .bind(&claim.topup.id)
        .bind(refund_id)
        .bind(status)
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(FromRow)]
pub struct Event {
    pub event_id: String,
    pub order_id: String,
    pub payment_id: Option<String>,
}

pub async fn ingest<'e>(
    exec: impl PgExecutor<'e>,
    processor: &str,
    merchant: &str,
    event: &Event,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO gateway_checkout_events (processor,merchant,event_id,order_id,payment_id)
                 VALUES ($1,$2,$3,$4,$5) ON CONFLICT (processor,merchant,event_id) DO NOTHING",
    )
    .bind(processor)
    .bind(merchant)
    .bind(&event.event_id)
    .bind(&event.order_id)
    .bind(&event.payment_id)
    .execute(exec)
    .await?;
    Ok(())
}

#[derive(FromRow)]
pub struct ClaimedEvent {
    #[sqlx(flatten)]
    pub event: Event,
    pub lease: DateTime<Utc>,
}

pub async fn claim_due_event(
    pool: &PgPool,
    processor: &str,
    merchant: &str,
) -> sqlx::Result<Option<ClaimedEvent>> {
    sqlx::query_as(
        "WITH due AS (
            SELECT event_id FROM gateway_checkout_events
            WHERE processor = $1 AND merchant = $2
              AND processed_at IS NULL AND retry_at <= statement_timestamp()
            ORDER BY retry_at, event_id LIMIT 1 FOR UPDATE SKIP LOCKED
         )
         UPDATE gateway_checkout_events e SET retry_at = clock_timestamp() + interval '60 seconds'
         FROM due WHERE e.processor = $1 AND e.merchant = $2 AND e.event_id = due.event_id
         RETURNING e.event_id, e.order_id, e.payment_id, e.retry_at AS lease",
    )
    .bind(processor)
    .bind(merchant)
    .fetch_optional(pool)
    .await
}

pub async fn find_order(
    pool: &PgPool,
    processor: &str,
    merchant: &str,
    order: &str,
) -> sqlx::Result<Option<Topup>> {
    sqlx::query_as("SELECT * FROM gateway_checkout_topups WHERE processor = $1 AND merchant = $2 AND order_id = $3")
        .bind(processor).bind(merchant).bind(order).fetch_optional(pool).await
}

pub async fn finish_event(
    conn: &mut PgConnection,
    processor: &str,
    merchant: &str,
    claim: &ClaimedEvent,
    done: bool,
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE gateway_checkout_events SET
            processed_at = CASE WHEN $5 THEN clock_timestamp() END,
            retry_at = clock_timestamp() + interval '15 seconds'
         WHERE processor = $1 AND merchant = $2 AND event_id = $3
           AND retry_at = $4 AND retry_at > clock_timestamp() AND processed_at IS NULL",
    )
    .bind(processor)
    .bind(merchant)
    .bind(&claim.event.event_id)
    .bind(claim.lease)
    .bind(done)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn claim_due_refund(
    pool: &PgPool,
    processor: &str,
    merchant: &str,
    id: Option<&str>,
) -> sqlx::Result<Option<ClaimedRefund>> {
    claim_refund(pool, processor, merchant, id, false).await
}

async fn claim_refund<'e>(
    exec: impl PgExecutor<'e>,
    processor: &str,
    merchant: &str,
    id: Option<&str>,
    just_reserved: bool,
) -> sqlx::Result<Option<ClaimedRefund>> {
    sqlx::query_as(
        "WITH due AS (
            SELECT id FROM gateway_checkout_topups
            WHERE processor = $1 AND merchant = $2 AND refund_status = 'pending'
              AND ($3::text IS NULL OR id = $3)
              AND (refund_retry_at <= statement_timestamp() OR ($4 AND id = $3))
            ORDER BY refund_retry_at, id LIMIT 1 FOR UPDATE SKIP LOCKED
         )
         UPDATE gateway_checkout_topups t SET refund_retry_at = clock_timestamp() + interval '60 seconds'
         FROM due WHERE t.id = due.id RETURNING t.*, t.refund_retry_at AS lease",
    )
    .bind(processor)
    .bind(merchant)
    .bind(id)
    .bind(just_reserved)
    .fetch_optional(exec)
    .await
}
