use std::future::Future;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, LazyLock,
};
use std::time::Duration;

use serde::Serialize;
use sqlx::{PgConnection, Postgres, Transaction};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::capacity::POOL_SLOTS;
use crate::error::{ApiError, ApiResult};

// History and reports share four slots. Routing must remain available while
// those slots are busy, including when a submission first needs a quote.
const MAX_READS: usize = 4;
const MAX_HISTORY_READS: usize = 2;
const MAX_HISTORY_WAITERS: usize = 2;
const HISTORY_QUEUE_WAIT: Duration = Duration::from_millis(75);
const MAX_ROUTING_READS: usize = 2;
pub(super) const MAX_CHAT_READS_PER_STYLE: usize = 2;
const CONNECTION_WAIT: Duration = Duration::from_secs(1);
const REPORT_DEADLINE_MS: i32 = 8_000;
const HISTORY_DEADLINE_MS: i32 = 4_000;
const SCOPED_READ_WAIT: Duration = Duration::from_secs(2);
const SCOPED_QUEUE_WAIT: Duration = Duration::from_millis(250);
const SCOPED_STATEMENT_MS: i32 = 2_500;
const CHAT_READ_DEADLINE_MS: i32 = 1_000;
const SHORT_READ_WAIT: Duration = Duration::from_millis(500);
const SHORT_STATEMENT_MS: i32 = 350;
const CREDENTIAL_READ_LIMIT: usize = 4;
const SNAPSHOT_READ: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";
const AUTHORITY_READ: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY";
static COMMUNITY_READS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));
static CATALOG_RATE_READS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));
static INPUT_ASSET_READS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2));
static RECEIPT_READS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2));
static STATUS_READS: LazyLock<Lane> = LazyLock::new(|| Lane::new(4));
static RESULT_READS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2));
static CONTENT_READS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2));
static EXPORT_READS: LazyLock<Lane> = LazyLock::new(|| Lane::new(4));
static CREDENTIAL_READS: LazyLock<[Lane; 5]> =
    LazyLock::new(|| std::array::from_fn(|_| Lane::new(2)));
static SCOPE_READS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2));
static CREDENTIAL_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(CREDENTIAL_READ_LIMIT)));
static CREDENTIAL_RESERVE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));
static RESULT_BUFFERS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2));

struct Lane {
    permits: Arc<Semaphore>,
    limit: usize,
    rejected: AtomicU64,
    timed_out: AtomicU64,
}

impl Lane {
    fn new(limit: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(limit)),
            limit,
            rejected: AtomicU64::new(0),
            timed_out: AtomicU64::new(0),
        }
    }

    fn active(&self) -> usize {
        self.limit - self.permits.available_permits()
    }
}

struct Shared {
    permits: Arc<Semaphore>,
    usage: Lane,
    history: Lane,
    history_waiters: Semaphore,
    routing: Lane,
}

#[derive(Serialize)]
pub(super) struct ReadSignals {
    usage_reports_active: usize,
    usage_reports_capacity: usize,
    usage_reports_rejected_total: u64,
    usage_reports_timed_out_total: u64,
    request_history_active: usize,
    request_history_capacity: usize,
    request_history_rejected_total: u64,
    request_history_timed_out_total: u64,
    routing_evidence_active: usize,
    routing_evidence_capacity: usize,
    routing_evidence_rejected_total: u64,
    routing_evidence_timed_out_total: u64,
    input_asset_reads_active: usize,
    input_asset_reads_capacity: usize,
    input_asset_reads_rejected_total: u64,
    input_asset_reads_timed_out_total: u64,
    receipt_reads_active: usize,
    receipt_reads_capacity: usize,
    receipt_reads_rejected_total: u64,
    receipt_reads_timed_out_total: u64,
    status_reads_active: usize,
    status_reads_capacity: usize,
    status_reads_rejected_total: u64,
    status_reads_timed_out_total: u64,
    result_reads_active: usize,
    result_reads_capacity: usize,
    result_reads_rejected_total: u64,
    result_reads_timed_out_total: u64,
    content_reads_active: usize,
    content_reads_capacity: usize,
    content_reads_rejected_total: u64,
    content_reads_timed_out_total: u64,
    export_reads_active: usize,
    export_reads_capacity: usize,
    export_reads_rejected_total: u64,
    export_reads_timed_out_total: u64,
    credential_reads_active: usize,
    credential_reads_capacity: usize,
    credential_reads_rejected_total: u64,
    credential_reads_timed_out_total: u64,
    scope_reads_active: usize,
    scope_reads_capacity: usize,
    scope_reads_rejected_total: u64,
    scope_reads_timed_out_total: u64,
    result_buffers_active: usize,
    result_buffers_capacity: usize,
    result_buffers_rejected_total: u64,
}

