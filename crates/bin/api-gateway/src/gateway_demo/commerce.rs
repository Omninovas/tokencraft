use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Context};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Extension, Json, Router,
};
use db_queries::gateway_checkout::{
    self as store, ClaimedEvent, ClaimedLink, ClaimedRefund, Event, NewTopup, RefundHold, Topup,
};
use payment_providers::{Attempt, Capture, Processor, RefundRequest};
use rand::RngCore;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Postgres, Transaction};

use super::{
    access::{Access, ScopeQuery},
    consumer_funding,
    readiness::Readiness,
    requests::valid_idempotency_key,
};
use crate::{
    auth::service::sha256_hex,
    error::{ApiError, ApiResult},
    middleware::AuthContext,
    state::AppState,
};

const PACKS: &[i64] = &[1000, 2500, 5000];
// Keep gateway work within the database's 60-second claims.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(50);

#[derive(Clone, Copy, Debug)]
enum CheckoutQueue {
    Events,
    Refunds,
}

#[derive(Clone, Copy, Serialize, utoipa::ToSchema)]
pub(super) struct Commerce {
    managed_credits: bool,
    checkout: bool,
}

impl Commerce {
    pub(super) fn from_env() -> Self {
        Self {
            managed_credits: std::env::var("TOKENCRAFT_ENABLE_MANAGED_CREDITS").as_deref()
                == Ok("true"),
            checkout: false,
        }
    }

    pub(super) fn managed_credits(self) -> bool {
        self.managed_credits
    }

    pub(super) fn with_checkout(mut self, checkout: bool) -> Self {
        self.checkout = checkout;
        self
    }
}

#[utoipa::path(get, path = "/v1/commerce", tag = "billing",
    responses((status = 200, description = "Payment features offered by this deployment.", body = Commerce)))]
pub(super) async fn capabilities(Extension(commerce): Extension<Commerce>) -> Json<Commerce> {
    Json(commerce)
}

pub(super) struct Checkout {
    pool: db::PgPool,
    worker_pool: db::PgPool,
    processors: Vec<Arc<dyn Processor>>,
    console: Url,
    accepting_new: bool,
}

impl Checkout {
    pub(super) fn configured_processors(
        commerce: Commerce,
        environment: &config::Environment,
    ) -> anyhow::Result<Vec<String>> {
        if !commerce.managed_credits {
            return Ok(Vec::new());
        }
        let Some(processors) = std::env::var_os("TOKENCRAFT_CHECKOUT_PROCESSOR") else {
            return Ok(Vec::new());
        };
        let processors = processors
            .to_str()
            .context("invalid checkout processor list")?;
        let ids = payment_providers::configured_ids(processors)?;
        validate_processor_environment(&ids, environment)?;
        Ok(ids.into_iter().map(str::to_owned).collect())
    }

    pub(super) fn load(
        ids: &[String],
        database: &str,
        console: &str,
    ) -> anyhow::Result<Option<Arc<Self>>> {
        if ids.is_empty() {
            return Ok(None);
        }
        let live = ids.iter().any(|id| id == payment_providers::STRIPE_LIVE_ID);
        let accepting_new = std::env::var("TOKENCRAFT_PAUSE_NEW_CHECKOUTS").as_deref() != Ok("true");
        ensure!(
            !live || !accepting_new,
            "live Stripe infrastructure requires new checkouts to be paused"
        );
        let processors = ids
            .iter()
            .map(|id| payment_providers::load(id).map(Arc::from))
            .collect::<anyhow::Result<_>>()?;
        let database: PgConnectOptions = database
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid gateway database URL"))?;
        let checkout_url = std::env::var("TOKENCRAFT_CHECKOUT_DATABASE_URL")
            .context("set TOKENCRAFT_CHECKOUT_DATABASE_URL for the dedicated checkout role")?;
        if live {
            db::verify_hosted_url(&checkout_url).context("validate TOKENCRAFT_CHECKOUT_DATABASE_URL")?;
        }
        let checkout_database: PgConnectOptions = checkout_url
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid checkout database URL"))?;
        ensure!(
            checkout_database.get_host() == database.get_host()
                && checkout_database.get_port() == database.get_port()
                && checkout_database.get_database().is_some()
                && checkout_database.get_database() == database.get_database()
                && checkout_database.get_socket() == database.get_socket()
                && checkout_database.get_username() != database.get_username(),
            "checkout must use the gateway database through a separate login"
        );
        let console = Url::parse(console)?;
        ensure!(
            console.has_host()
                && console.username().is_empty()
                && console.password().is_none()
                && console.query().is_none()
                && console.fragment().is_none()
                && console.path() == "/"
                && (console.scheme() == "https"
                    || console.scheme() == "http"
                        && !live
                        && matches!(console.host_str(), Some("localhost" | "127.0.0.1"))),
            "checkout requires a canonical console origin"
        );
        Ok(Some(Arc::new(Self {
            // Keep background reconciliation from taking all checkout connections.
            pool: PgPoolOptions::new()
                .max_connections(2)
                .connect_lazy_with(checkout_database.clone()),
            worker_pool: PgPoolOptions::new()
                .max_connections(2)
                .connect_lazy_with(checkout_database),
            processors,
            console,
            accepting_new,
        })))
    }

