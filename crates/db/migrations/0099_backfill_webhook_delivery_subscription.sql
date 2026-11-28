UPDATE public.gateway_webhook_deliveries d
SET subscription_id = coalesce(
    (SELECT r.webhook_subscription_id FROM public.gateway_requests r WHERE r.id = d.request_id),
    (SELECT w.webhook_subscription_id FROM public.workflow_runs w WHERE w.id = d.workflow_run_id)
)
WHERE d.subscription_id IS NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (99, 97);
