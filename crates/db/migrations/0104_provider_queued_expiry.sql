CREATE INDEX gateway_provider_queued_expiry_idx
    ON public.gateway_requests (least(created_at, dispatch_after), id)
    WHERE dispatched_at IS NULL AND num_nonnulls(succeeded_at, failed_at, canceled_at) = 0;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (104, 102);
