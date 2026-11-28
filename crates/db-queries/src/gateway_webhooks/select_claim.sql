WITH RECURSIVE due_head AS MATERIALIZED (
    SELECT d.id, d.available_at
    FROM gateway_webhook_deliveries d
    WHERE d.state IN ('pending', 'sending') AND d.available_at <= statement_timestamp()
    ORDER BY d.available_at, d.id LIMIT $4
), preferred AS MATERIALIZED (
    SELECT h.id, h.available_at
    FROM due_head h
    CROSS JOIN LATERAL (
        SELECT d.id
        FROM gateway_webhook_deliveries d JOIN gateway_webhook_subscriptions s ON s.id = d.subscription_id
        WHERE d.id = h.id AND d.state IN ('pending', 'sending') AND d.available_at <= statement_timestamp()
          AND s.destination_id <> ALL($1::text[]) AND s.destination_url <> ALL($3::text[])
          AND (s.revoked_at IS NOT NULL OR d.deadline_at <= statement_timestamp()
               OR d.attempt_count - d.attempt_baseline >= $2
               OR NOT EXISTS (
                    SELECT 1 FROM gateway_webhook_cooldowns c
                    WHERE c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
                      AND c.available_after > statement_timestamp()
               ))
        LIMIT 1 FOR UPDATE OF d SKIP LOCKED FOR SHARE OF s SKIP LOCKED
    ) ready
    ORDER BY h.available_at, h.id LIMIT 1
), active_subscriptions AS (
    -- Jump between subscription keys. An alias with a large paused backlog
    -- contributes one lookup, regardless of how many events are waiting.
    (SELECT d.subscription_id
     FROM gateway_webhook_deliveries d
     WHERE d.state IN ('pending', 'sending') AND d.subscription_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM preferred)
       AND (SELECT count(*) FROM due_head) = $4
     ORDER BY d.subscription_id LIMIT 1)
    UNION ALL
    SELECT next.subscription_id
    FROM active_subscriptions current
    CROSS JOIN LATERAL (
        SELECT d.subscription_id
        FROM gateway_webhook_deliveries d
        WHERE d.state IN ('pending', 'sending') AND d.subscription_id IS NOT NULL
          AND d.subscription_id > current.subscription_id
        ORDER BY d.subscription_id LIMIT 1
    ) next
), lanes AS MATERIALIZED (
    SELECT s.id, s.revoked_at IS NULL AND EXISTS (
        SELECT 1 FROM gateway_webhook_cooldowns c
        WHERE c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
          AND c.available_after > statement_timestamp()
    ) AS cooled
    FROM active_subscriptions a JOIN gateway_webhook_subscriptions s ON s.id = a.subscription_id
    WHERE s.destination_id <> ALL($1::text[]) AND s.destination_url <> ALL($3::text[])
), candidates AS (
    SELECT id, available_at FROM preferred
    UNION ALL
    SELECT candidate.id, candidate.available_at
    FROM lanes l
    CROSS JOIN LATERAL (
        (SELECT d.id, d.available_at
         FROM gateway_webhook_deliveries d
         WHERE d.state IN ('pending', 'sending') AND d.subscription_id = ANY(ARRAY[l.id])
           AND d.available_at <= statement_timestamp() AND NOT l.cooled
         ORDER BY d.subscription_id, d.available_at, d.id LIMIT $4)
        UNION ALL
        (SELECT d.id, d.available_at
         FROM gateway_webhook_deliveries d
         WHERE d.state IN ('pending', 'sending') AND d.subscription_id = l.id AND l.cooled
           AND public.gateway_webhook_close_at(d.available_at, d.deadline_at, d.attempt_count - d.attempt_baseline)
               <= statement_timestamp()
         ORDER BY public.gateway_webhook_close_at(d.available_at, d.deadline_at, d.attempt_count - d.attempt_baseline),
                  d.available_at, d.id LIMIT $4)
    ) candidate
), ordered AS MATERIALIZED (
    SELECT id, available_at FROM candidates ORDER BY available_at, id
)
SELECT claim.*
FROM ordered candidate
CROSS JOIN LATERAL (
    SELECT d.id, d.state, d.payload, d.attempt_count, d.attempt_baseline, s.id AS subscription_id,
           s.destination_id, s.destination_url, s.signing_version,
           coalesce(d.request_id, d.workflow_run_id) AS "subject_id!",
           (d.workflow_run_id IS NOT NULL) AS "is_workflow!", r.trace_id, r.admission_span_id,
           (s.signing_rotated_at > clock_timestamp() - interval '24 hours') AS sign_with_previous,
           (d.deadline_at <= clock_timestamp()) AS "expired!", s.revoked_at
    FROM gateway_webhook_deliveries d
    LEFT JOIN gateway_requests r ON r.id = d.request_id
    LEFT JOIN workflow_runs w ON w.id = d.workflow_run_id
    JOIN gateway_webhook_subscriptions s ON s.id = d.subscription_id
                                       AND s.id = coalesce(r.webhook_subscription_id, w.webhook_subscription_id)
    WHERE d.id = candidate.id AND d.state IN ('pending', 'sending') AND d.available_at <= statement_timestamp()
      AND s.destination_id <> ALL($1::text[]) AND s.destination_url <> ALL($3::text[])
      AND (s.revoked_at IS NOT NULL OR d.deadline_at <= statement_timestamp()
           OR d.attempt_count - d.attempt_baseline >= $2
           OR NOT EXISTS (
                SELECT 1 FROM gateway_webhook_cooldowns c
                WHERE c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
                  AND c.available_after > statement_timestamp()
           ))
    LIMIT 1 FOR UPDATE OF d SKIP LOCKED FOR SHARE OF s SKIP LOCKED
) claim
ORDER BY candidate.available_at, candidate.id LIMIT 1