    pub(super) async fn verify_database_access(&self) -> anyhow::Result<()> {
        let granted: bool = sqlx::query_scalar(
            "SELECT has_table_privilege('public.gateway_checkout_events', 'SELECT')
                AND has_table_privilege('public.gateway_checkout_events', 'INSERT')
                AND has_table_privilege('public.gateway_checkout_topups', 'SELECT')
                AND has_function_privilege(
                    'public.gateway_checkout_capture(text,text,text,text,text,bigint)', 'EXECUTE'
                )",
        )
        .fetch_one(&self.pool)
        .await
        .context("verify the dedicated checkout database connection")?;
        ensure!(granted, "apply the dedicated checkout role grants");
        Ok(())
    }

    fn processor(&self, id: &str) -> Option<&dyn Processor> {
        self.processors
            .iter()
            .map(Arc::as_ref)
            .find(|p| p.provider().id == id)
    }

    fn binding(&self, topup: &Topup) -> Option<&dyn Processor> {
        self.processor(&topup.processor)
            .filter(|p| p.merchant() == topup.merchant)
    }

    fn view(&self, topup: Topup) -> TopupView {
        let enabled = self.binding(&topup).is_some();
        let mut view = TopupView::from(topup);
        if !enabled {
            view.checkout_url = None;
            view.refundable = false;
        }
        view
    }

    async fn create_link(
        &self,
        processor: &dyn Processor,
        topup: &Topup,
        claim: &ClaimedLink,
    ) -> ApiResult<Option<Topup>> {
        let return_url = Url::parse(&claim.return_url)
            .context("invalid recorded checkout return URL")
            .map_err(processor_error)?;
        tokio::time::timeout(CLAIM_TIMEOUT, async {
            let link = processor
                .create(attempt(topup), return_url)
                .await
                .map_err(processor_error)?;
            let mut tx = Self::begin_settlement(&self.pool).await?;
            let stored =
                store::store_link(&mut tx, topup, claim, &link.order, link.url.as_str()).await?;
            tx.commit().await?;
            Ok(stored)
        })
        .await
        .context("checkout link creation timed out")
        .map_err(processor_error)?
    }

    async fn capture(
        &self,
        processor: &dyn Processor,
        topup: &Topup,
        payment: Option<&str>,
    ) -> ApiResult<bool> {
        let Some(order) = &topup.order_id else {
            return Ok(false);
        };
        let Some(evidence) = readback(processor, topup, order, payment).await? else {
            return Ok(false);
        };
        store::capture(&self.pool, topup, order, &evidence.payment, evidence.cents).await?;
        Ok(true)
    }

    async fn refresh_refund(&self, processor: &dyn Processor, id: &str) -> ApiResult<()> {
        if let Some(claim) = store::claim_due_refund(
            &self.pool,
            processor.provider().id,
            processor.merchant(),
            Some(id),
        )
        .await?
        {
            Self::process_refund(&self.pool, processor, &claim).await?;
        }
        Ok(())
    }

