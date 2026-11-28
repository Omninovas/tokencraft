-- Keep the index build separate from the backfill transaction. Acquire the
-- lock for the constraint before scanning or indexing the delivery table.
ALTER TABLE public.gateway_webhook_deliveries ALTER COLUMN project_id SET NOT NULL;

CREATE INDEX gateway_webhook_project_history_idx
    ON public.gateway_webhook_deliveries (project_id, id DESC);

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (97, 94);
