-- New events already get their project in schema 95. Retain the original
-- delivery ID, subject, signed body, and retry metadata on existing events.
UPDATE public.gateway_webhook_deliveries d
SET project_id = coalesce(
    (SELECT r.project_id FROM public.gateway_requests r WHERE r.id = d.request_id),
    (SELECT w.project_id FROM public.workflow_runs w WHERE w.id = d.workflow_run_id)
)
WHERE d.project_id IS NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (96, 94);
