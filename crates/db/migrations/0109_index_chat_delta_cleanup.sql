-- Let scoped reads continue while the existing schedules are backfilled.
LOCK TABLE public.gateway_provider_runs IN SHARE ROW EXCLUSIVE MODE;

WITH incomplete AS (
    SELECT r.id, greatest(min(d.stored_at), coalesce(r.failed_at, r.uncertain_at, r.canceled_at))
                 + interval '1 hour' AS eligible_at
    FROM public.gateway_chat_deltas d JOIN public.gateway_requests r ON r.id = d.request_id
    WHERE r.adapter IN ('openrouter_chat', 'openai_compatible_chat') AND r.succeeded_at IS NULL
      AND num_nonnulls(r.failed_at, r.uncertain_at, r.canceled_at) > 0
    GROUP BY r.id
)
UPDATE public.gateway_provider_runs p SET stream_cleanup_at = incomplete.eligible_at
FROM incomplete WHERE p.request_id = incomplete.id
  AND p.stream_cleanup_at IS DISTINCT FROM incomplete.eligible_at;

CREATE INDEX gateway_chat_delta_cleanup_idx
    ON public.gateway_provider_runs (stream_cleanup_at, request_id)
    WHERE stream_cleanup_at IS NOT NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (109, 106);