#[derive(Clone)]
pub(super) struct ReadCapacity(Arc<Shared>);

impl ReadCapacity {
    pub(super) fn new() -> Self {
        Self(Arc::new(Shared {
            permits: Arc::new(Semaphore::new(MAX_READS)),
            usage: Lane::new(MAX_READS),
            history: Lane::new(MAX_HISTORY_READS),
            history_waiters: Semaphore::new(MAX_HISTORY_WAITERS),
            routing: Lane::new(MAX_ROUTING_READS),
        }))
    }

    pub(super) fn signals(&self) -> ReadSignals {
        let Shared { usage, history, routing, .. } = &*self.0;
        ReadSignals {
            usage_reports_active: usage.active(),
            usage_reports_capacity: usage.limit,
            usage_reports_rejected_total: usage.rejected.load(Ordering::Relaxed),
            usage_reports_timed_out_total: usage.timed_out.load(Ordering::Relaxed),
            request_history_active: history.active(),
            request_history_capacity: history.limit,
            request_history_rejected_total: history.rejected.load(Ordering::Relaxed),
            request_history_timed_out_total: history.timed_out.load(Ordering::Relaxed),
            routing_evidence_active: routing.active(),
            routing_evidence_capacity: routing.limit,
            routing_evidence_rejected_total: routing.rejected.load(Ordering::Relaxed),
            routing_evidence_timed_out_total: routing.timed_out.load(Ordering::Relaxed),
            input_asset_reads_active: INPUT_ASSET_READS.active(),
            input_asset_reads_capacity: INPUT_ASSET_READS.limit,
            input_asset_reads_rejected_total: INPUT_ASSET_READS.rejected.load(Ordering::Relaxed),
            input_asset_reads_timed_out_total: INPUT_ASSET_READS.timed_out.load(Ordering::Relaxed),
            receipt_reads_active: RECEIPT_READS.active(),
            receipt_reads_capacity: RECEIPT_READS.limit,
            receipt_reads_rejected_total: RECEIPT_READS.rejected.load(Ordering::Relaxed),
            receipt_reads_timed_out_total: RECEIPT_READS.timed_out.load(Ordering::Relaxed),
            status_reads_active: STATUS_READS.active(),
            status_reads_capacity: STATUS_READS.limit,
            status_reads_rejected_total: STATUS_READS.rejected.load(Ordering::Relaxed),
            status_reads_timed_out_total: STATUS_READS.timed_out.load(Ordering::Relaxed),
            result_reads_active: RESULT_READS.active(),
            result_reads_capacity: RESULT_READS.limit,
            result_reads_rejected_total: RESULT_READS.rejected.load(Ordering::Relaxed),
            result_reads_timed_out_total: RESULT_READS.timed_out.load(Ordering::Relaxed),
            content_reads_active: CONTENT_READS.active(),
            content_reads_capacity: CONTENT_READS.limit,
            content_reads_rejected_total: CONTENT_READS.rejected.load(Ordering::Relaxed),
            content_reads_timed_out_total: CONTENT_READS.timed_out.load(Ordering::Relaxed),
            export_reads_active: EXPORT_READS.active(),
            export_reads_capacity: EXPORT_READS.limit,
            export_reads_rejected_total: EXPORT_READS.rejected.load(Ordering::Relaxed),
            export_reads_timed_out_total: EXPORT_READS.timed_out.load(Ordering::Relaxed),
            credential_reads_active: CREDENTIAL_READ_LIMIT - CREDENTIAL_SLOTS.available_permits(),
            credential_reads_capacity: CREDENTIAL_READ_LIMIT,
            credential_reads_rejected_total: CREDENTIAL_READS.iter().map(|lane| lane.rejected.load(Ordering::Relaxed)).sum(),
            credential_reads_timed_out_total: CREDENTIAL_READS.iter().map(|lane| lane.timed_out.load(Ordering::Relaxed)).sum(),
            scope_reads_active: SCOPE_READS.active(),
            scope_reads_capacity: SCOPE_READS.limit,
            scope_reads_rejected_total: SCOPE_READS.rejected.load(Ordering::Relaxed),
            scope_reads_timed_out_total: SCOPE_READS.timed_out.load(Ordering::Relaxed),
            result_buffers_active: RESULT_BUFFERS.active(),
            result_buffers_capacity: RESULT_BUFFERS.limit,
            result_buffers_rejected_total: RESULT_BUFFERS.rejected.load(Ordering::Relaxed),
        }
    }

