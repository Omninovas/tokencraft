-- Drain older gateways before applying this migration. They still present claims as eligible.
CREATE FUNCTION public.gateway_supplier_settlement_mode(request public.gateway_requests)
RETURNS text LANGUAGE sql STABLE STRICT
SET search_path = pg_catalog, pg_temp
AS $$
    SELECT CASE
        WHEN ($1).adapter = 'mock'
            OR num_nonnulls(($1).succeeded_at, ($1).failed_at, ($1).canceled_at, ($1).uncertain_at) = 0
            THEN 'ineligible'
        WHEN ($1).provider_submit_started_at IS NOT NULL
            OR ($1).connector_submit_started_at IS NOT NULL
            OR ($1).billable_dispatch_at IS NOT NULL
            OR ($1).succeeded_at IS NOT NULL
            -- Older workers did not distinguish a claim from submission authorization.
            OR (($1).dispatched_at IS NOT NULL AND ($1).guarded_dispatch_at IS DISTINCT FROM ($1).dispatched_at)
            OR EXISTS (
                SELECT 1 FROM public.gateway_provider_runs p WHERE p.request_id = ($1).id
                  AND (num_nonnulls(p.accepted_at, p.upstream_handle, p.result_observed_at, p.stream_started_at) > 0
                       OR p.route_retries <> '[]'::jsonb OR p.compute_attempts <> '[]'::jsonb)
            )
            OR EXISTS (
                SELECT 1 FROM public.gateway_usage_observations u
                WHERE (u.account_id, u.request_id) = (($1).account_id, ($1).id) AND u.source <> 'mock_provider'
            )
            THEN 'eligible'
        ELSE 'reversal_only'
    END
$$;

CREATE OR REPLACE FUNCTION public.sequence_gateway_supplier_settlement()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    request public.gateway_requests%ROWTYPE;
    settlement_mode text;
    previous_revision integer;
    previous_amount bigint;
BEGIN
    SELECT r.* INTO request FROM public.gateway_requests r WHERE r.id = NEW.request_id FOR UPDATE OF r;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'supplier settlement requires an existing request' USING ERRCODE = '23514';
    END IF;
    SELECT revision, amount_usd_nanos INTO previous_revision, previous_amount
        FROM public.gateway_supplier_settlements
        WHERE request_id = NEW.request_id ORDER BY revision DESC LIMIT 1;
    settlement_mode := public.gateway_supplier_settlement_mode(request);
    IF settlement_mode = 'ineligible' OR (settlement_mode = 'reversal_only'
        AND (coalesce(previous_amount, 0) = 0 OR NEW.amount_usd_nanos <> 0)) THEN
        RAISE EXCEPTION 'supplier settlement requires recorded submission evidence or a prior amount to reverse'
            USING ERRCODE = '23514';
    END IF;
    IF NEW.revision <> coalesce(previous_revision, 0)::bigint + 1 OR NEW.amount_usd_nanos < 0 THEN
        RAISE EXCEPTION 'invalid supplier settlement revision or amount' USING ERRCODE = '23514';
    END IF;
    NEW.delta_usd_nanos := NEW.amount_usd_nanos - coalesce(previous_amount, 0);
    RETURN NEW;
END;
$$;
