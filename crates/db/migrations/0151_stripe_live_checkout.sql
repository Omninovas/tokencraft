-- Keep sandbox settlement and the restricted role's existing function grant.
-- Only the dedicated live Stripe processor can settle without marking test funding.
CREATE OR REPLACE FUNCTION gateway_checkout_capture(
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
    IF topup.processor = 'stripe_live' THEN
        IF p_order !~ '^cs_live_[a-zA-Z0-9_-]+$' OR p_payment !~ '^pi_[a-zA-Z0-9_-]+$'
           OR EXISTS (SELECT 1 FROM gateway_checkout_test_funding) THEN
            RAISE EXCEPTION 'Live Stripe settlement requires live evidence and a production journal';
        END IF;
    ELSE
        INSERT INTO gateway_checkout_test_funding VALUES (true) ON CONFLICT DO NOTHING;
    END IF;
    UPDATE gateway_checkout_topups
        SET payment_id = p_payment, credited_at = clock_timestamp() WHERE id = p_topup;
    PERFORM gateway_credit_grant(topup.account_id, 'checkout:' || topup.id, topup.amount_cents * 10000000);
    RETURN true;
END;
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (151, 150);
