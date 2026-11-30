CREATE OR REPLACE FUNCTION public.remove_gateway_chat_history_input() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $function$
BEGIN
    DELETE FROM public.gateway_content_restores WHERE request_id = NEW.id;
    UPDATE public.gateway_content_history
    SET input = NULL,
        -- A sealed archive may have an authorized storage restore in flight.
        retry_at = CASE WHEN digest IS NOT NULL AND retry_at > clock_timestamp() THEN retry_at END,
        purge_requested_at = NEW.content_removed_at
    WHERE request_id = NEW.id;
    RETURN NULL;
END;
$function$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (147, 146);
