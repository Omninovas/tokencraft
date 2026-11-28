-- Keep content metadata readable while installing the schedules.
LOCK TABLE public.gateway_content_history IN SHARE ROW EXCLUSIVE MODE;

UPDATE public.gateway_content_history c
SET purge_requested_at = r.content_removed_at
FROM public.gateway_requests r
WHERE r.id = c.request_id AND r.content_removed_at IS NOT NULL AND c.purged_at IS NULL
  AND c.purge_requested_at IS DISTINCT FROM r.content_removed_at;

CREATE INDEX gateway_content_archive_ready_idx
    ON public.gateway_content_history (target, greatest(archive_at, retry_at), request_id)
    WHERE archive_at IS NOT NULL AND input IS NOT NULL AND digest IS NULL
      AND purged_at IS NULL AND purge_requested_at IS NULL;

CREATE INDEX gateway_content_expiry_ready_idx
    ON public.gateway_content_history (expires_at, request_id)
    WHERE purged_at IS NULL AND purge_requested_at IS NULL;

CREATE INDEX gateway_content_purge_ready_idx
    ON public.gateway_content_history (target, greatest(purge_requested_at, retry_at), request_id)
    WHERE purged_at IS NULL AND input IS NULL AND purge_requested_at IS NOT NULL;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (111, 109);
