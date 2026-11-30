-- Keep newest-first history and date-window Usage on their own index orders.
CREATE INDEX gateway_requests_credential_history_idx
    ON gateway_requests (account_id, project_id, admitting_key_id, sid DESC)
    WHERE admitting_key_id IS NOT NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (143, 142);
