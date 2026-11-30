use chrono::{DateTime, Utc};
use ids::GatewayRequestId;
use sqlx::{PgPool, Postgres, Transaction};

use super::{remove_content::remove_locked_content, RequestScope};

pub async fn enroll(
    tx: &mut Transaction<'_, Postgres>,
    id: &GatewayRequestId,
    target: &str,
    input: &[u8],
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO gateway_content_history (request_id, target, input) VALUES ($1, $2, $3)",
        id.as_str(),
        target,
        input,
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub struct History {
    pub phase: String,
    pub media: bool,
    pub archive_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub target: String,
    pub digest: Option<String>,
    pub input: Option<Vec<u8>>,
    pub output: Option<Vec<u8>>,
}

pub async fn read<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: RequestScope<'_>,
    id: &GatewayRequestId,
    include_content: bool,
) -> sqlx::Result<Option<History>> {
    let row = sqlx::query_as::<_, History>(
        "WITH scoped AS (
            SELECT CASE
                WHEN c.expires_at <= clock_timestamp() THEN 'expired'
                WHEN r.content_removed_at IS NOT NULL THEN 'removed'
                WHEN c.archive_at IS NULL THEN 'processing'
                WHEN c.archive_at > clock_timestamp() THEN 'available'
                WHEN c.digest IS NULL THEN 'archiving'
                ELSE 'archived' END AS phase,
                c.archive_at, c.expires_at, c.target, c.digest, c.input, p.response_payload,
                r.adapter = 'connector_queue' AS media
            FROM gateway_content_history c
            JOIN gateway_requests r ON r.id = c.request_id
            JOIN gateway_provider_runs p ON p.request_id = r.id
            WHERE r.id = $1 AND r.account_id = $2 AND r.project_id = $3
              AND ($4::text IS NULL OR r.client_ref = $4)
         )
         SELECT phase, media, archive_at, expires_at, target, digest,
                CASE WHEN $5::boolean AND phase = 'available' THEN input END AS input,
                CASE WHEN $5::boolean AND phase = 'available' THEN response_payload END AS output
         FROM scoped",
    )
    .bind(id.as_str())
    .bind(scope.account.as_str())
    .bind(scope.project.as_str())
    .bind(scope.client_ref)
    .bind(include_content)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub struct DueArchive {
    pub request_id: String,
    pub media: bool,
    pub input: Vec<u8>,
    pub output: Option<Vec<u8>>,
    pub claim_until: DateTime<Utc>,
}

pub async fn claim_archive(
    tx: &mut Transaction<'_, Postgres>,
    target: &str,
) -> sqlx::Result<Option<DueArchive>> {
    let request = sqlx::query_scalar!(
        "SELECT c.request_id FROM gateway_content_history c
         CROSS JOIN LATERAL (
           SELECT r.id FROM gateway_requests r WHERE r.id = c.request_id AND r.content_removed_at IS NULL
           LIMIT 1 FOR UPDATE OF r SKIP LOCKED
         ) locked
         WHERE c.target = $1 AND c.archive_at IS NOT NULL AND c.input IS NOT NULL AND c.digest IS NULL
           AND c.purged_at IS NULL AND c.purge_requested_at IS NULL
           AND greatest(c.archive_at, c.retry_at) <= statement_timestamp() AND c.expires_at > statement_timestamp()
         ORDER BY greatest(c.archive_at, c.retry_at), c.request_id LIMIT 1",
        target,
    )
    .fetch_optional(&mut **tx)
    .await?;
    let Some(request) = request else { return Ok(None) };

    // Recheck the schedule after taking the request lock. Persist the claim before
    // fetching storage objects so removal and expiry can proceed during reads.
    sqlx::query_as!(
        DueArchive,
        r#"UPDATE gateway_content_history c
           SET retry_at = statement_timestamp() + interval '5 minutes'
           FROM gateway_requests r, gateway_provider_runs p
           WHERE c.request_id = $1 AND r.id = c.request_id AND p.request_id = c.request_id
             AND c.target = $2 AND c.archive_at IS NOT NULL
             AND c.input IS NOT NULL AND c.digest IS NULL
             AND c.purged_at IS NULL AND c.purge_requested_at IS NULL AND r.content_removed_at IS NULL
             AND greatest(c.archive_at, c.retry_at) <= statement_timestamp() AND c.expires_at > statement_timestamp()
           RETURNING c.request_id, c.input AS "input!", p.response_payload AS "output?",
                     (r.adapter = 'connector_queue') AS "media!", c.retry_at AS "claim_until!""#,
        request,
        target,
    )
    .fetch_optional(&mut **tx)
    .await
}