    pub(super) async fn usage<T>(
        &self,
        pool: &db::PgPool,
        query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
    ) -> ApiResult<T> {
        self.read(pool, ReadKind::Usage, query).await
    }

    pub(super) async fn history<T>(
        &self,
        pool: &db::PgPool,
        exact_trace: bool,
        query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
    ) -> ApiResult<T> {
        self.read(pool, ReadKind::History { exact_trace }, query).await
    }

    pub(super) async fn routing<T>(
        &self,
        pool: &db::PgPool,
        query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
    ) -> ApiResult<T> {
        scoped_read(pool, &self.0.routing, || ApiError::RoutingEvidenceBusy, query).await
    }

    async fn history_slot(&self) -> Option<OwnedSemaphorePermit> {
        let slots = &self.0.history.permits;
        if let Ok(permit) = Arc::clone(slots).try_acquire_owned() {
            return Some(permit);
        }
        // A caller waiting for history does not occupy a connection or a report slot.
        let _waiting = self.0.history_waiters.try_acquire().ok()?;
        tokio::time::timeout(HISTORY_QUEUE_WAIT, Arc::clone(slots).acquire_owned())
            .await.ok()?.ok()
    }

    async fn read<T>(
        &self,
        pool: &db::PgPool,
        kind: ReadKind,
        query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
    ) -> ApiResult<T> {
        let (lane, deadline, timed_out) = match kind {
            ReadKind::Usage => (&self.0.usage, REPORT_DEADLINE_MS, ApiError::UsageReportTimeout),
            ReadKind::History { .. } => (&self.0.history, HISTORY_DEADLINE_MS, ApiError::RequestHistoryTimeout),
        };
        let reject = || {
            lane.rejected.fetch_add(1, Ordering::Relaxed);
            match kind {
                ReadKind::Usage => ApiError::UsageCapacity,
                ReadKind::History { .. } => ApiError::RequestHistoryCapacity,
            }
        };
        let lane_permit = match kind {
            ReadKind::Usage => Arc::clone(&lane.permits).try_acquire_owned().map_err(|_| reject())?,
            ReadKind::History { .. } => self.history_slot().await.ok_or_else(reject)?,
        };
        let shared_permit = Arc::clone(&self.0.permits).try_acquire_owned().map_err(|_| reject())?;
        let pool_permit = Arc::clone(&POOL_SLOTS).try_acquire_owned().map_err(|_| reject())?;
        let permits = ReadPermits { _lane: lane_permit, _group: Some(shared_permit), _pool: pool_permit };
        let active = tokio::time::timeout(CONNECTION_WAIT, ActiveRead::begin(pool, "BEGIN READ ONLY", permits))
            .await.map_err(|_| reject())??;
        // Report windows vary, and an exact trace can match one request or a large caller batch.
        let custom_plan = matches!(kind, ReadKind::Usage | ReadKind::History { exact_trace: true });
        active.query(deadline, custom_plan, query).await.map_err(|error| {
            if query_canceled(&error) {
                lane.timed_out.fetch_add(1, Ordering::Relaxed);
                timed_out
            } else {
                error.into()
            }
        })
    }
}

