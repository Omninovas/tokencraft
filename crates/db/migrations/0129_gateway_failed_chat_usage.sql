-- A completed supplier report can meter a chat request whose output fails the
-- gateway contract. Retain its usage without counting a delivered output.
ALTER TABLE public.gateway_usage_observations
    DROP CONSTRAINT gateway_usage_observations_output_count_check,
    ADD CONSTRAINT gateway_usage_observations_output_count_check CHECK (
        CASE
            WHEN source IN ('openrouter_stream_partial', 'local_chat_stream_partial', 'connector_charge')
                THEN output_count = 0
            WHEN source = 'local_chat_report' AND output_count = 0
                THEN num_nonnulls(amount_usd_nanos, input_tokens, output_tokens) > 0
            ELSE output_count > 0
        END
    ) NOT VALID;

-- The previous gateway already reads and exports zero counts without change.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (129, 128);
