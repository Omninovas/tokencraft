CREATE TABLE gateway_inference_batches (
    id text PRIMARY KEY, -- batch_{ulid}
    account_id text NOT NULL,
    project_id text NOT NULL,
    actor_id text NOT NULL,
    client_ref text CHECK (client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'),
    key_digest text NOT NULL CHECK (key_digest ~ '^[0-9a-f]{64}$'),
    intent_digest text NOT NULL CHECK (intent_digest ~ '^[0-9a-f]{64}$'),
    item_count smallint NOT NULL CHECK (item_count BETWEEN 1 AND 32),
    created_at timestamptz NOT NULL DEFAULT now(),
    closed_at timestamptz,
    driver_id text,
    driver_until timestamptz,
    UNIQUE (account_id, project_id, actor_id, key_digest),
    CHECK ((driver_id IS NULL) = (driver_until IS NULL)),
    CHECK (closed_at IS NULL OR driver_id IS NULL)
);

CREATE TABLE gateway_inference_batch_items (
    batch_id text NOT NULL,
    ordinal smallint NOT NULL CHECK (ordinal BETWEEN 0 AND 31),
    request_id text,
    error_code text,
    PRIMARY KEY (batch_id, ordinal),
    CHECK ((request_id IS NULL) <> (error_code IS NULL))
);
