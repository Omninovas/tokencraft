ALTER TABLE public.gateway_provider_runs
    ADD COLUMN approved_fallback_targets jsonb
    CHECK (jsonb_typeof(approved_fallback_targets) = 'object');

-- A prior worker can switch to an unapproved target because it ignores these bindings.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (131, 131);