/// Fence an object write or archive commit against removal, expiry, and other seal workers.
/// The caller sets a lock timeout before waiting for the request row.
pub async fn lock_archive_claim(
    tx: &mut Transaction<'_, Postgres>,
    target: &str,
    job: &DueArchive,
) -> sqlx::Result<bool> {
    let locked = sqlx::query_scalar!(
        "SELECT id FROM gateway_requests WHERE id = $1 AND content_removed_at IS NULL FOR UPDATE",
        job.request_id,
    )
    .fetch_optional(&mut **tx)
    .await?;
    if locked.is_none() {
        return Ok(false);
    }

    // Use a fresh snapshot after locking the request, as a previous owner or an
    // administrator may have changed the history row before the lock was acquired.
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM gateway_content_history
               WHERE request_id = $1 AND target = $2 AND retry_at = $3
                 AND archive_at <= clock_timestamp() AND expires_at > clock_timestamp()
                 AND retry_at > clock_timestamp() AND input IS NOT NULL AND digest IS NULL
                 AND purged_at IS NULL AND purge_requested_at IS NULL
           ) AS "owned!""#,
        job.request_id,
        target,
        job.claim_until,
    ).fetch_one(&mut **tx).await
}

/// Record the dispatched object while holding the request lock. A previous
/// ambiguous PUT keeps its bit set even if a later retry gets a definite reply.
pub async fn reserve_archive_upload(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    object: i16,
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE gateway_content_history SET archive_uploads = archive_uploads | $2
         WHERE request_id = $1 AND archive_uploads & $2 = 0",
    )
    .bind(id)
    .bind(object)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn acknowledge_archive_upload(pool: &PgPool, job: &DueArchive, object: i16) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE gateway_content_history SET archive_uploads = archive_uploads & ~$2::smallint
         WHERE request_id = $1 AND purge_requested_at IS NULL AND retry_at = $3",
    )
    .bind(&job.request_id)
    .bind(object)
    .bind(job.claim_until)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn archived(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    digest: &str,
) -> sqlx::Result<()> {
    sqlx::query!("UPDATE gateway_content_history SET input = NULL, digest = $2, retry_at = NULL WHERE request_id = $1", id, digest)
        .execute(&mut **tx).await?;
    sqlx::query!(
        "UPDATE gateway_provider_runs SET response_payload = NULL WHERE request_id = $1",
        id
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query!("DELETE FROM gateway_chat_deltas WHERE request_id = $1", id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn defer_archive(pool: &PgPool, target: &str, job: &DueArchive) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        "UPDATE gateway_content_history SET retry_at = statement_timestamp() + interval '1 minute'
         WHERE request_id = $1 AND target = $2 AND retry_at = $3 AND retry_at > statement_timestamp()
           AND input IS NOT NULL AND digest IS NULL AND purged_at IS NULL AND purge_requested_at IS NULL",
        job.request_id,
        target,
        job.claim_until,
    ).execute(pool).await?;
    Ok(result.rows_affected() == 1)
}

pub async fn expire(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<()> {
    // Content removal clears the provider payload and its request trigger updates history.
    let ids = sqlx::query_scalar!(
        "SELECT c.request_id FROM gateway_content_history c
         JOIN gateway_requests r ON r.id = c.request_id
         JOIN gateway_provider_runs p ON p.request_id = c.request_id
         WHERE r.content_removed_at IS NULL AND c.purged_at IS NULL
           AND c.purge_requested_at IS NULL AND c.expires_at <= statement_timestamp()
         ORDER BY c.expires_at, c.request_id LIMIT 64
         FOR UPDATE OF r, p, c SKIP LOCKED",
    ).fetch_all(&mut **tx).await?;
    if !ids.is_empty() {
        remove_locked_content(tx, &ids).await?;
    }
    Ok(())
}

pub struct DuePurge {
    pub request_id: String,
    pub media: bool,
    pub claim_until: DateTime<Utc>,
}

/// Commit the claim before the worker deletes the immutable object names.
pub async fn claim_purge(
    pool: &PgPool,
    target: &str,
) -> sqlx::Result<Option<DuePurge>> {
    // Keep the request lock order used by sealing and removal. Recheck the
    // schedule in UPDATE in case another worker claimed the row in the meantime.
    sqlx::query_as!(
        DuePurge,
        r#"WITH ready AS MATERIALIZED (
               SELECT c.request_id, locked.media FROM gateway_content_history c
               CROSS JOIN LATERAL (
                 SELECT r.adapter = 'connector_queue' AS media FROM gateway_requests r
                 WHERE r.id = c.request_id AND r.content_removed_at IS NOT NULL
                 LIMIT 1 FOR UPDATE OF r SKIP LOCKED
               ) locked
               WHERE c.target = $1 AND c.purged_at IS NULL AND c.input IS NULL
                 AND c.purge_requested_at IS NOT NULL
                 AND greatest(c.purge_requested_at, c.retry_at) <= statement_timestamp()
               ORDER BY greatest(c.purge_requested_at, c.retry_at), c.request_id LIMIT 1
           )
           UPDATE gateway_content_history c SET retry_at = statement_timestamp() + interval '2 minutes'
           FROM ready WHERE c.request_id = ready.request_id
             AND c.target = $1 AND c.purged_at IS NULL AND c.input IS NULL AND c.purge_requested_at IS NOT NULL
             AND greatest(c.purge_requested_at, c.retry_at) <= statement_timestamp()
           RETURNING c.request_id, ready.media AS "media!", c.retry_at AS "claim_until!""#,
        target,
    )
    .fetch_optional(pool)
    .await
}

pub async fn finish_purge(pool: &PgPool, target: &str, job: &DuePurge, deleted: bool) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE gateway_content_history SET
           digest = CASE WHEN $4 THEN NULL ELSE digest END,
           purged_at = CASE WHEN $4 THEN statement_timestamp() ELSE NULL END,
           purge_requested_at = CASE WHEN $4 THEN NULL ELSE purge_requested_at END,
           retry_at = CASE WHEN $4 THEN NULL ELSE statement_timestamp() + interval '1 minute' END
         WHERE request_id = $1 AND target = $2 AND retry_at = $3
           AND purged_at IS NULL AND input IS NULL AND purge_requested_at IS NOT NULL",
        job.request_id, target, job.claim_until, deleted,
    ).execute(pool).await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub struct FencedPurge {
    pub request_id: String,
    pub media: bool,
    pub archive_uploads: i16,
    pub claim_until: DateTime<Utc>,
}