    async fn process_refund(
        pool: &db::PgPool,
        processor: &dyn Processor,
        claim: &ClaimedRefund,
    ) -> ApiResult<()> {
        tokio::time::timeout(CLAIM_TIMEOUT, Self::reconcile_refund(pool, processor, claim))
            .await
            .context("checkout refund timed out")
            .map_err(processor_error)?
    }

    async fn reconcile_refund(
        pool: &db::PgPool,
        processor: &dyn Processor,
        claim: &ClaimedRefund,
    ) -> ApiResult<()> {
        let topup = &claim.topup;
        let refund = processor
            .refund(RefundRequest {
                attempt: attempt(topup),
                payment: topup
                    .payment_id
                    .as_deref()
                    .context("missing checkout payment")
                    .map_err(processor_error)?,
                refund: topup.refund_id.as_deref(),
                requested_at: topup
                    .refund_requested_at
                    .context("missing checkout refund start time")
                    .map_err(processor_error)?,
            })
            .await
            .map_err(processor_error)?;
        let mut tx = Self::begin_settlement(pool).await?;
        store::observe_refund(&mut tx, claim, &refund.id, refund.state.as_str()).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn begin_settlement(pool: &db::PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout = '12s'")
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    pub(super) fn spawn(self: Arc<Self>, readiness: Arc<Readiness>) {
        for processor in &self.processors {
            for queue in [CheckoutQueue::Events, CheckoutQueue::Refunds] {
                let checkout = Arc::clone(&self);
                let processor = Arc::clone(processor);
                let readiness = Arc::clone(&readiness);
                readiness.tasks().spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_secs(2));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    while readiness.work_tick(&mut tick).await {
                        let processor = processor.as_ref();
                        let result = match queue {
                            CheckoutQueue::Events => {
                                checkout.process_events(processor, &readiness).await
                            }
                            CheckoutQueue::Refunds => {
                                checkout.process_refunds(processor, &readiness).await
                            }
                        };
                        if let Err(error) = result {
                            tracing::warn!(%error, ?queue, processor = processor.provider().id, "checkout work will be retried");
                        }
                    }
                });
            }
        }
    }

    async fn process_events(
        &self,
        processor: &dyn Processor,
        readiness: &Readiness,
    ) -> sqlx::Result<()> {
        let (id, merchant) = (processor.provider().id, processor.merchant());
        for _ in 0..10 {
            if !readiness.accepts_work() {
                break;
            }
            let Some(claim) = store::claim_due_event(&self.worker_pool, id, merchant).await? else {
                break;
            };
            match tokio::time::timeout(CLAIM_TIMEOUT, self.reconcile_event(processor, &claim)).await {
                Ok(result) => result?,
                Err(_) => tracing::warn!(processor = id, "checkout event timed out"),
            }
        }
        Ok(())
    }

    async fn process_refunds(
        &self,
        processor: &dyn Processor,
        readiness: &Readiness,
    ) -> sqlx::Result<()> {
        let (id, merchant) = (processor.provider().id, processor.merchant());
        for _ in 0..5 {
            if !readiness.accepts_work() {
                break;
            }
            let Some(claim) = store::claim_due_refund(&self.worker_pool, id, merchant, None).await? else {
                break;
            };
            if let Err(error) = Self::process_refund(&self.worker_pool, processor, &claim).await {
                tracing::warn!(?error, "checkout refund will be retried");
            }
        }
        Ok(())
    }

    async fn reconcile_event(
        &self,
        processor: &dyn Processor,
        claim: &ClaimedEvent,
    ) -> sqlx::Result<()> {
        let (id, merchant) = (processor.provider().id, processor.merchant());
        let event = &claim.event;
        let row = store::find_order(&self.worker_pool, id, merchant, &event.order_id).await?;
        let hint = event.payment_id.as_deref();
        let (done, evidence) = match &row {
            Some(row)
                if row
                    .payment_id
                    .as_deref()
                    .is_some_and(|payment| hint.is_none_or(|hint| payment == hint)) =>
            {
                (true, None)
            }
            Some(row) => {
                let evidence = readback(processor, row, &event.order_id, hint)
                    .await
                    .unwrap_or_default();
                (evidence.is_some(), evidence)
            }
            None => (false, None),
        };

        let mut tx = Self::begin_settlement(&self.worker_pool).await?;
        // Lock the still-current event before writing the journal. If the
        // posting fails, PostgreSQL rolls back the acknowledgement as well.
        if !store::finish_event(&mut tx, id, merchant, claim, done).await? {
            return tx.rollback().await;
        }
        if let (Some(row), Some(evidence)) = (row, evidence) {
            store::capture(
                &mut *tx,
                &row,
                &event.order_id,
                &evidence.payment,
                evidence.cents,
            )
            .await?;
        }
        tx.commit().await
    }
}

