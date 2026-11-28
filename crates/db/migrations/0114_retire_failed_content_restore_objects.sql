-- Keep restore progress readable while reconciling historical failed groups.
LOCK TABLE public.gateway_content_restores IN SHARE ROW EXCLUSIVE MODE;

UPDATE public.gateway_content_restores pending
SET state = 'failed'
WHERE pending.state = 'pending' AND EXISTS (
    SELECT 1 FROM public.gateway_content_restores failed
    WHERE failed.request_id = pending.request_id AND failed.state = 'failed'
);

-- Restore workers hold the request lock when they record a terminal result.
CREATE FUNCTION public.fail_pending_content_restore_objects() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $function$
BEGIN
    UPDATE public.gateway_content_restores
    SET state = 'failed'
    WHERE request_id = NEW.request_id AND state = 'pending';
    RETURN NULL;
END;
$function$;

CREATE TRIGGER fail_pending_content_restore_objects
    AFTER UPDATE OF state ON public.gateway_content_restores
    FOR EACH ROW WHEN (OLD.state IS DISTINCT FROM NEW.state AND NEW.state = 'failed')
    EXECUTE FUNCTION public.fail_pending_content_restore_objects();

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (114, 113);
