-- Apply as the migration owner. checkout_role is a dedicated login created by the operator.
\set ON_ERROR_STOP on
GRANT USAGE ON SCHEMA public TO :"checkout_role";
GRANT SELECT ON public.gateway_checkout_topups TO :"checkout_role";
GRANT INSERT (id, account_id, intent_key, processor, merchant, amount_cents),
      UPDATE (order_id, checkout_url, link_return_url, link_lease_until, refund_retry_at)
      ON public.gateway_checkout_topups TO :"checkout_role";
GRANT SELECT, INSERT, UPDATE (retry_at, processed_at) ON public.gateway_checkout_events TO :"checkout_role";
GRANT EXECUTE ON FUNCTION public.gateway_checkout_capture(text, text, text, text, text, bigint),
    public.gateway_checkout_hold_refund(text, text), public.gateway_checkout_observe_refund(text, text, text),
    public.gateway_checkout_lock_subject(text, text, integer, boolean),
    public.gateway_checkout_lock_owner(text, text, text, text, integer)
    TO :"checkout_role";