fn validate_processor_environment(
    ids: &[&str],
    environment: &config::Environment,
) -> anyhow::Result<()> {
    if ids.contains(&payment_providers::STRIPE_LIVE_ID) {
        ensure!(
            ids.len() == 1 && *environment == config::Environment::Prod,
            "live Stripe checkout requires production and a dedicated processor configuration"
        );
    } else {
        ensure!(environment.is_dev(), "test checkout requires development");
    }
    Ok(())
}

fn attempt(topup: &Topup) -> Attempt<'_> {
    Attempt {
        id: &topup.id,
        amount_cents: topup.amount_cents,
        created_at: topup.created_at,
    }
}

async fn readback(
    processor: &dyn Processor,
    topup: &Topup,
    order: &str,
    payment: Option<&str>,
) -> ApiResult<Option<Capture>> {
    processor
        .readback(attempt(topup), order, payment)
        .await
        .map_err(processor_error)
}

fn processor_error(error: anyhow::Error) -> ApiError {
    tracing::warn!(%error, "checkout processor operation failed");
    ApiError::ServiceUnavailable(
        "Checkout is temporarily unavailable. Retry the same attempt.".into(),
    )
}

struct CheckoutOwner {
    access: Access,
    auth: AuthContext,
}

impl CheckoutOwner {
    async fn resolve(state: &AppState, auth: AuthContext, query: ScopeQuery) -> ApiResult<Self> {
        let access = consumer_funding::session_access(state, auth.clone(), query).await?;
        let mut conn = state.pool.acquire().await?;
        if !consumer_funding::owner_scope(&mut conn, access.scope(), &access.actor_id, true).await? {
            return Err(owner_required());
        }
        Ok(Self { access, auth })
    }

    fn account(&self) -> &str {
        self.access.scope().account.as_str()
    }

    async fn begin_write(&self, checkout: &Checkout) -> ApiResult<Transaction<'static, Postgres>> {
        let mut tx = checkout.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
        let scope = self.access.scope();
        let result = store::lock_browser_subject(
            &mut *tx, scope.account, &self.auth.user.id, self.auth.user.session_version,
        ).await?;
        require_browser_authority(&result)?;
        Ok(tx)
    }

    async fn commit_authorized(&self, mut tx: Transaction<'_, Postgres>) -> ApiResult<()> {
        let scope = self.access.scope();
        let result = store::lock_browser_owner(
            &mut *tx, scope.account, scope.project, &self.auth.user.id,
            &self.auth.session_id, self.auth.user.session_version,
        ).await?;
        require_browser_authority(&result)?;
        tx.commit().await?;
        Ok(())
    }

    async fn recheck(&self, checkout: &Checkout) -> ApiResult<()> {
        self.commit_authorized(checkout.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?).await
    }
}

fn owner_required() -> ApiError {
    ApiError::Forbidden("Checkout requires the owner's personal default project.".into())
}

fn require_browser_authority(result: &str) -> ApiResult<()> {
    match result {
        "authorized" => Ok(()),
        "unauthorized" => Err(ApiError::Unauthorized("invalid session".into())),
        "not_found" => Err(ApiError::NotFound("account not found".into())),
        "forbidden" => Err(owner_required()),
        _ => Err(ApiError::Internal("invalid checkout authorization result".into())),
    }
}

