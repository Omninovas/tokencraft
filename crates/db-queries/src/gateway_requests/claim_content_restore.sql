WITH candidates AS MATERIALIZED (
    (
        SELECT request_id, slot
        FROM gateway_content_restores
        WHERE $2::boolean AND state = 'pending' AND check_at <= statement_timestamp()
        ORDER BY check_at, request_id, slot
        LIMIT 16
    )
    UNION ALL
    SELECT request_id, slot
    FROM gateway_content_restores
    WHERE NOT $2::boolean AND state = 'pending'
      AND tsrange(check_at AT TIME ZONE 'UTC', greatest(
          check_at AT TIME ZONE 'UTC', (requested_at AT TIME ZONE 'UTC') + interval '48 hours'
      )) @> (statement_timestamp() AT TIME ZONE 'UTC')
), due AS (
    SELECT j.request_id, j.slot
    FROM candidates candidate
    CROSS JOIN LATERAL (
        SELECT r.id FROM gateway_requests r
        WHERE r.id = candidate.request_id AND r.content_removed_at IS NULL
        OFFSET 0
    ) r
    CROSS JOIN LATERAL (
        SELECT c.request_id FROM gateway_content_history c
        WHERE c.request_id = r.id AND c.target = $1 AND c.expires_at > clock_timestamp()
        LIMIT 1
    ) c
    CROSS JOIN LATERAL (
        -- Check the selected row by primary key before testing its schedule.
        SELECT j.request_id, j.slot, j.check_at
        FROM (
            SELECT request_id, slot, check_at, requested_at, state
            FROM gateway_content_restores
            WHERE (request_id, slot) = (c.request_id, candidate.slot)
            LIMIT 1
        ) j
        WHERE j.state = 'pending' AND j.check_at <= statement_timestamp()
          AND j.requested_at > statement_timestamp() - interval '48 hours'
          AND NOT EXISTS (
              SELECT 1 FROM gateway_content_restores other
              WHERE other.request_id = j.request_id AND other.state = 'failed'
          )
        OFFSET 0
    ) j
    ORDER BY j.check_at, j.request_id, j.slot
    LIMIT 1 FOR UPDATE OF r, j SKIP LOCKED
)
UPDATE gateway_content_restores j SET check_at = clock_timestamp() + interval '45 seconds'
FROM due WHERE (j.request_id, j.slot) = (due.request_id, due.slot)
RETURNING j.request_id, j.slot, j.requested_at, j.checksum, j.byte_limit, j.attempted,
          j.retrieval_submissions, j.retrieval_confirmed, j.check_at AS claim_until
