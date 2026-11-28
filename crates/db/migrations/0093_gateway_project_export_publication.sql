-- Drain transactions that used the former global publisher lock before
-- switching every caller of the function to project row locks.
SELECT pg_advisory_xact_lock(761293, 1);

CREATE OR REPLACE FUNCTION public.publish_gateway_export_events(batch_size integer, only_project text)
RETURNS integer LANGUAGE plpgsql
SET plan_cache_mode = force_custom_plan AS $$
DECLARE
    scope_account text;
    published integer;
BEGIN
    IF only_project IS NOT NULL THEN
        SELECT account_id INTO scope_account FROM public.gateway_projects WHERE id = only_project;
        IF NOT FOUND THEN
            RETURN 0;
        END IF;
    END IF;

    -- A project lock serializes sequence assignment and scheduling for that
    -- project. NO KEY UPDATE is compatible with FK checks on new events.
    -- Also lock each pending row so its predicate is rechecked if another
    -- publisher committed after this statement took its snapshot.
    WITH ready AS (
        SELECT e.id, e.sid, e.account_id, e.project_id
        FROM public.gateway_export_events e
        JOIN public.gateway_projects p ON p.id = e.project_id AND p.account_id = e.account_id
        WHERE e.published_seq IS NULL
          AND (only_project IS NULL OR (e.account_id = scope_account AND e.project_id = only_project))
        ORDER BY e.sid LIMIT batch_size
        FOR NO KEY UPDATE OF p SKIP LOCKED
        FOR UPDATE OF e SKIP LOCKED
    ), increments AS (
        SELECT account_id, project_id, count(*) AS size FROM ready GROUP BY account_id, project_id
    ), heads AS (
        INSERT INTO public.gateway_export_heads (account_id, project_id, watermark)
        SELECT account_id, project_id, size FROM increments
        ON CONFLICT (account_id, project_id)
        DO UPDATE SET watermark = gateway_export_heads.watermark + EXCLUDED.watermark
        RETURNING account_id, project_id, watermark
    ), numbered AS (
        SELECT id, account_id, project_id, row_number() OVER (PARTITION BY account_id, project_id ORDER BY sid) AS row_position
        FROM ready
    )
    UPDATE public.gateway_export_events e SET published_seq = h.watermark - i.size + n.row_position
    FROM numbered n
    JOIN increments i USING (account_id, project_id)
    JOIN heads h USING (account_id, project_id)
    WHERE e.id = n.id;
    GET DIAGNOSTICS published = ROW_COUNT;
    RETURN published;
END;
$$;
