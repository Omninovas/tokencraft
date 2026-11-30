-- Processor ids are stable plugin identifiers. Approval events may precede
-- the existence of a capture id.
ALTER TABLE gateway_checkout_topups DROP CONSTRAINT gateway_checkout_topups_processor_check;
ALTER TABLE gateway_checkout_topups ADD CONSTRAINT gateway_checkout_topups_processor_check
    CHECK (processor ~ '^[a-z][a-z0-9_]{0,63}$');
ALTER TABLE gateway_checkout_events ALTER COLUMN payment_id DROP NOT NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (138, 138);
