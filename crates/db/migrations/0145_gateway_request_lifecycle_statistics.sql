-- Give claims a lifecycle estimate that reflects both live and retained requests.
CREATE STATISTICS public.gateway_request_adapter_lifecycle_stats
    ON adapter, (num_nonnulls(succeeded_at, failed_at, canceled_at))
    FROM public.gateway_requests;

ANALYZE public.gateway_requests (adapter, succeeded_at, failed_at, canceled_at);

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (145, 144);
