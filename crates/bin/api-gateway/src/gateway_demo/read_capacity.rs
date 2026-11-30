use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, LazyLock,
};
use std::time::Duration;

use serde::Serialize;
use sqlx::{PgConnection, Postgres, Transaction};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{ApiError, ApiResult};

// The API pool holds ten connections. Slow reads share four slots, and history
// can use at most two of them.
const MAX_READS: usize = 4;
const MAX_HISTORY_READS: usize = 2;
pub(super) const MAX_CHAT_READS_PER_STYLE: usize = 2;
const CONNECTION_WAIT: Duration = Duration::from_secs(1);
const REPORT_DEADLINE_MS: i32 = 8_000;
const HISTORY_DEADLINE_MS: i32 = 4_000;
const CHAT_READ_DEADLINE_MS: i32 = 1_000;
const COMMUNITY_READ_WAIT: Duration = Duration::from_millis(500);
const COMMUNITY_STATEMENT_MS: i32 = 350;
// Community display data may occupy one of the connections left by history and chat.
static COMMUNITY_READS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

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
}

#[derive(Clone)]
pub(super) struct ReadCapacity(Arc<Shared>);

impl ReadCapacity {
    pub(super) fn new() -> Self {
        Self(Arc::new(Shared {
            permits: Arc::new(Semaphore::new(MAX_READS)),
            usage: Lane::new(MAX_READS),
            history: Lane::new(MAX_HISTORY_READS),
        }))
    }

    pub(super) fn signals(&self) -> ReadSignals {
        let Shared { usage, history, .. } = &*self.0;
        ReadSignals {
            usage_reports_active: usage.active(),
            usage_reports_capacity: usage.limit,
            usage_reports_rejected_total: usage.rejected.load(Ordering::Relaxed),
            usage_reports_timed_out_total: usage.timed_out.load(Ordering::Relaxed),
            request_history_active: history.active(),
            request_history_capacity: history.limit,
            request_history_rejected_total: history.rejected.load(Ordering::Relaxed),
            request_history_timed_out_total: history.timed_out.load(Ordering::Relaxed),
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
        let lane_permit = Arc::clone(&lane.permits).try_acquire_owned().map_err(|_| reject())?;
        let shared_permit = Arc::clone(&self.0.permits).try_acquire_owned().map_err(|_| reject())?;
        let transaction = tokio::time::timeout(CONNECTION_WAIT, pool.begin_with("BEGIN READ ONLY"))
            .await.map_err(|_| reject())??;
        let active = ActiveRead {
            transaction: Some(transaction),
            permits: Some((lane_permit, Some(shared_permit))),
        };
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

pub(super) async fn chat_read<T>(
    pool: &db::PgPool,
    slots: &Arc<Semaphore>,
    query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
) -> sqlx::Result<Option<T>> {
    let Ok(Ok(permit)) = tokio::time::timeout(CONNECTION_WAIT, slots.clone().acquire_owned()).await else {
        return Ok(None);
    };
    let Ok(transaction) = tokio::time::timeout(CONNECTION_WAIT, pool.begin_with("BEGIN READ ONLY")).await else {
        return Ok(None);
    };
    let active = ActiveRead {
        transaction: Some(transaction?),
        permits: Some((permit, None)),
    };
    match active.query(CHAT_READ_DEADLINE_MS, false, query).await {
        Ok(batch) => Ok(Some(batch)),
        Err(error) if query_canceled(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) async fn community_read<T>(
    pool: &db::PgPool,
    query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
) -> sqlx::Result<Option<T>> {
    let result = tokio::time::timeout(COMMUNITY_READ_WAIT, async {
        let permit = Arc::clone(&COMMUNITY_READS).acquire_owned().await.expect("community semaphore is never closed");
        let transaction = pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
        let active = ActiveRead {
            transaction: Some(transaction),
            permits: Some((permit, None)),
        };
        active.query(COMMUNITY_STATEMENT_MS, false, query).await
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

struct ActiveRead {
    transaction: Option<Transaction<'static, Postgres>>,
    permits: Option<(OwnedSemaphorePermit, Option<OwnedSemaphorePermit>)>,
}

impl ActiveRead {
    async fn query<T>(
        mut self,
        deadline: i32,
        custom_plan: bool,
        query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
    ) -> sqlx::Result<T> {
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
        let result = query(transaction).await;
        self.finish().await?;
        result
    }

    async fn finish(mut self) -> sqlx::Result<()> {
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
