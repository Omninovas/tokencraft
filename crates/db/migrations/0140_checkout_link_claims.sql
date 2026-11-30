-- Pin the processor return URL before sending the first create request.
ALTER TABLE public.gateway_checkout_topups
    ADD COLUMN link_return_url text,
    ADD COLUMN link_lease_until timestamptz,
    ADD CONSTRAINT gateway_checkout_link_lease_has_return_url
        CHECK (link_lease_until IS NULL OR link_return_url IS NOT NULL);

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (140, 139);
