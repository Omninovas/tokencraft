use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Duration,
};

use ids::AccountId;
use serde::Serialize;
use sqlx::{Postgres, Transaction};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::capacity::POOL_SLOTS;
use super::transaction_start;
use crate::error::{ApiError, ApiResult};

const QUEUE_WAIT: Duration = Duration::from_millis(250);
const CONNECTION_WAIT: Duration = Duration::from_secs(1);
static ADMISSIONS: LazyLock<Lane> = LazyLock::new(|| Lane::new(6, 3));
static CANCELLATIONS: LazyLock<Lane> = LazyLock::new(|| Lane::new(3, 2));
static CONTENT_MUTATIONS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2, 1));
static DEFAULT_PROJECTS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2, 1));
static CANCELLATION_RESERVE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));

struct Lane {
    process: Arc<Semaphore>,
    process_limit: usize,
    accounts: Mutex<HashMap<AccountId, Arc<Semaphore>>>,
    account_limit: usize,
    rejected: AtomicU64,
}

impl Lane {
    fn new(process_limit: usize, account_limit: usize) -> Self {
        Self {
            process: Arc::new(Semaphore::new(process_limit)),
            process_limit,
            accounts: Mutex::default(),
            account_limit,
            rejected: AtomicU64::new(0),
        }
    }

    fn active(&self) -> usize {
        self.process_limit - self.process.available_permits()
    }
}

#[derive(Serialize)]
pub(super) struct Signals {
    admission_active: usize,
    admission_capacity: usize,
    admission_account_capacity: usize,
    admission_rejected_total: u64,
    cancellation_active: usize,
    cancellation_capacity: usize,
    cancellation_account_capacity: usize,
    cancellation_rejected_total: u64,
    content_mutation_active: usize,
    content_mutation_capacity: usize,
    content_mutation_account_capacity: usize,
    content_mutation_rejected_total: u64,
    default_project_active: usize,
    default_project_capacity: usize,
    default_project_rejected_total: u64,
}

pub(super) fn signals() -> Signals {
    Signals {
        admission_active: ADMISSIONS.active(),
        admission_capacity: ADMISSIONS.process_limit,
        admission_account_capacity: ADMISSIONS.account_limit,
        admission_rejected_total: ADMISSIONS.rejected.load(Ordering::Relaxed),
        cancellation_active: CANCELLATIONS.active(),
        cancellation_capacity: CANCELLATIONS.process_limit,
        cancellation_account_capacity: CANCELLATIONS.account_limit,
        cancellation_rejected_total: CANCELLATIONS.rejected.load(Ordering::Relaxed),
        content_mutation_active: CONTENT_MUTATIONS.active(),
        content_mutation_capacity: CONTENT_MUTATIONS.process_limit,
        content_mutation_account_capacity: CONTENT_MUTATIONS.account_limit,
        content_mutation_rejected_total: CONTENT_MUTATIONS.rejected.load(Ordering::Relaxed),
        default_project_active: DEFAULT_PROJECTS.active(),
        default_project_capacity: DEFAULT_PROJECTS.process_limit,
        default_project_rejected_total: DEFAULT_PROJECTS.rejected.load(Ordering::Relaxed),
    }
}

struct AccountSlots {
    lane: &'static Lane,
    id: AccountId,
    slots: Arc<Semaphore>,
}

impl AccountSlots {
    fn for_account(lane: &'static Lane, id: &AccountId) -> Self {
        let mut accounts = lane.accounts.lock().expect("database write accounts");
        let slots = accounts
            .entry(id.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(lane.account_limit)));
        Self {
            lane,
            id: id.clone(),
            slots: Arc::clone(slots),
        }
    }
}

impl Drop for AccountSlots {
    fn drop(&mut self) {
        let mut accounts = self.lane.accounts.lock().expect("database write accounts");
        if Arc::strong_count(&self.slots) == 2 {
            accounts.remove(&self.id);
        }
    }
}

struct Permits {
    _pool: OwnedSemaphorePermit,
    _process: OwnedSemaphorePermit,
    _slot: OwnedSemaphorePermit,
    // Drop the owned permit before checking whether the account has any users left.
    _account: AccountSlots,
}

