CREATE INDEX gateway_webhook_subscription_due_idx
    ON public.gateway_webhook_deliveries (subscription_id, available_at, id)
    WHERE state IN ('pending', 'sending') AND subscription_id IS NOT NULL;

-- Keep the last attempt (six) aligned with the worker retry policy. A
-- cooled receiver can still retire an expired event or an exhausted lease.
CREATE FUNCTION public.gateway_webhook_close_at(
    available_at timestamptz, deadline_at timestamptz, tries integer
) RETURNS timestamptz LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN greatest(available_at, CASE WHEN tries >= 6 THEN available_at ELSE deadline_at END);

CREATE INDEX gateway_webhook_subscription_close_idx
    ON public.gateway_webhook_deliveries (
        subscription_id, public.gateway_webhook_close_at(available_at, deadline_at, attempt_count - attempt_baseline),
        available_at, id
    )
    WHERE state IN ('pending', 'sending') AND subscription_id IS NOT NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (100, 97);
