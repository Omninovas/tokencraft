-- A chain may contain three approved switches and one availability retry for
-- each of its four offers. Existing histories already satisfy the wider limit.
ALTER TABLE public.gateway_provider_runs
    DROP CONSTRAINT gateway_provider_runs_route_retries_check,
    ADD CONSTRAINT gateway_provider_runs_route_retries_check
        CHECK (jsonb_typeof(route_retries) = 'array' AND jsonb_array_length(route_retries) <= 7) NOT VALID;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (126, 124);
