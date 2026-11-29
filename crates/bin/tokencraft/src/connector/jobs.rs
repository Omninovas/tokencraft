use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use sqlx::{postgres::PgPoolOptions, types::Json, PgPool};
use tokio::sync::Mutex;

use crate::state::{private_dir, write_private};

use super::Job;

pub(super) enum JobStore {
    Files {
        directory: PathBuf,
        submissions: Mutex<()>,
    },
    Postgres(PgPool),
}

impl JobStore {
    pub(super) fn files(directory: PathBuf) -> Result<Self> {
        private_dir(&directory)?;
        Ok(Self::Files {
            directory,
            submissions: Mutex::new(()),
        })
    }

    pub(super) async fn postgres(url: &str) -> Result<Self> {
        db::verify_hosted_url(url)
            .context("verify the example connector database connection settings")?;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect(url)
            .await
            .context("connect the example connector job store")?;
        let mut connection = pool.acquire().await?;
        ensure!(
            db::is_writable_primary(&mut connection).await?,
            "the example connector requires a writable database"
        );
        let allowed = sqlx::query_scalar::<_, bool>(
            "SELECT has_schema_privilege('tokencraft_example', 'USAGE')
                AND NOT has_schema_privilege('tokencraft_example', 'CREATE')
                AND has_table_privilege('tokencraft_example.jobs', 'SELECT')
                AND has_table_privilege('tokencraft_example.jobs', 'INSERT')
                AND NOT has_table_privilege('tokencraft_example.jobs', 'UPDATE, DELETE, TRUNCATE')",
        )
        .fetch_one(&mut *connection)
        .await
        .context("check the provisioned example connector job store")?;
        ensure!(
            allowed,
            "use the dedicated example connector job store grants"
        );
        Ok(Self::Postgres(pool))
    }

    pub(super) async fn accept(&self, handle: &str, job: &Job) -> Result<bool> {
        match self {
            Self::Files {
                directory,
                submissions,
            } => {
                let _lock = submissions.lock().await;
                let path = directory.join(handle);
                if let Some(existing) = read_job(&path)? {
                    return Ok(existing.digest == job.digest);
                }
                write_private(&path, &serde_json::to_vec(job)?)?;
                Ok(true)
            }
            Self::Postgres(pool) => {
                let insert = sqlx::query(
                    "INSERT INTO tokencraft_example.jobs (handle, job) VALUES ($1, $2)
                       ON CONFLICT (handle) DO NOTHING",
                )
                .bind(handle)
                .bind(Json(job))
                .execute(pool)
                .await?;
                if insert.rows_affected() == 1 {
                    return Ok(true);
                }
                // The insert waits for a competing insert to settle. Read the
                // committed receipt after the conflict, using a new statement.
                let Some(existing) = self.find(handle).await? else {
                    anyhow::bail!("example connector job disappeared after insert conflict");
                };
                Ok(existing.digest == job.digest)
            }
        }
    }

    pub(super) async fn find(&self, handle: &str) -> Result<Option<Job>> {
        match self {
            Self::Files { directory, .. } => read_job(&directory.join(handle)),
            Self::Postgres(pool) => sqlx::query_scalar::<_, Json<Job>>(
                "SELECT job FROM tokencraft_example.jobs WHERE handle = $1",
            )
            .bind(handle)
            .fetch_optional(pool)
            .await
            .map(|job| job.map(|Json(job)| job))
            .context("read example connector job"),
        }
    }
}

fn read_job(path: &Path) -> Result<Option<Job>> {
    match fs::read(path) {
        Ok(contents) => Ok(Some(
            serde_json::from_slice(&contents).context("invalid fixture job")?,
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read fixture job"),
    }
}
