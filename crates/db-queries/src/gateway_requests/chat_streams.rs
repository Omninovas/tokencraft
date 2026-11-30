use chrono::{DateTime, Utc};
use ids::GatewayRequestId;
use sqlx::{PgExecutor, PgPool, Postgres, Transaction};

use super::{RequestScope, RequestStatus};

pub const PAGE_SIZE: usize = 32;

pub struct Delta {
    pub ordinal: i16,
    pub payload: Vec<u8>,
}

pub struct StreamPage {
    pub status: RequestStatus,
    pub created_at: DateTime<Utc>,
    pub content_removed_at: Option<DateTime<Utc>>,
    pub chunks: Vec<Delta>,
}

pub struct ChatProgress {
    pub status: RequestStatus,
    pub content_removed_at: Option<DateTime<Utc>>,
}

pub struct CompletedChat {
    pub created_at: DateTime<Utc>,
    pub succeeded_at: DateTime<Utc>,
    pub payload: Vec<u8>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
}

pub enum ContentAvailability {
    Available,
    Removed,
    Expired,
}

/// Check current retention without touching or locking the stored deltas.
pub async fn content_availability(
    pool: &PgPool,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<ContentAvailability>> {
    let row = sqlx::query!(
        r#"SELECT (r.content_removed_at IS NOT NULL) AS "removed!",
                  CASE WHEN r.succeeded_at IS NOT NULL THEN
                      p.response_payload IS NULL OR p.result_expires_at IS NULL
                          OR p.result_expires_at <= clock_timestamp()
                  ELSE
                      coalesce(r.failed_at, r.uncertain_at, r.canceled_at, 'infinity'::timestamptz)
                          <= clock_timestamp() - interval '1 hour'
                  END AS "expired!"
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.id = $1 AND r.account_id = $2 AND r.project_id = $3
             AND ($4::text IS NULL OR r.client_ref = $4)
             AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')"#,
        request.as_str(), scope.account.as_str(), scope.project.as_str(), scope.client_ref,
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| {
        if row.removed {
            ContentAvailability::Removed
        } else if row.expired {
            ContentAvailability::Expired
        } else {
            ContentAvailability::Available
        }
    }))
}

struct StreamRow {
    status: RequestStatus,
    created_at: DateTime<Utc>,
    content_removed_at: Option<DateTime<Utc>>,
    ordinal: Option<i16>,
    payload: Option<Vec<u8>>,
}

pub async fn append(
    pool: &PgPool,
    request: &str,
    lease: DateTime<Utc>,
    ordinal: i16,
    payload: &[u8],
    upstream_handle: &str,
) -> sqlx::Result<bool> {
    let changed = sqlx::query!(
        "WITH live AS (
           SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.id = $1 AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat') AND p.lease_until = $2
             AND p.lease_until > clock_timestamp()
             AND num_nonnulls(r.succeeded_at, r.failed_at, r.uncertain_at, r.canceled_at) = 0
           FOR UPDATE OF r
         ), saved AS (
           INSERT INTO gateway_chat_deltas (request_id, ordinal, payload)
           SELECT id, $3, $4 FROM live RETURNING request_id, stored_at
         )
         UPDATE gateway_provider_runs p SET stream_started_at = coalesce(p.stream_started_at, saved.stored_at),
             upstream_handle = coalesce(p.upstream_handle, $5)
         FROM saved WHERE p.request_id = saved.request_id",
        request, lease, ordinal, payload, upstream_handle,
    ).execute(pool).await?;
    Ok(changed.rows_affected() == 1)
}

// Buffered and streamed polls use the same scope and lifecycle rules. Only a
// stream poll touches the delta table, and neither poll needs the usage ledger.
macro_rules! select_progress {
    ($row:ident, $scope:ident, $request:ident, $columns:literal, $joins:literal, $order:literal $(, $arg:expr)*) => {
        sqlx::query_as!(
            $row,
            r#"SELECT CASE
                    WHEN r.uncertain_at IS NOT NULL THEN 'awaiting_reconciliation'
                    WHEN r.failed_at IS NOT NULL THEN 'failed'
                    WHEN r.canceled_at IS NOT NULL THEN 'canceled'
                    WHEN r.succeeded_at IS NOT NULL THEN 'succeeded'
                    WHEN r.dispatched_at IS NOT NULL THEN 'running'
                    ELSE 'queued'
                  END AS "status!: RequestStatus",
                  r.content_removed_at
                  "# + $columns + r#"
         FROM gateway_requests r
         "# + $joins + r#"
         WHERE r.id = $1 AND r.account_id = $2 AND r.project_id = $3
           AND ($4::text IS NULL OR r.client_ref = $4)
           AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')
         "# + $order,
            $request.as_str(), $scope.account.as_str(), $scope.project.as_str(), $scope.client_ref
            $(, $arg)*,
        )
    };
}

pub async fn progress<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<ChatProgress>> {
    select_progress!(ChatProgress, scope, request, "", "", "").fetch_optional(exec).await
}

pub async fn read<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
    after: i16,
) -> sqlx::Result<Option<StreamPage>> {
    let rows = select_progress!(
        StreamRow, scope, request,
        r#", r.created_at, d.ordinal AS "ordinal?", d.payload AS "payload?""#,
        r#"LEFT JOIN gateway_provider_runs p ON p.request_id = r.id
         LEFT JOIN LATERAL (
           SELECT ordinal, payload FROM gateway_chat_deltas
           WHERE request_id = p.request_id AND ordinal > $5
             AND r.content_removed_at IS NULL
             AND coalesce(p.result_expires_at,
                 coalesce(r.succeeded_at, r.failed_at, r.uncertain_at, r.canceled_at, statement_timestamp())
                     + interval '1 hour') > statement_timestamp()
           ORDER BY ordinal LIMIT $6
         ) d ON true"#,
        "ORDER BY d.ordinal",
        after,
        PAGE_SIZE as i64
    ).fetch_all(exec).await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    Ok(Some(StreamPage {
        status: first.status,
        created_at: first.created_at,
        content_removed_at: first.content_removed_at,
        chunks: rows.into_iter().filter_map(|row| {
            row.ordinal.zip(row.payload).map(|(ordinal, payload)| Delta { ordinal, payload })
        }).collect(),
    }))
}

