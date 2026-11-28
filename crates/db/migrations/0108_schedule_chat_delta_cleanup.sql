CREATE FUNCTION public.schedule_gateway_chat_delta_cleanup() RETURNS trigger
LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, pg_temp
AS $function$
DECLARE
    finished_at timestamptz;
    oldest_delta timestamptz;
    eligible_at timestamptz;
BEGIN
    IF NEW.succeeded_at IS NULL THEN
        finished_at := coalesce(NEW.failed_at, NEW.uncertain_at, NEW.canceled_at);
    END IF;
    IF finished_at IS NOT NULL THEN
        SELECT min(stored_at) INTO oldest_delta FROM public.gateway_chat_deltas WHERE request_id = NEW.id;
        IF oldest_delta IS NOT NULL THEN
            eligible_at := greatest(finished_at, oldest_delta) + interval '1 hour';
        END IF;
    END IF;

    UPDATE public.gateway_provider_runs SET stream_cleanup_at = eligible_at
    WHERE request_id = NEW.id AND stream_cleanup_at IS DISTINCT FROM eligible_at;
    RETURN NULL;
END;
$function$;

CREATE TRIGGER schedule_gateway_chat_delta_cleanup
    AFTER UPDATE OF succeeded_at, failed_at, uncertain_at, canceled_at ON public.gateway_requests
    FOR EACH ROW WHEN (
        NEW.adapter IN ('openrouter_chat', 'openai_compatible_chat')
        AND (OLD.succeeded_at, OLD.failed_at, OLD.uncertain_at, OLD.canceled_at)
            IS DISTINCT FROM (NEW.succeeded_at, NEW.failed_at, NEW.uncertain_at, NEW.canceled_at)
    ) EXECUTE FUNCTION public.schedule_gateway_chat_delta_cleanup();

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (108, 106);
