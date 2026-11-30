WITH active AS (
    SELECT r.id, deadline.at
    FROM gateway_provider_runs p
    JOIN gateway_requests r ON r.id = p.request_id
    CROSS JOIN LATERAL (
        SELECT least(p.poll_deadline, CASE WHEN p.accepted_at IS NULL THEN p.lease_until END) AS at
    ) deadline
    WHERE deadline.at IS NOT NULL AND deadline.at <= statement_timestamp()
      AND (
          r.canceled_at IS NOT NULL OR (
              num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
              AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
          )
      )
    ORDER BY deadline.at, p.request_id
    LIMIT 32 FOR UPDATE OF r, p SKIP LOCKED
), queued AS (
    SELECT r.id, least(r.created_at, r.dispatch_after) + interval '15 minutes' AS at
    FROM gateway_requests r
    JOIN gateway_provider_runs p ON p.request_id = r.id
    WHERE r.dispatched_at IS NULL AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
      AND least(r.created_at, r.dispatch_after) <= statement_timestamp() - interval '15 minutes'
      AND p.request_payload IS NOT NULL
      AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
    ORDER BY least(r.created_at, r.dispatch_after), r.id
    LIMIT 32 FOR UPDATE OF r, p SKIP LOCKED
), due AS (
    SELECT id, at FROM active
    UNION ALL
    SELECT id, at FROM queued
)
SELECT id AS "id!" FROM due GROUP BY id ORDER BY min(at), id LIMIT 32