pub async fn claim_fenced_purge(pool: &PgPool, target: &str) -> sqlx::Result<Option<FencedPurge>> {
    sqlx::query_as(
        "WITH ready AS (
           SELECT c.request_id, r.adapter = 'connector_queue' AS media
           FROM gateway_content_history c JOIN gateway_requests r ON r.id = c.request_id
           WHERE c.target = $1 AND c.purged_at IS NULL AND c.fenced_purge_at <= statement_timestamp()
           ORDER BY c.fenced_purge_at, c.request_id LIMIT 1 FOR UPDATE OF c SKIP LOCKED
         )
         UPDATE gateway_content_history c SET fenced_purge_at = statement_timestamp() + interval '2 minutes'
         FROM ready WHERE c.request_id = ready.request_id
         RETURNING c.request_id, ready.media, c.archive_uploads, c.fenced_purge_at AS claim_until",
    )
    .bind(target)
    .fetch_optional(pool)
    .await
}

pub async fn finish_fenced_purge(pool: &PgPool, job: &FencedPurge, deleted: bool) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE gateway_content_history SET
           digest = CASE WHEN $3 THEN NULL ELSE digest END,
           purged_at = CASE WHEN $3 THEN statement_timestamp() ELSE NULL END,
           purge_requested_at = CASE WHEN $3 THEN NULL ELSE purge_requested_at END,
           retry_at = CASE WHEN $3 THEN NULL ELSE retry_at END,
           fenced_purge_at = CASE WHEN $3 THEN NULL ELSE statement_timestamp() + interval '1 minute' END
         WHERE request_id = $1 AND fenced_purge_at = $2",
    )
    .bind(&job.request_id)
    .bind(job.claim_until)
    .bind(deleted)
    .execute(pool)
    .await?;
    Ok(())
}
