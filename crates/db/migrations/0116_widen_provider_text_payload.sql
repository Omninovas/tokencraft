-- A 6,000-byte chat input can occupy roughly 36 KiB after JSON escaping.
-- Previous writes already met a smaller limit, so the replacement skips a scan.
ALTER TABLE public.gateway_provider_runs
    DROP CONSTRAINT gateway_provider_runs_request_payload_check,
    ADD CONSTRAINT gateway_provider_runs_request_payload_check
        CHECK (request_payload IS NULL OR octet_length(request_payload) <= 49152) NOT VALID;

ALTER TABLE public.gateway_content_history
    DROP CONSTRAINT gateway_chat_history_input_check,
    ADD CONSTRAINT gateway_chat_history_input_check
        CHECK (octet_length(input) <= 49152) NOT VALID;

-- Older processes cannot pack or read archive manifests with larger inputs.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (116, 116);
