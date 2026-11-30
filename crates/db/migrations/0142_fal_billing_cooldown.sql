-- The cell uses one fal billing source across its reconciliation workers.
ALTER TABLE public.gateway_cost_reconciliation_backfill ADD COLUMN fal_retry_at timestamptz;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (142, 141);
