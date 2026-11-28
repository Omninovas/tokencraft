-- The new ordered index also supports older workers' check_at scans.
DROP INDEX public.gateway_content_restores_due_idx;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (113, 111);