async fn find(checkout: &Checkout, account: &str, id: &str) -> ApiResult<Topup> {
    store::get(&checkout.pool, account, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("Unknown top-up.".into()))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Purchase {
    amount_cents: i64,
    /// Omit to use the deployment's default processor for a new intent.
    processor: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct PurchaseHistory {
    amounts_cents: &'static [i64],
    processors: Vec<ProcessorOption>,
    topups: Vec<TopupView>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct ProcessorOption {
    id: &'static str,
    label: &'static str,
    methods: &'static [&'static str],
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct TopupView {
    id: String,
    processor: String,
    amount_cents: i64,
    status: &'static str,
    checkout_url: Option<String>,
    created_at: String,
    refundable: bool,
    refund_pending: bool,
}

impl From<Topup> for TopupView {
    fn from(topup: Topup) -> Self {
        let status = match topup.refund_status.as_deref() {
            Some("pending") => "refund_pending",
            Some("refunded") => "refunded",
            Some("failed") => "refund_failed",
            _ if topup.credited_at.is_some() => "credited",
            _ => "pending",
        };
        Self {
            id: topup.id,
            processor: topup.processor,
            amount_cents: topup.amount_cents,
            status,
            checkout_url: topup.checkout_url.filter(|_| status == "pending"),
            refundable: status == "credited",
            refund_pending: status == "refund_pending",
            created_at: topup.created_at.to_rfc3339(),
        }
    }
}

#[utoipa::path(get, path = "/v1/billing/topups", tag = "billing", params(ScopeQuery),
    security(("session_cookie" = [])),
    responses((status = 200, description = "The latest checkout attempts for the account owner.", body = PurchaseHistory)))]
pub(super) async fn history(
    State(state): State<AppState>,
    Extension(checkout): Extension<Arc<Checkout>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<PurchaseHistory>> {
    let owner = CheckoutOwner::resolve(&state, auth, query).await?;
    let rows = store::history(&checkout.pool, owner.account()).await?;
    owner.recheck(&checkout).await?;
    Ok(Json(PurchaseHistory {
        amounts_cents: if checkout.accepting_new { PACKS } else { &[] },
        processors: checkout
            .processors
            .iter()
            .map(|processor| {
                let provider = processor.provider();
                ProcessorOption {
                    id: provider.id,
                    label: provider.label,
                    methods: provider.methods,
                }
            })
            .collect(),
        topups: rows.into_iter().map(|row| checkout.view(row)).collect(),
    }))
}

#[utoipa::path(post, path = "/v1/billing/topups", tag = "billing", params(ScopeQuery,
    ("Idempotency-Key" = String, Header, description = "Stable key for one checkout intent.")),
    request_body = Purchase, security(("session_cookie" = [])),
    responses((status = 200, description = "The recorded checkout attempt.", body = TopupView),
              (status = 503, description = "Checkout creation is in progress or temporarily unavailable. Retry with the same Idempotency-Key.", body = crate::error::GatewayError)))]
