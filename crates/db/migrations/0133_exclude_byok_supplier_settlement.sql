-- Users settle provider-account requests with their own providers.
CREATE OR REPLACE FUNCTION public.gateway_supplier_settlement_mode(request public.gateway_requests)
RETURNS text LANGUAGE sql STABLE STRICT
SET search_path = pg_catalog, pg_temp
AS $$
    SELECT CASE
        WHEN ($1).adapter = 'mock'
            OR ($1).quote #>> '{funding,mode}' = 'provider_account'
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

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (133, 132);
