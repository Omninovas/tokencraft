ALTER TABLE public.user_sso_connections
    DROP CONSTRAINT user_sso_connections_provider_check,
    ADD CONSTRAINT user_sso_connections_provider_check
        CHECK (provider IN ('google', 'github', 'artcraft')) NOT VALID;

CREATE TABLE public.artcraft_oidc_flows (
    state_digest bytea PRIMARY KEY,
    verifier text NOT NULL,
    nonce text NOT NULL,
    return_to text NOT NULL,
    initiating_session_id text,
    expires_at timestamptz NOT NULL
);

CREATE INDEX artcraft_oidc_flows_expires_at_idx
    ON public.artcraft_oidc_flows (expires_at);

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (150, 149);
