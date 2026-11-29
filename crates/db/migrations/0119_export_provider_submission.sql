-- Acquire locks in request-writer order while replacing the lifecycle trigger.
LOCK TABLE public.gateway_requests IN SHARE ROW EXCLUSIVE MODE;

ALTER TABLE public.gateway_export_events
    DROP CONSTRAINT gateway_export_events_event_type_check,
    ADD CONSTRAINT gateway_export_events_event_type_check CHECK (event_type IN (
        'request.accepted', 'request.dispatched', 'request.requeued', 'request.succeeded',
        'request.canceled', 'request.failed', 'request.outcome_unconfirmed', 'request.content_removed',
        'request.recovered', 'usage.observed', 'usage.supplier_settled'
    )) NOT VALID;

CREATE OR REPLACE FUNCTION public.capture_gateway_request_export(
    request public.gateway_requests, kind text, happened_at timestamptz
) RETURNS void LANGUAGE sql
SET search_path = pg_catalog, public, pg_temp
AS $$
    INSERT INTO public.gateway_export_events
        (account_id, project_id, request_id, client_ref, event_type, observation_key, occurred_at, data)
    VALUES (
        request.account_id, request.project_id, request.id, request.client_ref, kind,
        CASE
            WHEN kind = 'request.requeued'
              OR (kind = 'request.dispatched' AND happened_at = request.provider_submit_started_at)
                THEN extract(epoch FROM happened_at)::text
            -- Keep the original first-event key for unconfirmed outcomes, including archived history.
            WHEN kind = 'request.outcome_unconfirmed' AND EXISTS (
                SELECT 1 FROM public.gateway_export_events first_event
                WHERE first_event.request_id = request.id AND first_event.event_type = kind
                  AND first_event.observation_key = '' AND first_event.occurred_at <> happened_at
            ) THEN extract(epoch FROM happened_at)::text
            ELSE ''
        END,
        happened_at,
        jsonb_build_object(
            'model', request.model, 'provider', request.provider, 'offer_id', request.offer_id,
            'adapter', request.adapter, 'estimated_usd_nanos', request.estimated_usd_nanos::text
        ) || CASE kind
            WHEN 'request.dispatched' THEN jsonb_build_object('dispatch_evidence', CASE
                WHEN request.adapter = 'mock' THEN 'mock_dispatch'
                WHEN happened_at = request.provider_submit_started_at THEN 'submission_authorized'
                ELSE 'legacy_dispatch'
            END)
            WHEN 'request.requeued' THEN jsonb_build_object('dispatch_after', request.dispatch_after)
            ELSE '{}'::jsonb
        END
    )
    ON CONFLICT (request_id, event_type, observation_key) DO NOTHING;
$$;

CREATE OR REPLACE FUNCTION public.capture_gateway_request_export_trigger()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.accepted', NEW.created_at);
        RETURN NULL;
    END IF;
    IF NEW.provider_submit_started_at IS NOT NULL
        AND NEW.provider_submit_started_at IS DISTINCT FROM OLD.provider_submit_started_at THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.dispatched', NEW.provider_submit_started_at);
    ELSIF OLD.dispatched_at IS NULL AND NEW.dispatched_at IS NOT NULL AND (
        NEW.adapter = 'mock' OR (NEW.guarded_dispatch_at IS DISTINCT FROM NEW.dispatched_at
            AND num_nonnulls(NEW.provider_submit_started_at, NEW.connector_submit_started_at, NEW.billable_dispatch_at) = 0)
    ) THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.dispatched', NEW.dispatched_at);
    END IF;
    IF OLD.dispatched_at IS NOT NULL AND NEW.dispatched_at IS NULL
        AND num_nonnulls(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.uncertain_at) = 0
        AND (OLD.provider_submit_started_at >= OLD.dispatched_at
            OR (OLD.provider_submit_started_at IS NULL AND EXISTS (
                SELECT 1 FROM public.gateway_export_events e
                WHERE e.request_id = NEW.id AND e.event_type = 'request.dispatched' AND e.observation_key = ''
            ))) THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.requeued', clock_timestamp());
    END IF;
    IF OLD.succeeded_at IS NULL AND NEW.succeeded_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.succeeded', NEW.succeeded_at);
    END IF;
    IF OLD.canceled_at IS NULL AND NEW.canceled_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.canceled', NEW.canceled_at);
    END IF;
    IF OLD.failed_at IS NULL AND NEW.failed_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.failed', NEW.failed_at);
    END IF;
    IF OLD.uncertain_at IS NULL AND NEW.uncertain_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.outcome_unconfirmed', NEW.uncertain_at);
    ELSIF OLD.uncertain_at IS NOT NULL AND NEW.uncertain_at IS NULL
        AND NEW.dispatched_at IS NOT NULL
        AND num_nonnulls(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.content_removed_at) = 0 THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.recovered', clock_timestamp());
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER gateway_request_export ON public.gateway_requests;
CREATE TRIGGER gateway_request_export
    AFTER INSERT OR UPDATE OF dispatched_at, provider_submit_started_at, succeeded_at, canceled_at, failed_at, uncertain_at
    ON public.gateway_requests FOR EACH ROW EXECUTE FUNCTION public.capture_gateway_request_export_trigger();

-- Schema 118 workers already persist the authorization that drives the new events.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (119, 118);
