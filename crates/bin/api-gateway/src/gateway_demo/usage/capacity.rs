use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use serde::Serialize;
use sqlx::{PgConnection, Postgres, Transaction};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{ApiError, ApiResult};

// The API pool holds ten connections. Reserve the other slots for short reads,
// admissions and worker activity when report queries are running.
const MAX_REPORTS: usize = 4;
const REPORT_DEADLINE_MS: i32 = 8_000;

struct Shared {
    permits: Arc<Semaphore>,
    rejected: AtomicU64,
    timed_out: AtomicU64,
}

#[derive(Serialize)]
pub(in crate::gateway_demo) struct ReportSignals {
    usage_reports_active: usize,
    usage_reports_capacity: usize,
    usage_reports_rejected_total: u64,
    usage_reports_timed_out_total: u64,
}

#[derive(Clone)]
pub(in crate::gateway_demo) struct ReportCapacity(Arc<Shared>);

impl ReportCapacity {
    pub(in crate::gateway_demo) fn new() -> Self {
        Self(Arc::new(Shared {
            permits: Arc::new(Semaphore::new(MAX_REPORTS)),
            rejected: AtomicU64::new(0),
            timed_out: AtomicU64::new(0),
        }))
    }

    pub(in crate::gateway_demo) fn signals(&self) -> ReportSignals {
        ReportSignals {
            usage_reports_active: MAX_REPORTS - self.0.permits.available_permits(),
            usage_reports_capacity: MAX_REPORTS,
            usage_reports_rejected_total: self.0.rejected.load(Ordering::Relaxed),
            usage_reports_timed_out_total: self.0.timed_out.load(Ordering::Relaxed),
        }
    }

    pub(in crate::gateway_demo) async fn read<T>(
        &self,
        pool: &db::PgPool,
        query: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
    ) -> ApiResult<T> {
        let permit = Arc::clone(&self.0.permits).try_acquire_owned().map_err(|_| {
            self.0.rejected.fetch_add(1, Ordering::Relaxed);
            ApiError::UsageCapacity
        })?;
        let transaction = pool.begin_with("BEGIN READ ONLY").await?;
        let mut report = ActiveReport {
            transaction: Some(transaction),
            permit: Some(permit),
        };
        let transaction = report.transaction.as_mut().expect("report transaction");
        // Report windows and filter selectivity vary across calls using the same prepared query.
        sqlx::query(
            "SELECT set_config('statement_timeout',
                       LEAST($1, COALESCE(NULLIF(setting::int, 0), $1))::text, true),
                    set_config('plan_cache_mode', 'force_custom_plan', true)
             FROM pg_settings WHERE name = 'statement_timeout'",
        )
        .bind(REPORT_DEADLINE_MS)
        .execute(&mut **transaction)
        .await?;
        let result = query(transaction).await;
        report.finish().await?;
        result.map_err(|error| {
            if error
                .as_database_error()
                .and_then(|cause| cause.code())
                .as_deref()
                == Some("57014")
            {
                self.0.timed_out.fetch_add(1, Ordering::Relaxed);
                ApiError::UsageReportTimeout
            } else {
                error.into()
            }
        })
    }
}

struct ActiveReport {
    transaction: Option<Transaction<'static, Postgres>>,
    permit: Option<OwnedSemaphorePermit>,
}

impl ActiveReport {
    async fn finish(mut self) -> sqlx::Result<()> {
        self.transaction
            .take()
            .expect("report transaction")
            .rollback()
            .await
    }
}

impl Drop for ActiveReport {
    fn drop(&mut self) {
        if let (Some(transaction), Some(permit)) = (self.transaction.take(), self.permit.take()) {
            // PostgreSQL may still be running the statement after the client leaves.
            tokio::spawn(async move {
                let _ = transaction.rollback().await;
                drop(permit);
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
        let capacity = ReportCapacity::new();
        let report = tokio::spawn({
            let pool = pool.clone();
            let capacity = capacity.clone();
            async move {
                capacity
                    .read(&pool, async |connection| {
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
    }
}
