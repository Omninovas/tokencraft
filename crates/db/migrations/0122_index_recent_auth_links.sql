CREATE INDEX password_resets_recent_issue_idx ON password_resets (user_id, created_at DESC)
WHERE identity_generation IS NOT NULL;

CREATE INDEX email_verifications_recent_issue_idx ON email_verifications (user_id, created_at DESC);

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (122, 121);
