CREATE INDEX gateway_content_fenced_purge_ready_idx
    ON public.gateway_content_history (target, fenced_purge_at, request_id)
    WHERE fenced_purge_at IS NOT NULL AND purged_at IS NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (149, 147);
