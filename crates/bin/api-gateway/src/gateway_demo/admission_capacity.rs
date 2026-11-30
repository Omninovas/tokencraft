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
use crate::error::{ApiError, ApiResult};

const PROCESS_LIMIT: usize = 6;
const ACCOUNT_LIMIT: usize = 3;
const QUEUE_WAIT: Duration = Duration::from_millis(250);
const CONNECTION_WAIT: Duration = Duration::from_secs(1);
static PROCESS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(PROCESS_LIMIT)));
static ACCOUNTS: LazyLock<Mutex<HashMap<AccountId, Arc<Semaphore>>>> =
    LazyLock::new(Mutex::default);
static REJECTED: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize)]
pub(super) struct Signals {
    admission_active: usize,
    admission_capacity: usize,
    admission_account_capacity: usize,
    admission_rejected_total: u64,
}

pub(super) fn signals() -> Signals {
    Signals {
        admission_active: PROCESS_LIMIT - PROCESS.available_permits(),
        admission_capacity: PROCESS_LIMIT,
        admission_account_capacity: ACCOUNT_LIMIT,
        admission_rejected_total: REJECTED.load(Ordering::Relaxed),
    }
}

struct AccountSlots {
    id: AccountId,
    slots: Arc<Semaphore>,
}

impl AccountSlots {
    fn for_account(id: &AccountId) -> Self {
        let mut accounts = ACCOUNTS.lock().expect("admission accounts");
        let slots = accounts
            .entry(id.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(ACCOUNT_LIMIT)));
        Self {
            id: id.clone(),
            slots: Arc::clone(slots),
        }
    }
}

impl Drop for AccountSlots {
    fn drop(&mut self) {
        let mut accounts = ACCOUNTS.lock().expect("admission accounts");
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
    async fn acquire(account: &AccountId) -> ApiResult<Self> {
        let account = AccountSlots::for_account(account);
        let acquire = async {
            let slot = Arc::clone(&account.slots).acquire_owned().await?;
            let process = Arc::clone(&PROCESS).acquire_owned().await?;
            let pool = Arc::clone(&POOL_SLOTS).acquire_owned().await?;
            Ok::<_, tokio::sync::AcquireError>((slot, process, pool))
        };
        let Ok(Ok((slot, process, pool))) = tokio::time::timeout(QUEUE_WAIT, acquire).await else {
            return Err(busy());
        };
        Ok(Self {
            _pool: pool,
            _process: process,
            _slot: slot,
            _account: account,
        })
    }
}

fn busy() -> ApiError {
    REJECTED.fetch_add(1, Ordering::Relaxed);
    ApiError::DatabaseBusy
}

pub(super) fn backpressure(error: ApiError) -> ApiError {
    match error {
        ApiError::DatabaseWait(_) => busy(),
        other => other,
    }
}

pub(super) struct Admission {
    tx: Option<Transaction<'static, Postgres>>,
    permits: Option<Permits>,
}

impl Admission {
    pub(super) async fn begin(pool: &db::PgPool, account: &AccountId) -> ApiResult<Self> {
        let permits = Permits::acquire(account).await?;
        let begin = async {
            let tx = pool
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await?;
            let mut admission = Self {
                tx: Some(tx),
                permits: Some(permits),
            };
            // Preserve tighter timeouts supplied by the database operator.
            sqlx::query(
                "SELECT set_config(name, least(limit_ms, coalesce(nullif(setting::int, 0), limit_ms))::text, true)
                 FROM pg_settings
                 JOIN (VALUES ('lock_timeout', 20000), ('statement_timeout', 24000)) AS limits(name, limit_ms) USING (name)",
            )
            .execute(&mut **admission.transaction())
            .await?;
            Ok(admission)
        };
        tokio::time::timeout(CONNECTION_WAIT, begin)
            .await
            .map_err(|_| busy())?
    }

    pub(super) fn transaction(&mut self) -> &mut Transaction<'static, Postgres> {
        self.tx.as_mut().expect("active admission transaction")
    }

    pub(super) async fn commit(mut self) -> ApiResult<()> {
        // Once commit starts, keep the connection's permits until PostgreSQL responds.
        tokio::spawn(async move {
            self.tx
                .take()
                .expect("active admission transaction")
                .commit()
                .await
        })
        .await
        .map_err(|error| ApiError::Internal(format!("admission commit task failed: {error}")))??;
        Ok(())
    }
}

impl Drop for Admission {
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
