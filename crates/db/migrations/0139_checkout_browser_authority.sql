-- Checkout verifies browser authority without a table grant on gateway identity data.
CREATE FUNCTION public.gateway_checkout_lock_subject(
    p_account text, p_user text, p_version integer, p_write boolean
) RETURNS text LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    version integer;
BEGIN
    SELECT session_version INTO version FROM public.users
        WHERE id = p_user AND deleted_at IS NULL FOR SHARE;
    IF version IS NULL OR version IS DISTINCT FROM p_version THEN
        RETURN 'unauthorized';
    END IF;
    IF p_write THEN
        -- Serialize purchase and refund admission with membership acceptance.
        PERFORM 1 FROM public.accounts
            WHERE id = p_account AND status = 'active' AND deleted_at IS NULL FOR NO KEY UPDATE;
    ELSE
        PERFORM 1 FROM public.accounts
            WHERE id = p_account AND status = 'active' AND deleted_at IS NULL FOR SHARE;
    END IF;
    IF NOT FOUND THEN
        RETURN 'not_found';
    END IF;
    RETURN 'authorized';
END;
$$;

CREATE FUNCTION public.gateway_checkout_lock_owner(
    p_account text, p_project text, p_user text, p_session text, p_version integer
) RETURNS text LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    subject text;
    member_role text;
    expiration timestamptz;
BEGIN
    subject := public.gateway_checkout_lock_subject(p_account, p_user, p_version, false);
    IF subject <> 'authorized' THEN
        RETURN subject;
    END IF;
    SELECT role INTO member_role FROM public.account_members
        WHERE account_id = p_account AND user_id = p_user FOR SHARE;
    IF NOT FOUND THEN
        RETURN 'not_found';
    END IF;
    SELECT expires_at INTO expiration FROM public.sessions
        WHERE id = p_session AND user_id = p_user AND revoked_at IS NULL AND impersonator_user_id IS NULL
        FOR SHARE;
    IF expiration IS NULL OR expiration <= clock_timestamp() THEN
        RETURN 'unauthorized';
    END IF;
    IF member_role <> 'owner' OR
       NOT EXISTS (SELECT 1 FROM public.gateway_projects
           WHERE id = p_project AND account_id = p_account AND is_default) OR
       EXISTS (SELECT 1 FROM public.account_members WHERE account_id = p_account AND user_id <> p_user) THEN
        RETURN 'forbidden';
    END IF;
    RETURN 'authorized';
END;
$$;

REVOKE ALL ON FUNCTION public.gateway_checkout_lock_subject(text, text, integer, boolean),
    public.gateway_checkout_lock_owner(text, text, text, text, integer) FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (139, 138);
