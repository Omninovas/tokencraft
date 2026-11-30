-- Preserve the credential that admitted the request without changing its idempotency scope.
ALTER TABLE gateway_requests ADD COLUMN admitting_key_id text;

CREATE INDEX gateway_requests_key_actor_history_idx
    ON gateway_requests (account_id, project_id, actor_id, sid DESC);
CREATE INDEX gateway_requests_admitting_key_idx
    ON gateway_requests (account_id, project_id, admitting_key_id, created_at DESC)
    WHERE admitting_key_id IS NOT NULL;
CREATE INDEX account_audit_logs_project_key_creator_idx
    ON account_audit_logs (account_id, target_id, sid DESC)
    WHERE event = 'api_key_created' AND target_type = 'gateway_project_key';

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (134, 133);