pub async fn completed<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
    include_usage: bool,
) -> sqlx::Result<Option<CompletedChat>> {
    macro_rules! select_completion {
        ($counts:literal, $join:literal) => {
            sqlx::query_as!(
                CompletedChat,
                r#"SELECT r.created_at, r.succeeded_at AS "succeeded_at!", p.response_payload AS "payload!",
                  "# + $counts + r#"
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           "# + $join + r#"
           WHERE r.id = $1 AND r.account_id = $2 AND r.project_id = $3
             AND ($4::text IS NULL OR r.client_ref = $4)
             AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')
             AND r.succeeded_at IS NOT NULL AND r.content_removed_at IS NULL
             AND p.result_expires_at > statement_timestamp() AND p.response_payload IS NOT NULL"#,
                request.as_str(), scope.account.as_str(), scope.project.as_str(), scope.client_ref,
            )
        };
    }

    if include_usage {
        select_completion!(
            r#"usage.input_tokens AS "input_tokens?", usage.output_tokens AS "output_tokens?""#,
            "LEFT JOIN LATERAL (
             SELECT input_tokens, output_tokens FROM gateway_usage_observations
             WHERE account_id = r.account_id AND request_id = r.id AND attempt_number = 1
               AND source IN ('openrouter_report', 'openrouter_stream_partial',
                              'local_chat_report', 'local_chat_stream_partial')
             ORDER BY source LIMIT 1
           ) usage ON true"
        ).fetch_optional(exec).await
    } else {
        select_completion!(r#"NULL::integer AS "input_tokens?", NULL::integer AS "output_tokens?""#, "")
            .fetch_optional(exec).await
    }
}

pub async fn record_detach(pool: &PgPool, request: &GatewayRequestId) -> sqlx::Result<()> {
    let Some(mut tx) = pool.try_begin().await? else {
        return Ok(());
    };
    sqlx::query(
        "SELECT set_config('lock_timeout', '250ms', true),
                set_config('statement_timeout', '500ms', true)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE gateway_provider_runs SET stream_detached_at = clock_timestamp()
         WHERE request_id = $1 AND stream_detached_at IS NULL",
        request.as_str(),
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn purge_expired(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<()> {
    let due = sqlx::query_scalar!(
        "SELECT r.id FROM gateway_provider_runs p
         JOIN gateway_requests r ON r.id = p.request_id
         WHERE p.stream_cleanup_at <= statement_timestamp()
         ORDER BY p.stream_cleanup_at, p.request_id LIMIT 64
         FOR UPDATE OF r, p SKIP LOCKED",
    )
    .fetch_all(&mut **tx)
    .await?;
    if due.is_empty() {
        return Ok(());
    }

    // Recheck retention under the request locks and cap each pass at 64 chunks.
    // Limit the lookups to those requests even in a generic prepared plan.
    sqlx::query!(
        "DELETE FROM gateway_chat_deltas d USING (
           SELECT chunk.request_id, chunk.ordinal
           FROM unnest($1::text[]) AS due(id)
           CROSS JOIN LATERAL (
             SELECT r.id FROM gateway_requests r
             WHERE r.id = due.id AND r.succeeded_at IS NULL
               AND coalesce(r.failed_at, r.uncertain_at, r.canceled_at) <= statement_timestamp() - interval '1 hour'
             LIMIT 1
           ) terminal
           CROSS JOIN LATERAL (
             SELECT d.request_id, d.ordinal, d.stored_at FROM gateway_chat_deltas d
             WHERE d.request_id = terminal.id AND d.stored_at <= statement_timestamp() - interval '1 hour'
             OFFSET 0
           ) chunk
           ORDER BY chunk.stored_at, chunk.request_id, chunk.ordinal LIMIT 64
           FOR UPDATE OF chunk SKIP LOCKED
         ) expired WHERE (d.request_id, d.ordinal) = (expired.request_id, expired.ordinal)",
        &due,
    )
    .execute(&mut **tx)
    .await?;

    // Keep a schedule for a partial batch, or clear it after a drain or a
    // removal performed by an older worker.
    sqlx::query!(
        "WITH remaining AS (
           SELECT r.id, CASE WHEN r.succeeded_at IS NULL AND d.oldest IS NOT NULL
                                 AND num_nonnulls(r.failed_at, r.uncertain_at, r.canceled_at) > 0
                      THEN greatest(d.oldest, coalesce(r.failed_at, r.uncertain_at, r.canceled_at))
                           + interval '1 hour' END AS eligible_at
           FROM gateway_requests r
           LEFT JOIN LATERAL (
             SELECT min(stored_at) AS oldest FROM gateway_chat_deltas WHERE request_id = r.id GROUP BY request_id
           ) d ON true
           WHERE r.id = ANY($1::text[])
         )
         UPDATE gateway_provider_runs p SET stream_cleanup_at = remaining.eligible_at
         FROM remaining WHERE p.request_id = remaining.id
           AND p.stream_cleanup_at IS DISTINCT FROM remaining.eligible_at",
        &due,
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}
