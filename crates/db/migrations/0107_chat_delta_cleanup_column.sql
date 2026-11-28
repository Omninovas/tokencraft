ALTER TABLE public.gateway_provider_runs ADD COLUMN stream_cleanup_at timestamptz;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (107, 106);
