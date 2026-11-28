ALTER TABLE public.gateway_provider_runs ADD COLUMN receipt_lookup_anchor timestamptz;

-- An acknowledgement or a submission failure can change both tables in one
-- statement. Stamping after that statement's changes also covers older workers.
CREATE FUNCTION public.set_connector_receipt_lookup_anchor() RETURNS trigger
LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, pg_temp
AS $function$
DECLARE
    anchor timestamptz;
BEGIN
    IF NEW.upstream_handle IS NULL
       AND NEW.error_code IN ('connector_submission_unconfirmed', 'submission_interrupted') THEN
        SELECT least(r.uncertain_at, r.dispatched_at) INTO anchor
        FROM public.gateway_requests r
        WHERE r.id = NEW.request_id AND r.adapter = 'connector_queue'
          AND r.uncertain_at IS NOT NULL AND r.dispatched_at IS NOT NULL
          AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.content_removed_at) = 0;
    END IF;

    UPDATE public.gateway_provider_runs
    SET receipt_lookup_anchor = anchor
    WHERE request_id = NEW.request_id AND receipt_lookup_anchor IS DISTINCT FROM anchor;
    RETURN NULL;
END;
$function$;

CREATE TRIGGER stamp_connector_receipt_lookup_anchor
    AFTER INSERT OR UPDATE OF error_code, upstream_handle ON public.gateway_provider_runs
    FOR EACH ROW WHEN (
        NEW.receipt_lookup_anchor IS NOT NULL OR
        (NEW.upstream_handle IS NULL AND NEW.error_code IN ('connector_submission_unconfirmed', 'submission_interrupted'))
    ) EXECUTE FUNCTION public.set_connector_receipt_lookup_anchor();

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (105, 104);