pub(super) async fn input_asset_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    scoped_read(pool, &INPUT_ASSET_READS, || ApiError::InputAssetCapacity, query).await
}

pub(super) async fn status_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    scoped_read(pool, &STATUS_READS, || ApiError::StatusReadBusy, query).await
}

pub(super) async fn result_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    scoped_read(pool, &RESULT_READS, || ApiError::ResultReadBusy, query).await
}

pub(super) async fn content_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    scoped_read(pool, &CONTENT_READS, || ApiError::ContentReadBusy, query).await
}

pub(super) async fn content_delivery<T>(
    pool: &db::PgPool,
    access: &super::access::Access,
    query: impl AsyncFnOnce(&mut PgConnection, bool) -> ApiResult<T>,
) -> ApiResult<T> {
    let capacity = LockingRead::Content;
    capacity.within_deadline(async {
        let mut read = capacity.begin(pool).await?;
        let tx = read.transaction();
        let can_restore = access.lock_content_read_authority(tx).await?;
        let result = query(&mut **tx, can_restore).await?;
        read.finish().await?;
        Ok(result)
    }).await
}

pub(super) async fn export_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    scoped_read(pool, &EXPORT_READS, || ApiError::ExportCapacity, query).await
}

#[derive(Clone, Copy)]
pub(crate) enum CredentialRead {
    Session,
    AccountKey,
    ProjectKey,
    WorkflowKey,
    Mcp,
}

pub(crate) async fn credential_read<T>(
    pool: &db::PgPool,
    kind: CredentialRead,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    // The identity comes from one statement. Read its current snapshot
    // independently of the statement that configures the transaction.
    let lane = &CREDENTIAL_READS[kind as usize];
    let begin = begin_authorization_read(pool, lane, AUTHORITY_READ);
    run_scoped_read(lane, || ApiError::DatabaseBusy, begin, query).await
}

pub(crate) async fn scope_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    // Use the scope query's snapshot so changes that committed during a table
    // wait are visible. The preceding timeout setup does not pin authority.
    let begin = begin_authorization_read(pool, &SCOPE_READS, AUTHORITY_READ);
    run_scoped_read(&SCOPE_READS, || ApiError::DatabaseBusy, begin, query).await
}

async fn begin_authorization_read(
    pool: &db::PgPool,
    lane: &Lane,
    transaction: &'static str,
) -> ApiResult<ActiveRead> {
    let permits = async {
        let lane = Arc::clone(&lane.permits).acquire_owned().await?;
        let group = Arc::clone(&CREDENTIAL_SLOTS).acquire_owned().await?;
        // The tenth slot lets a healthy credential get through even when
        // workload queries have filled their shared budget.
        let pool = tokio::select! {
            biased;
            shared = Arc::clone(&POOL_SLOTS).acquire_owned() => shared?,
            reserve = Arc::clone(&CREDENTIAL_RESERVE).acquire_owned() => reserve?,
        };
        Ok(ReadPermits { _lane: lane, _group: Some(group), _pool: pool })
    };
    begin_read(pool, lane, || ApiError::DatabaseBusy, transaction, permits).await
}

pub(super) fn reserve_result_buffer() -> ApiResult<OwnedSemaphorePermit> {
    Arc::clone(&RESULT_BUFFERS.permits).try_acquire_owned().map_err(|_| {
        RESULT_BUFFERS.rejected.fetch_add(1, Ordering::Relaxed);
        ApiError::ResultReadBusy
    })
}

