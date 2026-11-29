-- Identify claims made by workers that record the provider send boundary.
-- Leave existing claims ambiguous, including old zero-cost submissions.
ALTER TABLE public.gateway_requests ADD COLUMN chat_submission_pending boolean NOT NULL DEFAULT false;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (120, 119);
