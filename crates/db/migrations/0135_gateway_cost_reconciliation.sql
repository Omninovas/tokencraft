-- Financial evidence and operator decisions survive worker and API restarts.
CREATE SEQUENCE public.gateway_cost_alert_sequence;
CREATE TABLE public.gateway_cost_reconciliation (
    request_id text PRIMARY KEY REFERENCES public.gateway_requests (id),
    request_sid bigint UNIQUE NOT NULL,
    next_check_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    lease_version bigint NOT NULL DEFAULT 0,
    state text NOT NULL DEFAULT 'pending' CHECK (state IN (
        'pending', 'matched', 'variance', 'missing_charge', 'missing_handle',
        'native_charge_only', 'source_unavailable', 'source_error', 'ambiguous_charge', 'conflicting_charge'
    )),
    revision integer NOT NULL DEFAULT 0 CHECK (revision >= 0),
    checked_at timestamptz,
    alert_sequence bigint,
    supplier_receipt text CHECK (supplier_receipt ~ '^[A-Za-z0-9_-]{1,128}$'),
    receipt_binding_digest text CHECK (receipt_binding_digest ~ '^[a-f0-9]{64}$'),
    receipt_connector_handle text,
    UNIQUE (receipt_binding_digest, supplier_receipt),
    CHECK (num_nonnulls(supplier_receipt, receipt_binding_digest, receipt_connector_handle) IN (0, 3)),
    amount_usd_nanos bigint CHECK (amount_usd_nanos >= 0),
    evidence_digest text CHECK (evidence_digest ~ '^[a-f0-9]{64}$'),
    evidence jsonb CHECK (jsonb_typeof(evidence) = 'object'),
    review_status text NOT NULL DEFAULT 'open'
        CHECK (review_status IN ('open', 'acknowledged', 'price_review', 'closed')),
    review_version integer NOT NULL DEFAULT 0 CHECK (review_version >= 0)
);
CREATE INDEX gateway_cost_reconciliation_due_idx
    ON public.gateway_cost_reconciliation (next_check_at, request_sid);
CREATE INDEX gateway_cost_reconciliation_alerts_idx
    ON public.gateway_cost_reconciliation (alert_sequence DESC)
    WHERE state NOT IN ('pending', 'matched') AND review_status <> 'closed';

CREATE TABLE public.gateway_cost_reconciliation_history (
    request_id text NOT NULL REFERENCES public.gateway_cost_reconciliation (request_id),
    revision integer NOT NULL CHECK (revision > 0),
    state text NOT NULL,
    amount_usd_nanos bigint CHECK (amount_usd_nanos >= 0),
    evidence_digest text CHECK (evidence_digest ~ '^[a-f0-9]{64}$'),
    evidence jsonb CHECK (jsonb_typeof(evidence) = 'object'),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (request_id, revision)
);
CREATE TABLE public.gateway_cost_reconciliation_reviews (
    request_id text NOT NULL REFERENCES public.gateway_cost_reconciliation (request_id),
    review_version integer NOT NULL CHECK (review_version > 0),
    evidence_revision integer NOT NULL CHECK (evidence_revision > 0),
    actor_id text NOT NULL,
    decision text NOT NULL CHECK (decision IN ('open', 'acknowledged', 'price_review', 'closed')),
    note text NOT NULL CHECK (char_length(note) BETWEEN 1 AND 500),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (request_id, review_version)
);
CREATE TRIGGER gateway_cost_reconciliation_history_immutable
    BEFORE UPDATE OR DELETE ON public.gateway_cost_reconciliation_history
    FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();
CREATE TRIGGER gateway_cost_reconciliation_reviews_immutable
    BEFORE UPDATE OR DELETE ON public.gateway_cost_reconciliation_reviews
    FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE FUNCTION public.gateway_cost_trackable(request public.gateway_requests)
RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT ($1).adapter <> 'mock'
        AND num_nonnulls(($1).succeeded_at, ($1).failed_at, ($1).canceled_at, ($1).uncertain_at) > 0
        AND (
            ($1).provider_submit_started_at IS NOT NULL
            OR ($1).billable_dispatch_at IS NOT NULL
            OR (($1).dispatched_at IS NOT NULL
                AND ($1).guarded_dispatch_at IS DISTINCT FROM ($1).dispatched_at)
            OR EXISTS (SELECT 1 FROM public.gateway_provider_runs
                WHERE request_id = ($1).id AND accepted_at IS NOT NULL)
        );
$$;

CREATE FUNCTION public.enqueue_gateway_cost_reconciliation()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF public.gateway_cost_trackable(NEW) THEN
        INSERT INTO public.gateway_cost_reconciliation (request_id, request_sid)
            VALUES (NEW.id, NEW.sid) ON CONFLICT (request_id) DO NOTHING;
    END IF;
    RETURN NULL;
END;
$$;
CREATE TRIGGER gateway_cost_reconciliation_track
    AFTER INSERT OR UPDATE OF succeeded_at, failed_at, canceled_at, uncertain_at,
        provider_submit_started_at, billable_dispatch_at
    ON public.gateway_requests FOR EACH ROW
    EXECUTE FUNCTION public.enqueue_gateway_cost_reconciliation();

-- Walk old requests in indexed batches while the trigger covers new outcomes.
CREATE TABLE public.gateway_cost_reconciliation_backfill (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    after_sid bigint NOT NULL DEFAULT 0,
    through_sid bigint NOT NULL,
    worker_seen_at timestamptz,
    fal_checked_at timestamptz,
    fal_healthy boolean,
    CHECK (after_sid BETWEEN 0 AND through_sid)
);
INSERT INTO public.gateway_cost_reconciliation_backfill (through_sid)
    SELECT coalesce(max(sid), 0) FROM public.gateway_requests;

CREATE FUNCTION public.gateway_cost_recheck_after_settlement()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE public.gateway_cost_reconciliation SET next_check_at = least(next_check_at, clock_timestamp())
        WHERE request_id = NEW.request_id;
    RETURN NULL;
END;
$$;
CREATE TRIGGER gateway_cost_reconciliation_settlement
    AFTER INSERT ON public.gateway_supplier_settlements FOR EACH ROW
    EXECUTE FUNCTION public.gateway_cost_recheck_after_settlement();

-- Older application revisions can run the trigger once runtime grants are applied.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (135, 134);
