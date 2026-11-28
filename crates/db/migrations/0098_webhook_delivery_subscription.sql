ALTER TABLE public.gateway_webhook_deliveries ADD COLUMN subscription_id text;

CREATE OR REPLACE FUNCTION public.set_gateway_webhook_delivery_project() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF NEW.request_id IS NOT NULL THEN
        SELECT project_id, webhook_subscription_id INTO STRICT NEW.project_id, NEW.subscription_id
        FROM public.gateway_requests WHERE id = NEW.request_id;
    ELSE
        SELECT project_id, webhook_subscription_id INTO STRICT NEW.project_id, NEW.subscription_id
        FROM public.workflow_runs WHERE id = NEW.workflow_run_id;
    END IF;
    RETURN NEW;
END;
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (98, 97);
