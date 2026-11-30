-- Each bit identifies a manifest or artifact key that may still receive a PUT.
ALTER TABLE public.gateway_content_history
    ADD COLUMN archive_uploads smallint NOT NULL DEFAULT 0,
    ADD COLUMN fenced_purge_at timestamptz;

CREATE OR REPLACE FUNCTION public.remove_gateway_chat_history_input() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $function$
BEGIN
    DELETE FROM public.gateway_content_restores WHERE request_id = NEW.id;
    UPDATE public.gateway_content_history
    SET input = NULL,
        -- Keep schema-147 workers from deleting keys that need a storage fence.
        retry_at = CASE
            WHEN archive_uploads <> 0 THEN 'infinity'::timestamptz
            WHEN digest IS NOT NULL AND retry_at > clock_timestamp() THEN retry_at
        END,
        fenced_purge_at = CASE WHEN archive_uploads <> 0 THEN
            greatest(NEW.content_removed_at, CASE WHEN digest IS NOT NULL THEN retry_at END)
        END,
        purge_requested_at = NEW.content_removed_at
    WHERE request_id = NEW.id;
    RETURN NULL;
END;
$function$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (148, 147);
