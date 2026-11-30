-- Older workers cannot decode the staged chat and typed inference dispatch marker.
-- Drain them before enabling admissions on the new gateway.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (125, 125);
