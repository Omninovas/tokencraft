-- A later outcome or settlement must win over an in-flight billing lookup.
CREATE OR REPLACE FUNCTION public.enqueue_gateway_cost_reconciliation()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changed boolean := false;
BEGIN
    IF NOT public.gateway_cost_trackable(NEW) THEN
        RETURN NULL;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        changed := ROW(OLD.succeeded_at, OLD.failed_at, OLD.canceled_at, OLD.uncertain_at,
                       OLD.provider_submit_started_at, OLD.billable_dispatch_at)
            IS DISTINCT FROM
                   ROW(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.uncertain_at,
                       NEW.provider_submit_started_at, NEW.billable_dispatch_at);
    END IF;

    INSERT INTO public.gateway_cost_reconciliation AS existing (request_id, request_sid)
        VALUES (NEW.id, NEW.sid)
    ON CONFLICT (request_id) DO UPDATE
        SET next_check_at = least(existing.next_check_at, excluded.next_check_at),
            lease_version = existing.lease_version + 1
        WHERE changed;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.gateway_cost_recheck_after_settlement()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE public.gateway_cost_reconciliation
        SET next_check_at = least(next_check_at, clock_timestamp()),
            lease_version = lease_version + 1
        WHERE request_id = NEW.request_id;
    RETURN NULL;
END;
$$;

-- Schema 140 workers already check the claim generation under the case lock.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (141, 140);