async fn scoped_read<T>(
    pool: &db::PgPool,
    lane: &Lane,
    busy: impl Fn() -> ApiError,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    let begin = begin_scoped_read(pool, lane, &busy, SNAPSHOT_READ);
    run_scoped_read(lane, &busy, begin, query).await
}

async fn run_scoped_read<T>(
    lane: &Lane,
    busy: impl Fn() -> ApiError,
    begin: impl Future<Output = ApiResult<ActiveRead>>,
    query: impl AsyncFnOnce(&mut PgConnection) -> ApiResult<T>,
) -> ApiResult<T> {
    let read = async {
        let mut active = begin.await?;
        let result = query(active.transaction()).await;
        active.finish().await?;
        result
    };
    within_scoped_deadline(lane, &busy, read).await
}

#[derive(Clone, Copy)]
pub(super) enum LockingRead {
    Receipt,
    Status,
    Result,
    Content,
    Scope,
}

impl LockingRead {
    fn lane(self) -> &'static Lane {
        match self {
            Self::Receipt => &RECEIPT_READS,
            Self::Status => &STATUS_READS,
            Self::Result => &RESULT_READS,
            Self::Content => &CONTENT_READS,
            Self::Scope => &SCOPE_READS,
        }
    }

    fn busy(self) -> ApiError {
        match self {
            Self::Receipt => ApiError::ReceiptRecoveryBusy,
            Self::Status => ApiError::StatusReadBusy,
            Self::Result => ApiError::ResultReadBusy,
            Self::Content => ApiError::ContentReadBusy,
            Self::Scope => ApiError::DatabaseBusy,
        }
    }

    pub(super) async fn begin(self, pool: &db::PgPool) -> ApiResult<ActiveRead> {
        // Read the latest committed data after waiting for another transaction.
        let transaction = "BEGIN ISOLATION LEVEL READ COMMITTED";
        match self {
            Self::Scope => begin_authorization_read(pool, self.lane(), transaction).await,
            _ => begin_scoped_read(pool, self.lane(), || self.busy(), transaction).await,
        }
    }

    pub(super) async fn within_deadline<T>(self, read: impl Future<Output = ApiResult<T>>) -> ApiResult<T> {
        within_scoped_deadline(self.lane(), || self.busy(), read).await
    }
}

async fn within_scoped_deadline<T>(
    lane: &Lane,
    busy: impl Fn() -> ApiError,
    read: impl Future<Output = ApiResult<T>>,
) -> ApiResult<T> {
    match tokio::time::timeout(SCOPED_READ_WAIT, read).await {
        Ok(Err(ApiError::DatabaseWait(_))) | Err(_) => {
            lane.timed_out.fetch_add(1, Ordering::Relaxed);
            Err(busy())
        }
        Ok(result) => result,
    }
}

async fn begin_scoped_read(
    pool: &db::PgPool,
    lane: &Lane,
    busy: impl Fn() -> ApiError,
    begin: &'static str,
) -> ApiResult<ActiveRead> {
    let slots = async {
        let lane = Arc::clone(&lane.permits).acquire_owned().await?;
        let pool = Arc::clone(&POOL_SLOTS).acquire_owned().await?;
        Ok(ReadPermits { _lane: lane, _group: None, _pool: pool })
    };
    begin_read(pool, lane, busy, begin, slots).await
}

async fn begin_read(
    pool: &db::PgPool,
    lane: &Lane,
    busy: impl Fn() -> ApiError,
    begin: &'static str,
    slots: impl Future<Output = Result<ReadPermits, tokio::sync::AcquireError>>,
) -> ApiResult<ActiveRead> {
    let Ok(Ok(permits)) = tokio::time::timeout(SCOPED_QUEUE_WAIT, slots).await else {
        lane.rejected.fetch_add(1, Ordering::Relaxed);
        return Err(busy());
    };
    let mut active = ActiveRead::begin(pool, begin, permits).await?;
    // Keep the slot occupied until PostgreSQL finishes cleanup after client cancellation.
    active.set_policy(SCOPED_STATEMENT_MS, false).await?;
    Ok(active)
}

