CREATE INDEX gateway_provider_active_expiry_idx
    ON public.gateway_provider_runs (
        least(poll_deadline, CASE WHEN accepted_at IS NULL THEN lease_until END), request_id
    )
    WHERE least(poll_deadline, CASE WHEN accepted_at IS NULL THEN lease_until END) IS NOT NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (103, 102);
