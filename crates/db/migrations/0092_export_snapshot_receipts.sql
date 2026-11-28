ALTER TABLE public.gateway_export_snapshots
    ADD COLUMN creation_key_digest bytea
        CHECK (octet_length(creation_key_digest) = 32);

CREATE UNIQUE INDEX gateway_export_creation_receipt_idx
    ON public.gateway_export_snapshots (account_id, project_id, requested_by, creation_key_digest)
    WHERE creation_key_digest IS NOT NULL;
