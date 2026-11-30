use std::{future::Future, pin::Pin};

use sqlx::{Postgres, SqlSafeStr, Transaction};

type Started = Transaction<'static, Postgres>;
type Starting = Pin<Box<dyn Future<Output = sqlx::Result<Started>> + Send>>;

struct PendingBegin<G: Send + 'static> {
    transaction: Option<Starting>,
    guard: Option<G>,
}

impl<G: Send + 'static> Drop for PendingBegin<G> {
    fn drop(&mut self) {
        if let (Some(begin), Some(guard)) = (self.transaction.take(), self.guard.take()) {
            // SQLx records the transaction after PostgreSQL answers BEGIN.
            // Finish the exchange and roll back before releasing the connection or permits.
            tokio::spawn(async move {
                if let Ok(transaction) = begin.await {
                    let _ = transaction.rollback().await;
                }
                drop(guard);
            });
        }
    }
}

pub(super) async fn begin<G: Send + 'static>(
    pool: &db::PgPool,
    statement: &'static str,
    guard: G,
) -> sqlx::Result<(Started, G)> {
    let connection = pool.acquire().await?;
    let mut pending = PendingBegin {
        transaction: Some(Transaction::begin(
            connection,
            Some(statement.into_sql_str()),
        )),
        guard: Some(guard),
    };
    let result = pending.transaction.as_mut().expect("pending BEGIN").await;
    pending.transaction = None;
    Ok((result?, pending.guard.take().expect("pending BEGIN guard")))
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
    use tokio::{
        sync::Semaphore,
        time::{sleep, timeout},
    };

    use super::*;

    #[tokio::test]
    #[ignore = "requires the disposable FOUNDATION_TEST_DATABASE_URL fixture"]
    async fn abandoned_begin_preserves_autocommit_on_reused_connection() {
        const KEY: i64 = 814_520_723;
        let statements = [
            "BEGIN READ ONLY; SELECT pg_advisory_xact_lock(814520723)",
            "BEGIN ISOLATION LEVEL READ COMMITTED; SELECT pg_advisory_xact_lock(814520723)",
        ];
        let fixture = db::test_fixtures::create_test_pool().await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(fixture.connect_options().as_ref().clone())
            .await
            .unwrap();
        let table = format!("begin_fixture_{:016x}", rand::random::<u64>());
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TABLE {table} (id bigint PRIMARY KEY)"
        )))
        .execute(&fixture)
        .await
        .unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&pool)
            .await
            .unwrap();

        let cases = statements
            .into_iter()
            .flat_map(|statement| [(statement, false), (statement, true)]);
        for (index, (statement, guarded)) in cases.enumerate() {
            let mut holder = fixture.begin().await.unwrap();
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(KEY)
                .execute(&mut *holder)
                .await
                .unwrap();
            let slots = Arc::new(Semaphore::new(1));
            let permit = slots.clone().try_acquire_owned().unwrap();
            let starting = tokio::spawn({
                let pool = pool.clone();
                async move {
                    if guarded {
                        begin(&pool, statement, permit).await.map(|_| ())
                    } else {
                        pool.begin_with(statement).await.map(|_| ())
                    }
                }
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

            starting.abort();
            assert!(matches!(starting.await, Err(error) if error.is_cancelled()));
            if guarded {
                assert_eq!(slots.available_permits(), 0);
            }
            holder.rollback().await.unwrap();
            let _returned = timeout(Duration::from_secs(3), slots.acquire())
                .await
                .expect("rollback released the permit")
                .unwrap();

            let mut reused = pool.acquire().await.unwrap();
            let reused_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *reused)
                .await
                .unwrap();
            assert_eq!(reused_pid, pid);
            let row = (index + 1) as i64;
            sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO {table} (id) VALUES ($1)"
            )))
            .bind(row)
            .execute(&mut *reused)
            .await
            .unwrap();
            let visible: bool = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT EXISTS (SELECT 1 FROM {table} WHERE id = $1)"
            )))
            .bind(row)
            .fetch_one(&fixture)
            .await
            .unwrap();
            assert!(visible, "the reused connection must commit the write");
        }

        sqlx::query(AssertSqlSafe(format!("DROP TABLE {table}")))
            .execute(&fixture)
            .await
            .unwrap();
    }
}
