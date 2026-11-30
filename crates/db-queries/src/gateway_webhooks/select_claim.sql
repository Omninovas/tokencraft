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
               OR (($5::jsonb ->> s.destination_id) = s.destination_url AND NOT EXISTS (
                    SELECT 1 FROM gateway_webhook_cooldowns c
                    WHERE c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
                      AND c.available_after > statement_timestamp()
               )))
        LIMIT 1 FOR UPDATE OF d SKIP LOCKED FOR SHARE OF s SKIP LOCKED
    ) ready
    ORDER BY h.available_at, h.id LIMIT 1
), fallback_due AS MATERIALIZED (
    -- A few paused or locked deliveries can fill the head while most
    -- subscriptions are asleep. Probe the due index before walking all lanes.
    SELECT d.subscription_id
    FROM gateway_webhook_deliveries d
    WHERE d.state IN ('pending', 'sending') AND d.available_at <= statement_timestamp()
      AND NOT EXISTS (SELECT 1 FROM preferred)
      AND (SELECT count(*) FROM due_head) = $4
    ORDER BY d.available_at, d.id LIMIT 64
), fallback_full AS MATERIALIZED (
    SELECT count(*) = 64 AS saturated FROM fallback_due
), active_subscriptions AS (
    -- Jump between subscription keys. An alias with a large paused backlog
    -- contributes one lookup, regardless of how many events are waiting.
    (SELECT d.subscription_id
     FROM gateway_webhook_deliveries d
     WHERE d.state IN ('pending', 'sending') AND d.subscription_id IS NOT NULL
       AND (SELECT saturated FROM fallback_full)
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
), candidate_subscriptions AS (
    SELECT DISTINCT subscription_id FROM fallback_due
    WHERE subscription_id IS NOT NULL AND NOT (SELECT saturated FROM fallback_full)
    UNION ALL
    SELECT subscription_id FROM active_subscriptions
), lanes AS MATERIALIZED (
    -- A worker with a different registry can close terminal deliveries, but
    -- only a worker with the saved ID and URL can lease an attempt.
    SELECT s.id, s.revoked_at IS NULL AND (
        ($5::jsonb ->> s.destination_id) IS DISTINCT FROM s.destination_url
        OR EXISTS (
            SELECT 1 FROM gateway_webhook_cooldowns c
            WHERE c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
              AND c.available_after > statement_timestamp()
        )
    ) AS close_only
    FROM candidate_subscriptions a
    CROSS JOIN LATERAL (
        -- Use a primary-key lookup so a generic plan cannot rescan the
        -- subscription list for every lane.
        SELECT s.id, s.revoked_at, s.destination_id, s.destination_url
        FROM gateway_webhook_subscriptions s
        WHERE s.id = a.subscription_id
          AND s.destination_id <> ALL($1::text[]) AND s.destination_url <> ALL($3::text[])
        LIMIT 1
    ) s
), ranked_lanes AS MATERIALIZED (
    -- Find each lane's first visible row without taking locks. Visit lanes in
    -- that order so a claim need not lock candidates in unrelated lanes.
    SELECT l.id AS subscription_id, l.close_only, head.id, head.available_at
    FROM lanes l
    CROSS JOIN LATERAL (
        (SELECT d.id, d.available_at
         FROM gateway_webhook_deliveries d
         WHERE d.state IN ('pending', 'sending') AND d.subscription_id = ANY(ARRAY[l.id])
           AND d.available_at <= statement_timestamp() AND NOT l.close_only
         ORDER BY d.subscription_id, d.available_at, d.id LIMIT 1)
        UNION ALL
        (SELECT d.id, d.available_at
         FROM gateway_webhook_deliveries d
         WHERE d.state IN ('pending', 'sending') AND d.subscription_id = l.id AND l.close_only
           AND public.gateway_webhook_close_at(d.available_at, d.deadline_at, d.attempt_count - d.attempt_baseline)
               <= statement_timestamp()
         ORDER BY public.gateway_webhook_close_at(d.available_at, d.deadline_at, d.attempt_count - d.attempt_baseline),
                  d.available_at, d.id LIMIT 1)
    ) head
    ORDER BY head.available_at, head.id
), fallback AS (
    SELECT coalesce(due.id, closing.id) AS id
    FROM ranked_lanes l
    CROSS JOIN LATERAL (
        SELECT s.id FROM gateway_webhook_subscriptions s WHERE s.id = l.subscription_id
        LIMIT 1 FOR SHARE OF s SKIP LOCKED
    ) subscription
    -- Apply SKIP LOCKED before the limit so a locked prefix cannot hide a
    -- later unlocked delivery. Exactly one of these schedules is eligible.
    LEFT JOIN LATERAL (
        SELECT d.id
        FROM gateway_webhook_deliveries d
        WHERE d.state IN ('pending', 'sending') AND d.subscription_id = ANY(ARRAY[subscription.id])
          AND d.available_at <= statement_timestamp() AND NOT l.close_only
        ORDER BY d.subscription_id, d.available_at, d.id LIMIT 1 FOR UPDATE OF d SKIP LOCKED
    ) due ON true
    LEFT JOIN LATERAL (
        SELECT d.id
        FROM gateway_webhook_deliveries d
        WHERE d.state IN ('pending', 'sending') AND d.subscription_id = subscription.id AND l.close_only
          AND public.gateway_webhook_close_at(d.available_at, d.deadline_at, d.attempt_count - d.attempt_baseline)
              <= statement_timestamp()
        ORDER BY public.gateway_webhook_close_at(d.available_at, d.deadline_at, d.attempt_count - d.attempt_baseline),
                 d.available_at, d.id LIMIT 1 FOR UPDATE OF d SKIP LOCKED
    ) closing ON true
    WHERE due.id IS NOT NULL OR closing.id IS NOT NULL
    ORDER BY l.available_at, l.id LIMIT 1
), candidates AS (
    SELECT id FROM preferred
    UNION ALL
    SELECT id FROM fallback
)
SELECT claim.*
FROM candidates candidate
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
           OR (($5::jsonb ->> s.destination_id) = s.destination_url AND NOT EXISTS (
                SELECT 1 FROM gateway_webhook_cooldowns c
                WHERE c.receiver_digest = sha256(convert_to(s.destination_url, 'UTF8'))
                  AND c.available_after > statement_timestamp()
           )))
    LIMIT 1 FOR UPDATE OF d SKIP LOCKED FOR SHARE OF s SKIP LOCKED
) claim
