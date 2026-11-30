use db_queries::gateway_requests::{artifacts as artifact_rows, content_history as records};

use super::{artifact_name, pack, request_id, Target, MAX_BUNDLE};
use crate::gateway_demo::{artifacts, catalog::digest, providers::ProviderRuntime};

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
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    if !records::lock_archive_claim(&mut tx, target.id(), &job).await? {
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
                publish(pool, target, job, artifact_name(&id, slot), payload, limit).await?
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
        publish(pool, target, job, format!("{id}.tch"), data, MAX_BUNDLE)
            .await?
            .map(|manifest| (manifest, checksums)),
    )
}

async fn publish(
    pool: &db::PgPool,
    target: &Target,
    job: &records::DueArchive,
    name: String,
    payload: Vec<u8>,
    limit: usize,
) -> sqlx::Result<Option<String>> {
    let expected = digest(&payload);
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    if !records::lock_archive_claim(&mut tx, target.id(), job).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let Ok(confirmed) = target.publish(name.clone(), payload).await else {
        tx.rollback().await?;
        return Ok(None);
    };
    let verify = async {
        let bytes = target.read(&name, limit, None).await.ok()?;
        (digest(&bytes) == expected).then_some(expected)
    };
    if confirmed {
        tx.commit().await?;
        return Ok(verify.await);
    }

    // Reconcile an unconfirmed mutation before releasing the request lock.
    let verified = verify.await;
    tx.commit().await?;
    Ok(verified)
}
