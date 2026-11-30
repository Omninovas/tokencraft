-- Draft tests use the same client scope for input artifacts and child requests.
ALTER TABLE public.workflow_runs
    DROP CONSTRAINT workflow_runs_check3,
    ADD CONSTRAINT workflow_runs_client_ref_format
        CHECK (client_ref IS NULL OR client_ref ~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,63}$');
