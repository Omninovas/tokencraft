ALTER TABLE public.gateway_webhook_deliveries
    ADD COLUMN redrive_version integer NOT NULL DEFAULT 0 CHECK (redrive_version >= 0),
    ADD COLUMN redrive_receipt_digest bytea CHECK (octet_length(redrive_receipt_digest) = 32);
