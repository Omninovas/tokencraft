CREATE INDEX gateway_content_restores_claim_order_idx
    ON public.gateway_content_restores (check_at, request_id, slot)
    WHERE state = 'pending';

-- An empty range represents a check that cannot run before the restore expires.
CREATE INDEX gateway_content_restores_claim_window_idx
    ON public.gateway_content_restores USING gist (
        tsrange(check_at AT TIME ZONE 'UTC', greatest(
            check_at AT TIME ZONE 'UTC', (requested_at AT TIME ZONE 'UTC') + interval '48 hours'
        ))
    )
    WHERE state = 'pending';

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (112, 111);
