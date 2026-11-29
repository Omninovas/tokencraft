-- Existing rows passed the stricter 16 KiB check. Enforce the larger limit for
-- new writes without scanning the provider-run table under the schema lock.
ALTER TABLE public.gateway_provider_runs
    DROP CONSTRAINT gateway_provider_runs_request_payload_check,
    ADD CONSTRAINT gateway_provider_runs_request_payload_check
        CHECK (request_payload IS NULL OR octet_length(request_payload) <= 32768) NOT VALID;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (115, 114);
