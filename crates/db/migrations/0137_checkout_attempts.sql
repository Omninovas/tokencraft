-- Payment records live beside the credit journal. The checkout role owns the
-- integration's writes and uses narrow functions to change the wallet.
CREATE TABLE gateway_checkout_topups (
    id text PRIMARY KEY CHECK (id ~ '^[0-9a-f]{32}$'),
    account_id text NOT NULL REFERENCES accounts(id),
    intent_key text NOT NULL,
    processor text NOT NULL CHECK (processor IN ('fixture', 'square_sandbox')),
    merchant text NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents BETWEEN 1 AND 50000),
    order_id text,
    checkout_url text,
    payment_id text,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    credited_at timestamptz,
    refund_status text CHECK (refund_status IN ('pending', 'failed', 'refunded')),
    refund_id text,
    refund_requested_at timestamptz,
    refund_retry_at timestamptz,
    UNIQUE (account_id, intent_key),
    UNIQUE (processor, merchant, order_id),
    UNIQUE (processor, merchant, payment_id),
    CHECK ((credited_at IS NULL) = (payment_id IS NULL)),
    CHECK ((order_id IS NULL) = (checkout_url IS NULL))
);

CREATE INDEX gateway_checkout_topups_account_history
    ON gateway_checkout_topups (account_id, created_at DESC, id DESC);

CREATE INDEX gateway_checkout_due_refunds ON gateway_checkout_topups (processor, merchant, refund_retry_at)
    WHERE refund_status = 'pending';

CREATE TABLE gateway_checkout_events (
    processor text NOT NULL,
    merchant text NOT NULL,
    event_id text NOT NULL,
    order_id text NOT NULL,
    payment_id text NOT NULL,
    retry_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    processed_at timestamptz,
    PRIMARY KEY (processor, merchant, event_id)
);

CREATE INDEX gateway_checkout_due_events ON gateway_checkout_events (processor, merchant, retry_at)
    WHERE processed_at IS NULL;

-- This release accepts only test checkout rails. An explicit database marker
-- keeps their minted credits from traveling into a production gateway backup.
CREATE TABLE gateway_checkout_test_funding (
    singleton boolean PRIMARY KEY CHECK (singleton)
);

ALTER TABLE gateway_credit_postings DROP CONSTRAINT gateway_credit_postings_check;
ALTER TABLE gateway_credit_postings ADD CONSTRAINT gateway_credit_posting_direction CHECK (
    (request_id IS NULL AND amount_usd_nanos > 0)
    OR (request_id IS NOT NULL AND amount_usd_nanos < 0)
    OR (request_id IS NULL AND amount_usd_nanos < 0 AND source_ref LIKE 'checkout-refund:%')
);

CREATE FUNCTION gateway_checkout_capture(
    p_topup text, p_processor text, p_merchant text, p_order text, p_payment text, p_cents bigint
) RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    topup gateway_checkout_topups%ROWTYPE;
BEGIN
    SELECT * INTO STRICT topup FROM gateway_checkout_topups WHERE id = p_topup FOR UPDATE;
    IF topup.processor IS DISTINCT FROM p_processor OR topup.merchant IS DISTINCT FROM p_merchant
       OR topup.order_id IS NULL OR topup.order_id IS DISTINCT FROM p_order
       OR topup.amount_cents IS DISTINCT FROM p_cents OR p_payment IS NULL OR length(p_payment) NOT BETWEEN 1 AND 192 THEN
        RAISE EXCEPTION 'Payment evidence does not match the checkout';
    END IF;
    IF topup.credited_at IS NOT NULL THEN
        IF topup.payment_id IS DISTINCT FROM p_payment THEN
            RAISE EXCEPTION 'A different payment already funded the checkout';
        END IF;
        RETURN false;
    END IF;
    UPDATE gateway_checkout_topups
        SET payment_id = p_payment, credited_at = clock_timestamp() WHERE id = p_topup;
    INSERT INTO gateway_checkout_test_funding VALUES (true) ON CONFLICT DO NOTHING;
    PERFORM gateway_credit_grant(topup.account_id, 'checkout:' || topup.id, topup.amount_cents * 10000000);
    RETURN true;
END;
$$;

-- A refund reserves available credit before calling the processor. Retrying
-- sends the stable idempotency key again. A failed refund releases the hold.
CREATE FUNCTION gateway_checkout_hold_refund(p_topup text, p_account text)
RETURNS text LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    topup gateway_checkout_topups%ROWTYPE;
    amount bigint;
BEGIN
    SELECT * INTO STRICT topup FROM gateway_checkout_topups
        WHERE id = p_topup AND account_id = p_account FOR UPDATE;
    IF topup.credited_at IS NULL THEN
        RETURN 'unpaid';
    END IF;
    IF topup.refund_status IS NOT NULL THEN
        RETURN topup.refund_status;
    END IF;
    amount := topup.amount_cents * 10000000;
    UPDATE gateway_credit_accounts SET reserved_usd_nanos = reserved_usd_nanos + amount
        WHERE account_id = topup.account_id AND posted_usd_nanos - reserved_usd_nanos >= amount;
    IF NOT FOUND THEN
        RETURN 'insufficient';
    END IF;
    UPDATE gateway_checkout_topups
        SET refund_status = 'pending', refund_requested_at = clock_timestamp(),
            refund_retry_at = clock_timestamp() + interval '15 seconds' WHERE id = p_topup;
    RETURN 'pending';
END;
$$;

CREATE FUNCTION gateway_checkout_observe_refund(p_topup text, p_refund text, p_status text)
RETURNS void LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    topup gateway_checkout_topups%ROWTYPE;
    amount bigint;
BEGIN
    SELECT * INTO STRICT topup FROM gateway_checkout_topups WHERE id = p_topup FOR UPDATE;
    IF topup.refund_status IS NULL OR p_refund IS NULL OR length(p_refund) NOT BETWEEN 1 AND 192
       OR p_status IS NULL OR p_status NOT IN ('pending', 'refunded', 'failed')
       OR (topup.refund_id IS NOT NULL AND topup.refund_id <> p_refund) THEN
        RAISE EXCEPTION 'Refund evidence does not match an open refund';
    END IF;
    IF topup.refund_status <> 'pending' THEN
        RETURN;
    END IF;
    IF p_status <> 'pending' THEN
        amount := topup.amount_cents * 10000000;
        UPDATE gateway_credit_accounts SET
            reserved_usd_nanos = reserved_usd_nanos - amount,
            posted_usd_nanos = posted_usd_nanos - CASE WHEN p_status = 'refunded' THEN amount ELSE 0 END
            WHERE account_id = topup.account_id;
        IF p_status = 'refunded' THEN
            INSERT INTO gateway_credit_postings (account_id, source_ref, amount_usd_nanos)
                VALUES (topup.account_id, 'checkout-refund:' || topup.id, -amount);
        END IF;
    END IF;
    UPDATE gateway_checkout_topups SET refund_id = p_refund, refund_status = p_status WHERE id = p_topup;
END;
$$;

REVOKE ALL ON FUNCTION gateway_checkout_capture(text, text, text, text, text, bigint),
    gateway_checkout_hold_refund(text, text), gateway_checkout_observe_refund(text, text, text) FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (137, 137);
