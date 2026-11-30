CREATE TABLE gateway_assets (
    id text PRIMARY KEY,
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_ref text CHECK (client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'),
    content_type text NOT NULL CHECK (length(content_type) BETWEEN 1 AND 64),
    byte_length integer NOT NULL CHECK (byte_length BETWEEN 1 AND 16777216),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    payload bytea NOT NULL CHECK (octet_length(payload) = byte_length + 28),
    expires_at timestamptz NOT NULL,
    FOREIGN KEY (account_id, project_id) REFERENCES gateway_projects(account_id, id) ON DELETE CASCADE
);

CREATE INDEX gateway_assets_scope_idx ON gateway_assets (account_id, project_id, client_ref, sha256, expires_at);
CREATE INDEX gateway_assets_expiry_idx ON gateway_assets (expires_at, id);
