CREATE TABLE public.gateway_adapter_billing_observations (
    request_id text NOT NULL REFERENCES public.gateway_requests(id),
    binding_digest text NOT NULL CHECK (binding_digest ~ '^[a-f0-9]{64}$'),
    connector_handle text NOT NULL,
    observation_digest text NOT NULL CHECK (observation_digest ~ '^[a-f0-9]{64}$'),
    evidence jsonb NOT NULL CHECK (jsonb_typeof(evidence) = 'object'),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (request_id, observation_digest)
);
CREATE INDEX gateway_adapter_billing_read_idx
    ON public.gateway_adapter_billing_observations (request_id, binding_digest, connector_handle, recorded_at DESC);
CREATE TRIGGER gateway_adapter_billing_immutable
    BEFORE UPDATE OR DELETE ON public.gateway_adapter_billing_observations
    FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE TABLE public.gateway_catalog_rate_verifications (
    scope_digest text NOT NULL CHECK (scope_digest ~ '^[a-f0-9]{64}$'),
    revision integer NOT NULL CHECK (revision > 0),
    request_id text NOT NULL REFERENCES public.gateway_requests(id),
    evidence_revision integer NOT NULL CHECK (evidence_revision >= 0),
    reviewer_id text NOT NULL,
    evidence_ref text NOT NULL CHECK (evidence_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'),
    note text NOT NULL CHECK (char_length(note) BETWEEN 1 AND 500),
    verified_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    valid_until timestamptz NOT NULL CHECK (valid_until > verified_at),
    PRIMARY KEY (scope_digest, revision)
);
CREATE TRIGGER gateway_catalog_rate_verification_immutable
    BEFORE UPDATE OR DELETE ON public.gateway_catalog_rate_verifications
    FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

-- A new discrepancy invalidates approvals for its exact scope until a later review.
CREATE TABLE public.gateway_catalog_rate_conflicts (
    scope_digest text NOT NULL CHECK (scope_digest ~ '^[a-f0-9]{64}$'),
    request_id text NOT NULL REFERENCES public.gateway_requests(id),
    evidence_revision integer NOT NULL CHECK (evidence_revision > 0),
    observed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (scope_digest, request_id, evidence_revision)
);
CREATE INDEX gateway_catalog_rate_conflict_time_idx
    ON public.gateway_catalog_rate_conflicts (scope_digest, observed_at DESC);
CREATE TRIGGER gateway_catalog_rate_conflict_immutable
    BEFORE UPDATE OR DELETE ON public.gateway_catalog_rate_conflicts
    FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

ALTER TABLE public.gateway_cost_reconciliation
    DROP CONSTRAINT gateway_cost_reconciliation_state_check,
    ADD CHECK (state IN (
        'pending', 'matched', 'variance', 'missing_charge', 'missing_handle', 'native_charge_only',
        'metered_only', 'aggregate_only', 'source_unavailable', 'source_error', 'ambiguous_charge', 'conflicting_charge'
    ));

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (136, 136);

ALTER TABLE public.gateway_cost_reconciliation
    DROP CONSTRAINT gateway_cost_reconciliation_supplier_receipt_check,
    ADD CHECK (supplier_receipt ~ '^[A-Za-z0-9_:.-]{1,128}$');