pub(super) async fn create(
    State(state): State<AppState>,
    Extension(checkout): Extension<Arc<Checkout>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
    headers: HeaderMap,
    Json(purchase): Json<Purchase>,
) -> ApiResult<Json<TopupView>> {
    let owner = CheckoutOwner::resolve(&state, auth, query).await?;
    let account = owner.account();
    let mut keys = headers.get_all("idempotency-key").iter();
    let key = keys
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| keys.next().is_none() && valid_idempotency_key(value))
        .ok_or_else(|| ApiError::BadRequest("Supply one valid Idempotency-Key.".into()))?;
    if !PACKS.contains(&purchase.amount_cents) {
        return Err(ApiError::BadRequest("Choose a listed credit pack.".into()));
    }
    let intent = sha256_hex(key);
    let mut row = match store::find_intent(&checkout.pool, account, &intent).await? {
        Some(row) => row,
        None if !checkout.accepting_new => {
            return Err(ApiError::Conflict("New checkouts are paused.".into()));
        }
        None => {
            let processor = match purchase.processor.as_deref() {
                Some(id) => checkout.processor(id).ok_or_else(|| {
                    ApiError::BadRequest("Choose a listed payment processor.".into())
                })?,
                None => checkout.processors[0].as_ref(),
            };
            let mut bytes = [0; 16];
            rand::rngs::OsRng.fill_bytes(&mut bytes);
            let mut tx = owner.begin_write(&checkout).await?;
            let row = store::record(
                &mut tx,
                NewTopup {
                    id: &hex::encode(bytes),
                    account,
                    intent: &intent,
                    processor: processor.provider().id,
                    merchant: processor.merchant(),
                    cents: purchase.amount_cents,
                },
            )
            .await?;
            owner.commit_authorized(tx).await?;
            row
        }
    };
    let processor = checkout
        .binding(&row)
        .filter(|_| {
            row.amount_cents == purchase.amount_cents
                && purchase
                    .processor
                    .as_deref()
                    .is_none_or(|id| id == row.processor)
        })
        .ok_or_else(|| {
            ApiError::Conflict(
                "That checkout key already identifies a different intent or inactive processor."
                    .into(),
            )
        })?;
    if row.order_id.is_none() {
        let mut url = checkout.console.clone();
        url.path_segments_mut()
            .expect("console has an origin")
            .clear()
            .extend(["dashboard", account, "billing"]);
        url.query_pairs_mut().append_pair("topup", &row.id);
        let mut tx = owner.begin_write(&checkout).await?;
        let claim = store::claim_link(&mut tx, &row, url.as_str()).await?;
        owner.commit_authorized(tx).await?;
        let stored = match claim {
            Some(claim) => checkout.create_link(processor, &row, &claim).await?,
            None => None,
        };
        row = match stored {
            Some(stored) => stored,
            None => find(&checkout, account, &row.id).await?,
        };
    }
    owner.recheck(&checkout).await?;
    if row.checkout_url.is_none() {
        return Err(ApiError::ServiceUnavailable(
            "Checkout link creation is in progress. Retry with the same Idempotency-Key.".into(),
        ));
    }
    Ok(Json(checkout.view(row)))
}

#[utoipa::path(get, path = "/v1/billing/topups/{id}", tag = "billing", params(ScopeQuery,
    ("id" = String, Path, description = "Checkout attempt ID.")),
    security(("session_cookie" = [])),
    responses((status = 200, description = "Current checkout status.", body = TopupView)))]
pub(super) async fn status(
    State(state): State<AppState>,
    Extension(checkout): Extension<Arc<Checkout>>,
    auth: AuthContext,
    Path(id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<TopupView>> {
    let owner = CheckoutOwner::resolve(&state, auth, query).await?;
    let row = find(&checkout, owner.account(), &id).await?;
    owner.recheck(&checkout).await?;
    let Some(processor) = checkout.binding(&row) else {
        return Ok(Json(checkout.view(row)));
    };
    if row.credited_at.is_none() {
        checkout.capture(processor, &row, None).await?;
    } else if row.refund_status.as_deref() == Some("pending") {
        checkout.refresh_refund(processor, &row.id).await?;
    }
    let row = find(&checkout, owner.account(), &id).await?;
    owner.recheck(&checkout).await?;
    Ok(Json(checkout.view(row)))
}

#[utoipa::path(post, path = "/v1/billing/topups/{id}/refund", tag = "billing", params(ScopeQuery,
    ("id" = String, Path, description = "Checkout attempt ID.")),
    security(("session_cookie" = [])),
    responses((status = 200, description = "Current refund status.", body = TopupView)))]
