-- Separate permission to send from the worker claim used for lease and queue bookkeeping.
ALTER TABLE public.gateway_requests ADD COLUMN provider_submit_started_at timestamptz;

-- Schema 116 workers continue to write the earlier provider-specific evidence.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (117, 116);