pub(super) async fn chat_read<T>(
    pool: &db::PgPool,
    slots: &Arc<Semaphore>,
    query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
) -> sqlx::Result<Option<T>> {
    let permits = async {
        let lane = slots.clone().acquire_owned().await?;
        let pool = Arc::clone(&POOL_SLOTS).acquire_owned().await?;
        Ok::<_, tokio::sync::AcquireError>(ReadPermits { _lane: lane, _group: None, _pool: pool })
    };
    let Ok(Ok(permits)) = tokio::time::timeout(CONNECTION_WAIT, permits).await else {
        return Ok(None);
    };
    let Ok(active) = tokio::time::timeout(CONNECTION_WAIT, ActiveRead::begin(pool, "BEGIN READ ONLY", permits)).await else {
        return Ok(None);
    };
    match active?.query(CHAT_READ_DEADLINE_MS, false, query).await {
        Ok(batch) => Ok(Some(batch)),
        Err(error) if query_canceled(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) async fn community_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
) -> sqlx::Result<Option<T>> {
    short_read(pool, &COMMUNITY_READS, query).await
}

pub(super) async fn catalog_rate_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
) -> sqlx::Result<Option<T>> {
    short_read(pool, &CATALOG_RATE_READS, query).await
}

async fn short_read<T>(
    pool: &db::PgPool,
    slots: &Arc<Semaphore>,
    query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
) -> sqlx::Result<Option<T>> {
    let result = tokio::time::timeout(SHORT_READ_WAIT, async {
        let permit = Arc::clone(slots).acquire_owned().await.expect("read semaphore is never closed");
        let pool_permit = Arc::clone(&POOL_SLOTS).acquire_owned().await.expect("read semaphore is never closed");
        let permits = ReadPermits { _lane: permit, _group: None, _pool: pool_permit };
        let active = ActiveRead::begin(pool, SNAPSHOT_READ, permits).await?;
        active.query(SHORT_STATEMENT_MS, false, query).await
    }).await;
    match result {
        Ok(Ok(rows)) => Ok(Some(rows)),
        Err(_) => Ok(None),
        Ok(Err(error)) if query_canceled(&error) => Ok(None),
        Ok(Err(error)) => Err(error),
    }
}

fn query_canceled(error: &sqlx::Error) -> bool {
    error.as_database_error().and_then(|cause| cause.code()).as_deref() == Some("57014")
}

#[derive(Clone, Copy)]
enum ReadKind {
    Usage,
    History { exact_trace: bool },
}

pub(super) struct ActiveRead {
    transaction: Option<Transaction<'static, Postgres>>,
    permits: Option<ReadPermits>,
}

struct ReadPermits {
    _lane: OwnedSemaphorePermit,
    _group: Option<OwnedSemaphorePermit>,
    _pool: OwnedSemaphorePermit,
}

type StartingTransaction = Pin<Box<dyn Future<Output = sqlx::Result<Transaction<'static, Postgres>>> + Send>>;

struct StartingRead {
    transaction: Option<StartingTransaction>,
    permits: Option<ReadPermits>,
}

impl Drop for StartingRead {
    fn drop(&mut self) {
        if let (Some(begin), Some(permits)) = (self.transaction.take(), self.permits.take()) {
            // SQLx records the transaction only after PostgreSQL answers BEGIN.
            // Finish that exchange before returning the connection to the pool.
            tokio::spawn(async move {
                if let Ok(transaction) = begin.await {
                    let _ = transaction.rollback().await;
                }
                drop(permits);
            });
        }
    }
}