pub(super) async fn refund(
    State(state): State<AppState>,
    Extension(checkout): Extension<Arc<Checkout>>,
    auth: AuthContext,
    Path(id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<TopupView>> {
    let owner = CheckoutOwner::resolve(&state, auth, query).await?;
    let row = find(&checkout, owner.account(), &id).await?;
    let unavailable = || ApiError::Conflict("This top-up is unavailable for a full refund.".into());
    let processor = checkout.binding(&row).ok_or_else(unavailable)?;
    let hold = if row.refund_status.is_none() {
        let mut tx = owner.begin_write(&checkout).await?;
        let hold = store::hold_refund(&mut tx, &row).await?;
        owner.commit_authorized(tx).await?;
        hold
    } else {
        owner.recheck(&checkout).await?;
        RefundHold::Existing
    };
    match hold {
        RefundHold::Unavailable => return Err(unavailable()),
        RefundHold::Existing => checkout.refresh_refund(processor, &row.id).await?,
        RefundHold::Claimed(claim) => Checkout::process_refund(&checkout.pool, processor, &claim).await?,
    }
    let row = find(&checkout, owner.account(), &id).await?;
    owner.recheck(&checkout).await?;
    Ok(Json(checkout.view(row)))
}

async fn confirm_fixture(
    State(state): State<AppState>,
    Extension(checkout): Extension<Arc<Checkout>>,
    auth: AuthContext,
    Path(id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<TopupView>> {
    let owner = CheckoutOwner::resolve(&state, auth, query).await?;
    let row = find(&checkout, owner.account(), &id).await?;
    let order = row
        .order_id
        .as_ref()
        .ok_or_else(|| ApiError::Conflict("Create the checkout link first.".into()))?;
    let processor = checkout
        .binding(&row)
        .filter(|p| p.provider().id == "fixture")
        .ok_or_else(|| ApiError::Conflict("This top-up belongs to another processor.".into()))?;
    let payment = format!("fixture-{id}");
    let event = Event {
        event_id: format!("fixture-event-{id}"),
        order_id: order.clone(),
        payment_id: Some(payment.clone()),
    };
    let mut tx = owner.begin_write(&checkout).await?;
    store::ingest(
        &mut *tx,
        processor.provider().id,
        processor.merchant(),
        &event,
    )
    .await?;
    owner.commit_authorized(tx).await?;
    checkout.capture(processor, &row, Some(&payment)).await?;
    let row = find(&checkout, owner.account(), &id).await?;
    owner.recheck(&checkout).await?;
    Ok(Json(checkout.view(row)))
}

#[derive(Clone)]
struct WebhookProcessor(&'static str);

async fn processor_event(
    Extension(checkout): Extension<Arc<Checkout>>,
    Extension(WebhookProcessor(id)): Extension<WebhookProcessor>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let processor = checkout
        .processor(id)
        .expect("webhook processor is configured");
    let Some(event) = processor
        .event(&headers, &body)
        .await
        .map_err(|_| ApiError::Unauthorized("Invalid payment event.".into()))?
    else {
        return Ok(StatusCode::NO_CONTENT);
    };
    store::ingest(
        &checkout.pool,
        id,
        processor.merchant(),
        &Event {
            event_id: event.id,
            order_id: event.order,
            payment_id: event.payment,
        },
    )
    .await?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) fn routes(checkout: Arc<Checkout>) -> Router<AppState> {
    let mut router = Router::new()
        .route("/v1/billing/topups", get(history).post(create))
        .route("/v1/billing/topups/:id", get(status))
        .route("/v1/billing/topups/:id/refund", post(refund));
    if checkout.processor("fixture").is_some() {
        router = router.route(
            "/v1/billing/topups/:id/confirm-fixture",
            post(confirm_fixture),
        );
    }
    for processor in &checkout.processors {
        let provider = processor.provider();
        if let Some(slug) = provider.webhook {
            router = router.route(
                &format!("/v1/billing/webhooks/{slug}"),
                post(processor_event)
                    .route_layer(Extension(WebhookProcessor(provider.id)))
                    .layer(DefaultBodyLimit::max(64 * 1024)),
            );
        }
    }
    router.layer(Extension(checkout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::Environment;
    use payment_providers::STRIPE_LIVE_ID;

    #[test]
    fn hosted_checkout_cannot_use_test_processors() {
        assert!(validate_processor_environment(&[STRIPE_LIVE_ID], &Environment::Prod).is_ok());
        for environment in [Environment::Dev, Environment::Stage, Environment::Test] {
            assert!(validate_processor_environment(&[STRIPE_LIVE_ID], &environment).is_err());
        }
        for processor in ["stripe_test", "fixture", "square_sandbox", "paypal_sandbox"] {
            assert!(validate_processor_environment(&[processor], &Environment::Dev).is_ok());
            assert!(validate_processor_environment(&[processor], &Environment::Prod).is_err());
            assert!(validate_processor_environment(&[STRIPE_LIVE_ID, processor], &Environment::Prod).is_err());
        }
    }
}
