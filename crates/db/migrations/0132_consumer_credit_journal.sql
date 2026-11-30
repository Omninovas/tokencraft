-- Hosted consumer inference uses one USD nano-unit projection and append-only postings.
CREATE TABLE gateway_credit_accounts (
    account_id text PRIMARY KEY,
    posted_usd_nanos bigint NOT NULL DEFAULT 0 CHECK (posted_usd_nanos >= 0),
    reserved_usd_nanos bigint NOT NULL DEFAULT 0 CHECK (
        reserved_usd_nanos >= 0 AND reserved_usd_nanos <= posted_usd_nanos
    )
);

CREATE TABLE gateway_credit_admission_control (
    singleton boolean PRIMARY KEY CHECK (singleton),
    paused boolean NOT NULL
);
INSERT INTO gateway_credit_admission_control VALUES (true, true);

CREATE TABLE gateway_credit_holds (
    request_id text PRIMARY KEY REFERENCES gateway_requests(id),
    account_id text NOT NULL REFERENCES gateway_credit_accounts(account_id),
    project_id text NOT NULL,
    offer_id text NOT NULL,
    price_revision text NOT NULL,
    currency text NOT NULL CHECK (currency = 'USD'),
    amount_usd_nanos bigint NOT NULL CHECK (amount_usd_nanos > 0),
    status text NOT NULL DEFAULT 'held' CHECK (status IN ('held', 'captured', 'released')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    resolved_at timestamptz,
    CHECK ((status = 'held') = (resolved_at IS NULL))
);

CREATE INDEX gateway_credit_active_holds ON gateway_credit_holds (account_id, request_id)
    WHERE status = 'held';

CREATE TABLE gateway_credit_postings (
    account_id text NOT NULL REFERENCES gateway_credit_accounts(account_id),
    source_ref text PRIMARY KEY,
    request_id text UNIQUE REFERENCES gateway_credit_holds(request_id),
    amount_usd_nanos bigint NOT NULL,
    posted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK ((request_id IS NULL AND amount_usd_nanos > 0)
        OR (request_id IS NOT NULL AND amount_usd_nanos < 0))
);
CREATE INDEX gateway_credit_postings_by_account ON gateway_credit_postings (account_id, posted_at);

-- Funding adapters use a stable, server-owned source reference. Only a designated
-- credit issuer receives EXECUTE. Replays with different amounts are rejected.
CREATE FUNCTION gateway_credit_grant(p_account text, p_source text, p_amount bigint)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    existing gateway_credit_postings%ROWTYPE;
BEGIN
    IF p_amount IS NULL OR p_amount <= 0 OR p_source IS NULL OR length(p_source) NOT BETWEEN 1 AND 128
        OR p_source LIKE 'inference:%' OR NOT EXISTS (
            SELECT 1 FROM accounts WHERE id = p_account AND deleted_at IS NULL AND status = 'active'
        ) THEN
        RAISE EXCEPTION 'Invalid credit grant';
    END IF;
    INSERT INTO gateway_credit_accounts (account_id) VALUES (p_account) ON CONFLICT DO NOTHING;
    PERFORM 1 FROM gateway_credit_accounts WHERE account_id = p_account FOR UPDATE;
    INSERT INTO gateway_credit_postings (account_id, source_ref, amount_usd_nanos)
        VALUES (p_account, p_source, p_amount)
        ON CONFLICT (source_ref) DO NOTHING;
    IF NOT FOUND THEN
        SELECT * INTO STRICT existing FROM gateway_credit_postings WHERE source_ref = p_source;
        IF existing.account_id <> p_account OR existing.amount_usd_nanos <> p_amount THEN
            RAISE EXCEPTION 'Credit grant reference already has a different account or amount';
        END IF;
        RETURN false;
    END IF;
    UPDATE gateway_credit_accounts SET posted_usd_nanos = posted_usd_nanos + p_amount
        WHERE account_id = p_account;
    RETURN true;
END;
$$;

-- Read the admission snapshot instead of accepting a separately supplied price.
-- The caller already inserted the request in the same transaction.
CREATE FUNCTION gateway_credit_reserve(p_request text)
RETURNS text LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    intent gateway_requests%ROWTYPE;
    amount bigint;
BEGIN
    IF (SELECT paused FROM gateway_credit_admission_control WHERE singleton FOR SHARE) IS DISTINCT FROM false THEN
        RETURN 'paused';
    END IF;
    SELECT * INTO STRICT intent FROM gateway_requests WHERE id = p_request FOR UPDATE;
    amount := (intent.quote #>> '{funding,managed_wallet_estimate_usd_nanos}')::bigint;
    IF intent.quote #>> '{funding,mode}' IS DISTINCT FROM 'managed_credits'
        OR intent.quote ->> 'currency' IS DISTINCT FROM 'USD'
        OR amount IS NULL OR amount <= 0 OR amount <> intent.estimated_usd_nanos
        OR intent.dispatched_at IS NOT NULL
        OR num_nonnulls(intent.succeeded_at, intent.failed_at, intent.canceled_at, intent.uncertain_at) > 0 THEN
        RAISE EXCEPTION 'Invalid managed credit reservation';
    END IF;
    UPDATE gateway_credit_accounts SET reserved_usd_nanos = reserved_usd_nanos + amount
        WHERE account_id = intent.account_id AND posted_usd_nanos - reserved_usd_nanos >= amount;
    IF NOT FOUND THEN
        RETURN 'insufficient';
    END IF;
    INSERT INTO gateway_credit_holds (request_id, account_id, project_id, offer_id, price_revision, currency, amount_usd_nanos)
        VALUES (intent.id, intent.account_id, intent.project_id, intent.offer_id,
            intent.quote ->> 'catalog_revision', 'USD', amount);
    RETURN 'reserved';
END;
$$;

-- Keep mixed-version writers from crossing the provider boundary without a
-- matching hold. An uncertain result never changes the wallet.
CREATE FUNCTION gateway_credit_guard_provider_send()
RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM gateway_credit_holds h
        WHERE h.request_id = NEW.id AND h.account_id = NEW.account_id AND h.project_id = NEW.project_id
          AND h.offer_id = NEW.offer_id AND h.price_revision = (NEW.quote ->> 'catalog_revision')
          AND h.currency = (NEW.quote ->> 'currency')
          AND h.amount_usd_nanos = NEW.estimated_usd_nanos AND h.status = 'held'
    ) THEN
        RAISE EXCEPTION 'Managed provider send requires an active credit hold';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER gateway_credit_guard_provider_send
BEFORE UPDATE OF provider_submit_started_at, connector_submit_started_at ON gateway_requests
FOR EACH ROW WHEN (
    NEW.quote #>> '{funding,mode}' = 'managed_credits'
    AND ((NEW.provider_submit_started_at IS NOT NULL
          AND NEW.provider_submit_started_at IS DISTINCT FROM OLD.provider_submit_started_at)
      OR (NEW.connector_submit_started_at IS NOT NULL
          AND NEW.connector_submit_started_at IS DISTINCT FROM OLD.connector_submit_started_at))
) EXECUTE FUNCTION gateway_credit_guard_provider_send();

CREATE FUNCTION gateway_credit_settle_terminal()
RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    held gateway_credit_holds%ROWTYPE;
    charged bigint;
BEGIN
    UPDATE gateway_credit_holds
        SET status = CASE WHEN NEW.succeeded_at IS NULL THEN 'released' ELSE 'captured' END,
            resolved_at = clock_timestamp()
        WHERE request_id = NEW.id AND status = 'held'
        RETURNING * INTO held;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;
    -- This fixed-price offer bills for a durable successful result. Both the
    -- result and the debit roll back if the worker's transaction fails.
    charged := CASE WHEN NEW.succeeded_at IS NOT NULL THEN held.amount_usd_nanos ELSE 0 END;
    UPDATE gateway_credit_accounts
        SET reserved_usd_nanos = reserved_usd_nanos - held.amount_usd_nanos,
            posted_usd_nanos = posted_usd_nanos - charged
        WHERE account_id = held.account_id;
    IF charged > 0 THEN
        INSERT INTO gateway_credit_postings (account_id, source_ref, request_id, amount_usd_nanos)
            VALUES (held.account_id, 'inference:' || held.request_id, held.request_id, -charged);
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER gateway_credit_settle_terminal
AFTER UPDATE OF succeeded_at, failed_at, canceled_at ON gateway_requests
FOR EACH ROW WHEN (
    NEW.quote #>> '{funding,mode}' = 'managed_credits'
    AND num_nonnulls(OLD.succeeded_at, OLD.failed_at, OLD.canceled_at) = 0
    AND num_nonnulls(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at) = 1
) EXECUTE FUNCTION gateway_credit_settle_terminal();

REVOKE EXECUTE ON FUNCTION gateway_credit_grant(text, text, bigint) FROM PUBLIC;
REVOKE EXECUTE ON FUNCTION gateway_credit_reserve(text) FROM PUBLIC;
REVOKE EXECUTE ON FUNCTION gateway_credit_guard_provider_send() FROM PUBLIC;
REVOKE EXECUTE ON FUNCTION gateway_credit_settle_terminal() FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (132, 131);