impl ActiveRead {
    async fn begin(pool: &db::PgPool, statement: &'static str, permits: ReadPermits) -> sqlx::Result<Self> {
        // Waiting for a connection can still be cancelled. Only BEGIN needs cleanup.
        let connection = pool.acquire().await?;
        let mut starting = StartingRead {
            transaction: Some(Transaction::begin(connection, Some(statement.into()))),
            permits: Some(permits),
        };
        let result = starting.transaction.as_mut().expect("read is starting").await;
        starting.transaction = None;
        Ok(Self { transaction: Some(result?), permits: starting.permits.take() })
    }

    pub(super) fn transaction(&mut self) -> &mut Transaction<'static, Postgres> {
        self.transaction.as_mut().expect("active read transaction")
    }

    async fn query<T>(
        mut self,
        deadline: i32,
        custom_plan: bool,
        query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
    ) -> sqlx::Result<T> {
        self.set_policy(deadline, custom_plan).await?;
        let result = query(self.transaction.as_mut().expect("read transaction")).await;
        self.finish().await?;
        result
    }

    async fn set_policy(&mut self, deadline: i32, custom_plan: bool) -> sqlx::Result<()> {
        let transaction = self.transaction.as_mut().expect("read transaction");
        sqlx::query(
            "SELECT set_config('statement_timeout',
                       LEAST($1, COALESCE(NULLIF(setting::int, 0), $1))::text, true),
                    set_config('plan_cache_mode', CASE WHEN $2 THEN 'force_custom_plan'
                               ELSE current_setting('plan_cache_mode') END, true)
             FROM pg_settings WHERE name = 'statement_timeout'",
        )
        .bind(deadline)
        .bind(custom_plan)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    pub(super) async fn finish(mut self) -> sqlx::Result<()> {
        self.transaction
            .take()
            .expect("read transaction")
            .rollback()
            .await
    }
}

