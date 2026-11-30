CREATE INDEX gateway_requests_chat_route_performance_idx
    ON public.gateway_requests (
        account_id, project_id, (coalesce(client_ref, '')),
        (jsonb_hash_extended(quote #> '{input,workload}', 0)),
        created_at DESC, sid DESC
    )
    WHERE adapter = 'openai_compatible_chat' AND provider_submit_started_at IS NOT NULL
      AND (succeeded_at IS NOT NULL OR uncertain_at IS NOT NULL OR failed_at IS NOT NULL);

-- Adding a read index does not change the prior gateway's writes.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (130, 129);
