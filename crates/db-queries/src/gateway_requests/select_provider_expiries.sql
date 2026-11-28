WITH active AS (
    SELECT r.id, deadline.at
    FROM gateway_provider_runs p
    CROSS JOIN LATERAL (
        SELECT least(p.poll_deadline, CASE WHEN p.accepted_at IS NULL THEN p.lease_until END) AS at
    ) deadline
    CROSS JOIN LATERAL (
        SELECT r.id FROM gateway_requests r
        WHERE r.id = p.request_id AND (
            r.canceled_at IS NOT NULL OR (
                num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
                AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
            )
        )
        LIMIT 1 FOR UPDATE OF r SKIP LOCKED
    ) r
    WHERE deadline.at IS NOT NULL AND deadline.at <= statement_timestamp()
    ORDER BY deadline.at, p.request_id LIMIT 32
), queued AS (
    SELECT r.id, least(r.created_at, r.dispatch_after) + interval '15 minutes' AS at
    FROM gateway_requests r
    CROSS JOIN LATERAL (
        SELECT p.request_id FROM gateway_provider_runs p
        WHERE p.request_id = r.id AND p.request_payload IS NOT NULL
          AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
        LIMIT 1
    ) p
    WHERE r.dispatched_at IS NULL AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
      AND least(r.created_at, r.dispatch_after) <= statement_timestamp() - interval '15 minutes'
    ORDER BY least(r.created_at, r.dispatch_after), r.id
    LIMIT 32 FOR UPDATE OF r SKIP LOCKED
), due AS (
    SELECT id, at FROM active
    UNION ALL
    SELECT id, at FROM queued
)
SELECT id AS "id!" FROM due GROUP BY id ORDER BY min(at), id LIMIT 32
