-- Compatibility results keep their JSON shape, while queued binary outputs
-- continue to use the verified artifact store. Existing rows met lower bounds.
ALTER TABLE public.gateway_provider_runs
    DROP CONSTRAINT gateway_provider_runs_check,
    ADD CONSTRAINT gateway_provider_runs_response_payload_check
        CHECK (response_payload IS NULL OR (
            result_expires_at IS NOT NULL AND octet_length(response_payload) <= 5242880
        )) NOT VALID;

ALTER TABLE public.gateway_chat_deltas
    DROP CONSTRAINT gateway_chat_deltas_payload_check,
    ADD CONSTRAINT gateway_chat_deltas_payload_check
        CHECK (octet_length(payload) BETWEEN 29 AND 2162752) NOT VALID;

-- Older processes cannot pack or read archive manifests with larger results.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (128, 128);
