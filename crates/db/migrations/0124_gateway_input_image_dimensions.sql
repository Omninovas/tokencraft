ALTER TABLE gateway_assets
    ADD COLUMN image_width integer,
    ADD COLUMN image_height integer,
    ADD CONSTRAINT gateway_assets_image_dimensions
        CHECK ((image_width IS NULL AND image_height IS NULL)
            OR (image_width IS NOT NULL AND image_height IS NOT NULL AND image_width > 0 AND image_height > 0));

ALTER TABLE gateway_artifacts
    ADD COLUMN image_width integer,
    ADD COLUMN image_height integer,
    ADD CONSTRAINT gateway_artifacts_image_dimensions
        CHECK ((image_width IS NULL AND image_height IS NULL)
            OR (image_width IS NOT NULL AND image_height IS NOT NULL AND image_width > 0 AND image_height > 0));

-- This lease-bound storage also holds the sealed multi-asset envelope. The
-- envelope has at most 16 MiB of raw bytes, encoded in JSON with role metadata.
ALTER TABLE gateway_provider_workflow_frames
    DROP CONSTRAINT gateway_provider_workflow_frames_encrypted_png_check,
    ADD CONSTRAINT gateway_provider_workflow_frames_attachment_size
        CHECK (octet_length(encrypted_png) BETWEEN 29 AND 22400000);
