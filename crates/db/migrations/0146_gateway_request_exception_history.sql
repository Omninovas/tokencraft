-- Keep sparse failed, canceled, and unconfirmed pages in project order.
CREATE INDEX gateway_requests_exception_history_idx
    ON public.gateway_requests (account_id, project_id, sid DESC)
    WHERE failed_at IS NOT NULL OR canceled_at IS NOT NULL OR uncertain_at IS NOT NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (146, 145);