impl Permits {
    async fn acquire(kind: WriteKind, account: &AccountId) -> ApiResult<Self> {
        let lane = kind.lane();
        let account = AccountSlots::for_account(lane, account);
        let acquire = async {
            let slot = Arc::clone(&account.slots).acquire_owned().await?;
            let process = Arc::clone(&lane.process).acquire_owned().await?;
            let pool = kind.pool_slot().await?;
            Ok::<_, tokio::sync::AcquireError>((slot, process, pool))
        };
        let Ok(Ok((slot, process, pool))) = tokio::time::timeout(QUEUE_WAIT, acquire).await else {
            return Err(kind.busy());
        };
        Ok(Self {
            _pool: pool,
            _process: process,
            _slot: slot,
            _account: account,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum WriteKind {
    Admission,
    Cancellation,
    ContentMutation,
    DefaultProject,
}

impl WriteKind {
    fn lane(self) -> &'static Lane {
        match self {
            Self::Admission => &ADMISSIONS,
            Self::Cancellation => &CANCELLATIONS,
            Self::ContentMutation => &CONTENT_MUTATIONS,
            Self::DefaultProject => &DEFAULT_PROJECTS,
        }
    }

    async fn pool_slot(self) -> Result<OwnedSemaphorePermit, tokio::sync::AcquireError> {
        if matches!(self, Self::Cancellation) {
            return tokio::select! {
                biased;
                reserved = Arc::clone(&CANCELLATION_RESERVE).acquire_owned() => reserved,
                shared = Arc::clone(&POOL_SLOTS).acquire_owned() => shared,
            };
        }
        Arc::clone(&POOL_SLOTS).acquire_owned().await
    }

    fn busy(self) -> ApiError {
        self.lane().rejected.fetch_add(1, Ordering::Relaxed);
        match self {
            Self::Admission | Self::DefaultProject => ApiError::DatabaseBusy,
            Self::Cancellation => ApiError::CancellationBusy,
            Self::ContentMutation => ApiError::ContentMutationBusy,
        }
    }

    pub(super) fn backpressure(self, error: ApiError) -> ApiError {
        match error {
            ApiError::DatabaseWait(_) => self.busy(),
            other => other,
        }
    }

    pub(super) async fn begin(
        self,
        pool: &db::PgPool,
        account: &AccountId,
    ) -> ApiResult<WriteTransaction> {
        let permits = Permits::acquire(self, account).await?;
        let (lock_timeout, statement_timeout) = match self {
            Self::Admission => (20_000, 24_000),
            Self::Cancellation | Self::ContentMutation => (3_500, 5_000),
            Self::DefaultProject => (1_500, 2_000),
        };
        let begin = async {
            let (tx, permits) = transaction_start::begin(pool, "BEGIN ISOLATION LEVEL READ COMMITTED", permits).await?;
            let mut write = WriteTransaction {
                tx: Some(tx),
                permits: Some(permits),
            };
            // Preserve tighter timeouts supplied by the database operator.
            sqlx::query(
                "SELECT set_config(name, least(limit_ms, coalesce(nullif(setting::int, 0), limit_ms))::text, true)
                 FROM pg_settings
                 JOIN (VALUES ('lock_timeout', $1::int), ('statement_timeout', $2::int)) AS limits(name, limit_ms) USING (name)",
            )
            .bind(lock_timeout)
            .bind(statement_timeout)
            .execute(&mut **write.transaction())
            .await?;
            Ok(write)
        };
        tokio::time::timeout(CONNECTION_WAIT, begin)
            .await
            .map_err(|_| self.busy())?
    }
}

pub(super) struct WriteTransaction {
    tx: Option<Transaction<'static, Postgres>>,
    permits: Option<Permits>,
}

impl WriteTransaction {
    pub(super) fn transaction(&mut self) -> &mut Transaction<'static, Postgres> {
        self.tx.as_mut().expect("active write transaction")
    }

    pub(super) async fn commit(mut self) -> ApiResult<()> {
        // Once commit starts, keep the connection's permits until PostgreSQL responds.
        tokio::spawn(async move {
            self.tx
                .take()
                .expect("active write transaction")
                .commit()
                .await
        })
        .await
        .map_err(|error| ApiError::Internal(format!("database commit task failed: {error}")))??;
        Ok(())
    }
}

impl Drop for WriteTransaction {
    fn drop(&mut self) {
        if let (Some(tx), Some(permits)) = (self.tx.take(), self.permits.take()) {
            // A cancelled request can leave an in-flight statement on the connection.
            tokio::spawn(async move {
                let _ = tx.rollback().await;
                drop(permits);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_demo::capacity::SHARED_POOL_LIMIT;

    #[tokio::test]
    async fn cancellation_can_use_its_reserve_while_shared_slots_are_full() {
        let shared = Arc::clone(&POOL_SLOTS)
            .acquire_many_owned(SHARED_POOL_LIMIT as u32)
            .await
            .unwrap();
        let account = AccountId::generate();
        let cancellation = Permits::acquire(WriteKind::Cancellation, &account)
            .await
            .expect("one reserved slot must remain available");
        assert_eq!(CANCELLATION_RESERVE.available_permits(), 0);
        assert!(matches!(
            Permits::acquire(WriteKind::Admission, &account).await,
            Err(ApiError::DatabaseBusy)
        ));
        drop(cancellation);
        assert_eq!(CANCELLATION_RESERVE.available_permits(), 1);
        drop(shared);
    }
}