impl Drop for ActiveRead {
    fn drop(&mut self) {
        if let (Some(transaction), Some(permits)) = (self.transaction.take(), self.permits.take()) {
            // PostgreSQL may still be running the statement after the client leaves.
            tokio::spawn(async move {
                let _ = transaction.rollback().await;
                drop(permits);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use tokio::time::{sleep, timeout};

    #[test]
    fn stored_result_slot_stays_reserved_while_transport_owns_the_bytes() {
        let held = reserve_result_buffer().unwrap();
        let bytes = crate::gateway_demo::response_bytes::from_vec(
            b"fixture".to_vec(), reserve_result_buffer().unwrap(),
        );
        let transport = bytes.slice(..);
        drop(bytes);
        assert!(matches!(reserve_result_buffer(), Err(ApiError::ResultReadBusy)));
        drop(transport);
        assert!(reserve_result_buffer().is_ok());
        drop(held);
    }

    #[tokio::test]
    async fn history_queues_two_readers_without_reserving_connections() {
        use std::task::Poll;

        let capacity = ReadCapacity::new();
        let first = capacity.history_slot().await.unwrap();
        let second = capacity.history_slot().await.unwrap();
        let mut waiter = std::pin::pin!(capacity.history_slot());
        let mut next = std::pin::pin!(capacity.history_slot());
        let mut excess = std::pin::pin!(capacity.history_slot());
        std::future::poll_fn(|cx| {
            assert!(waiter.as_mut().poll(cx).is_pending());
            assert!(next.as_mut().poll(cx).is_pending());
            assert!(matches!(excess.as_mut().poll(cx), Poll::Ready(None)));
            Poll::Ready(())
        })
        .await;
        assert_eq!(capacity.0.permits.available_permits(), MAX_READS);

        drop(first);
        let admitted = waiter.await.unwrap();
        assert_eq!(capacity.signals().request_history_active, MAX_HISTORY_READS);
        drop(second);
        let admitted_next = next.await.unwrap();
        assert_eq!(capacity.0.history_waiters.available_permits(), MAX_HISTORY_WAITERS);
        drop((admitted, admitted_next));
        assert_eq!(capacity.signals().request_history_active, 0);
    }

    #[tokio::test]
    #[ignore = "requires the disposable FOUNDATION_TEST_DATABASE_URL fixture"]
    async fn abandoned_begin_returns_a_writable_connection() {
        const KEY: i64 = 814_520_723;
        const BEGIN: &str = "BEGIN READ ONLY; SELECT pg_advisory_xact_lock(814520723)";
        let fixture = db::test_fixtures::create_test_pool().await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(fixture.connect_options().as_ref().clone())
            .await
            .unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&pool).await.unwrap();
        let mut holder = fixture.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(KEY)
            .execute(&mut *holder)
            .await
            .unwrap();

        let lane = Lane::new(1);
        let permits = ReadPermits {
            _lane: lane.permits.clone().try_acquire_owned().unwrap(),
            _group: None,
            _pool: POOL_SLOTS.clone().try_acquire_owned().unwrap(),
        };
        let read = tokio::spawn({
            let pool = pool.clone();
            async move { ActiveRead::begin(&pool, BEGIN, permits).await }
        });
        timeout(Duration::from_secs(3), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE pid = $1 AND wait_event = 'advisory')",
                )
                .bind(pid)
                .fetch_one(&fixture)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("BEGIN reached PostgreSQL");

        read.abort();
        assert!(matches!(read.await, Err(error) if error.is_cancelled()));
        assert_eq!(lane.active(), 1);
        holder.rollback().await.unwrap();
        timeout(Duration::from_secs(3), async {
            while lane.active() != 0 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("abandoned BEGIN released its slot after rollback");

        let (reused_pid, read_only): (i32, String) = sqlx::query_as(
            "SELECT pg_backend_pid(), current_setting('transaction_read_only')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(reused_pid, pid);
        assert_eq!(read_only, "off");
    }

    #[tokio::test]
    #[ignore = "requires the disposable FOUNDATION_TEST_DATABASE_URL fixture"]
    async fn abandoned_report_keeps_its_slot_until_the_database_finishes() {
        let pool = db::test_fixtures::create_test_pool().await;
        let mut holder = pool.begin().await.unwrap();
        let key = rand::random::<i64>();
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(key)
            .execute(&mut *holder)
            .await
            .unwrap();
        let capacity = ReadCapacity::new();
        let report = tokio::spawn({
            let pool = pool.clone();
            let capacity = capacity.clone();
            async move {
                capacity
                    .usage(&pool, async |connection| {
                        let plan: String = sqlx::query_scalar("SHOW plan_cache_mode")
                            .fetch_one(&mut *connection)
                            .await?;
                        assert_eq!(plan, "force_custom_plan");
                        sqlx::query(
                            "SELECT pg_advisory_xact_lock($1) /* report cancellation fixture */",
                        )
                        .bind(key)
                        .execute(connection)
                        .await
                    })
                    .await
            }
        });
        timeout(Duration::from_secs(4), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND wait_event = 'advisory'
                       AND query LIKE 'SELECT pg_advisory_xact_lock%report cancellation fixture%')",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("report reached PostgreSQL");

        report.abort();
        assert!(report.await.unwrap_err().is_cancelled());
        assert_eq!(capacity.signals().usage_reports_active, 1);

        holder.rollback().await.unwrap();
        timeout(Duration::from_secs(3), async {
            while capacity.signals().usage_reports_active != 0 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("abandoned report released its slot after rollback");

        let default_plan: String = sqlx::query_scalar("SHOW plan_cache_mode").fetch_one(&pool).await.unwrap();
        for (exact_trace, expected) in [(true, "force_custom_plan"), (false, default_plan.as_str())] {
            let plan: String = capacity.history(&pool, exact_trace, async |connection| {
                sqlx::query_scalar("SHOW plan_cache_mode").fetch_one(connection).await
            }).await.unwrap();
            assert_eq!(plan, expected);
        }
    }
}
