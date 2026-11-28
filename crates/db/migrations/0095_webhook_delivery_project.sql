ALTER TABLE public.gateway_webhook_deliveries ADD COLUMN project_id text;

-- The subject already belongs to a project. Derive the index key for both
-- enqueue triggers, including older gateways and direct database fixtures.
CREATE FUNCTION public.set_gateway_webhook_delivery_project() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF NEW.request_id IS NOT NULL THEN
        SELECT project_id INTO STRICT NEW.project_id FROM public.gateway_requests WHERE id = NEW.request_id;
    ELSE
        SELECT project_id INTO STRICT NEW.project_id FROM public.workflow_runs WHERE id = NEW.workflow_run_id;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER gateway_webhook_delivery_project
    BEFORE INSERT OR UPDATE OF request_id, workflow_run_id ON public.gateway_webhook_deliveries
    FOR EACH ROW EXECUTE FUNCTION public.set_gateway_webhook_delivery_project();

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (95, 94);
