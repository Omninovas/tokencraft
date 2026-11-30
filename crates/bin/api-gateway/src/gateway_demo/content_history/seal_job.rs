use db_queries::gateway_requests::{artifacts as artifact_rows, content_history as records};
use sqlx::{Postgres, Transaction};

use super::{
    artifact_name, artifact_upload, pack, request_id, Target, MANIFEST_UPLOAD, MAX_BUNDLE,
};
use crate::gateway_demo::{artifacts, catalog::digest, providers::ProviderRuntime};

const SEAL_LOCK_TIMEOUT_MS: i32 = 1_000;

pub(super) async fn work(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    target: &Target,
) -> sqlx::Result<()> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let job = records::claim_archive(&mut tx, target.id()).await?;
    tx.commit().await?;
    let Some(job) = job else { return Ok(()) };
    let Some((manifest, checksums)) = seal(pool, runtime, target, &job).await? else {
        if records::defer_archive(pool, target.id(), &job).await? {
            tracing::warn!("content archive seal deferred");
        }
        return Ok(());
    };

    // A completed read is insufficient to publish an archive after removal or expiry.
    let mut tx = begin_seal_write(pool).await?;
    if !lock_claim(&mut tx, target, &job).await? {
        tx.rollback().await?;
        records::defer_archive(pool, target.id(), &job).await?;
        return Ok(());
    }
    for (slot, checksum) in checksums {
        artifact_rows::mark_archived(&mut tx, &job.request_id, slot, &checksum).await?;
    }
    records::archived(&mut tx, &job.request_id, &manifest).await?;
    tx.commit().await
}

async fn seal(
    pool: &db::PgPool,
    runtime: &ProviderRuntime,
    target: &Target,
    job: &records::DueArchive,
) -> sqlx::Result<Option<(String, Vec<(i16, String)>)>> {
    let Ok(id) = request_id(&job.request_id) else {
        return Ok(None);
    };
    let mut checksums = Vec::new();
    if job.media {
        for slot in artifact_rows::archive_slots(pool, id.as_str()).await? {
            let Some(mut row) = artifact_rows::archive_source(pool, id.as_str(), slot).await?
            else {
                return Ok(None);
            };
            let Ok(payload) =
                artifacts::warm_payload(pool, &id, runtime.artifact_storage.as_deref(), &mut row)
                    .await
            else {
                return Ok(None);
            };
            if artifacts::verify_payload(
                runtime,
                &id,
                slot,
                &row.content_type,
                row.byte_length,
                &row.sha256,
                &payload,
            )
            .is_none()
            {
                return Ok(None);
            }
            let limit = row.byte_length as usize + 28;
            let Some(checksum) =
                publish(pool, target, job, artifact_upload(slot), artifact_name(&id, slot), payload, limit).await?
            else {
                return Ok(None);
            };
            checksums.push((slot, checksum));
        }
    }
    let Ok(data) = pack(&job.input, job.output.as_deref()) else {
        return Ok(None);
    };
    Ok(
        publish(pool, target, job, MANIFEST_UPLOAD, format!("{id}.tch"), data, MAX_BUNDLE)
            .await?
            .map(|manifest| (manifest, checksums)),
    )
}

async fn publish(
    pool: &db::PgPool,
    target: &Target,
    job: &records::DueArchive,
    object: i16,
    name: String,
    payload: Vec<u8>,
    limit: usize,
) -> sqlx::Result<Option<String>> {
    let expected = digest(&payload);
    let mut tx = begin_seal_write(pool).await?;
    if !lock_claim(&mut tx, target, job).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    match target {
        Target::Bucket(_) => {
            // Removal may proceed as soon as the durable reservation commits.
            // If removal wins, its purge replaces this key with an empty object.
            let first_dispatch = records::reserve_archive_upload(&mut tx, &job.request_id, object).await?;
            tx.commit().await?;
            let confirmed = target.publish(name.clone(), payload).await.unwrap_or(false);
            if first_dispatch && confirmed {
                records::acknowledge_archive_upload(pool, job, object).await?;
            }
        }
        Target::Directory { .. } => {
            // The local write and its fsync complete before the request lock is released.
            if target.publish(name.clone(), payload).await.is_err() {
                tx.rollback().await?;
                return Ok(None);
            }
            tx.commit().await?;
        }
    }
    let verified = target.read(&name, limit, None).await.ok()
        .filter(|bytes| digest(bytes) == expected)
        .map(|_| expected);
    Ok(verified)
}

async fn begin_seal_write(pool: &db::PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    // Make room for a short request update before deferring the entire seal.
    // Preserve a tighter lock deadline set by the operator.
    sqlx::query(
        "SELECT set_config('lock_timeout',
                    least($1, coalesce(nullif(setting::int, 0), $1))::text, true)
         FROM pg_settings WHERE name = 'lock_timeout'",
    )
    .bind(SEAL_LOCK_TIMEOUT_MS)
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

async fn lock_claim(
    tx: &mut Transaction<'_, Postgres>,
    target: &Target,
    job: &records::DueArchive,
) -> sqlx::Result<bool> {
    match records::lock_archive_claim(tx, target.id(), job).await {
        Err(error) if matches!(
            error.as_database_error().and_then(|error| error.code()).as_deref(),
            Some("55P03" | "57014")
        ) => Ok(false),
        result => result,
    }
}
