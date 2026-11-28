-- A completion notification can wake a normal poll, but an explicit
-- connector delay remains the lower bound for the next read.
ALTER TABLE public.gateway_provider_runs ADD COLUMN poll_retry_after timestamptz;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (101, 100);
