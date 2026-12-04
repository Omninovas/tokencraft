"""Exercise consumer BYOK with the actual fal connector and disposable loopback services."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from hashlib import sha256
from itertools import count
import json
import os
from pathlib import Path
from secrets import token_hex
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlencode, urlsplit

from postgres_tools import postgres_bin
from smoke_cell_faults import eventually
from smoke_connector_recovery import fixture_png, wait_for_status
from smoke_provider_credentials import credential_denial_while_waiting, credential_fixture_database, hold_dispatch_boundary
from smoke_workflow_contract import ROOT, call, command, loopback_port, provision, ready, rehearse, service


IMAGE = {"model": "consumer_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "1:1"}}
CHAT = {"model": "personal_chat", "workload": {"kind": "text", "max_input_tokens": 1000, "max_output_tokens": 32}}
BYOK = {"provider": "fal", "binding": "connected", "mode": "provider_account"}
MANAGED = {**BYOK, "mode": "managed_credits"}
CHAT_BYOK = {"provider": "fixture_chat", "binding": "customer-chat", "mode": "provider_account"}
ESTIMATE = 25_000_000


def verify_consumer_credential_authority(port, peer, directory, settings, provider_key):
    sql, hold = credential_fixture_database(directory, settings)
    login = {"email": f"personal-provider-{token_hex(8)}@example.test", "password": token_hex(24)}
    user, account, _ = provision(port, **login)
    projects, _ = call(port, f"/v1/projects?account_id={account}", 200, headers=user)
    project, = (row["id"] for row in projects if row["is_default"])
    scope = urlencode({"account_id": account, "project_id": project})
    metadata = f"/v1/consumer-providers?{scope}"
    path = f"/v1/consumer-providers/connected?{scope}"
    key = {"expected_version": 0, "key": provider_key}

    def state():
        return sql("""
            SELECT (SELECT count(*) FROM gateway_provider_credentials WHERE account_id = :'account'),
                   (SELECT count(encrypted_key) FROM gateway_provider_credentials WHERE account_id = :'account'),
                   (SELECT count(*) FROM account_audit_logs WHERE account_id = :'account'
                      AND target_type = 'gateway_provider_credential')
        """, account=account)

    def login_again():
        _, headers = call(peer, "/v1/auth/login", 200, method="POST", body=login)
        return {"Cookie": headers["Set-Cookie"].split(";", 1)[0]}

    def logout(headers):
        call(peer, "/v1/auth/logout", 200, method="POST", headers=headers)

    credential_denial_while_waiting(
        sql, hold("SELECT id FROM accounts WHERE id = :'id' FOR UPDATE\n\\gset", id=account),
        "FROM accounts WHERE id = $1 FOR NO KEY UPDATE",
        lambda: call(port, path, 401, method="PUT", headers=user, body=key, timeout=12),
        lambda: logout(user), "unauthorized",
    )
    assert state() == "0|0|0"
    user = login_again()
    call(port, path, 204, method="PUT", headers=user, body=key)
    assert state() == "1|1|1"
    disconnect = {"expected_version": 1}
    credential_denial_while_waiting(
        sql, hold("SELECT version FROM gateway_provider_credentials "
                  "WHERE account_id = :'account' AND project_id = :'project' FOR UPDATE\n\\gset",
                  account=account, project=project),
        "UPDATE gateway_provider_credentials SET revoked_at",
        lambda: call(port, path, 401, method="DELETE", headers=user, body=disconnect, timeout=12),
        lambda: logout(user), "unauthorized",
    )
    assert state() == "1|1|1"
    user = login_again()
    credential_denial_while_waiting(
        sql, hold("LOCK TABLE gateway_provider_credentials IN ACCESS EXCLUSIVE MODE;"),
        "FROM gateway_provider_credentials",
        lambda: call(port, metadata, 401, headers=user, timeout=12),
        lambda: logout(user), "unauthorized",
    )
    user = login_again()
    call(peer, path, 204, method="DELETE", headers=user, body=disconnect)
    assert state() == "1|0|2"
    rows, _ = call(port, metadata, 200, headers=user)
    assert next(row for row in rows if row["binding"] == "connected")["status"] == "disconnected"
    print("PASS personal BYOK connect, disconnect, and metadata required a current owner session after database waits")


def verify_checkout_authority(port, peer, directory, settings, owner):
    sql, hold = credential_fixture_database(directory, owner)
    runtime_sql, _ = credential_fixture_database(directory, settings)
    assert runtime_sql("""
        SELECT has_function_privilege(current_user, 'gateway_checkout_lock_owner(text,text,text,text,integer)', 'EXECUTE'),
               has_function_privilege(current_user, 'gateway_checkout_lock_subject(text,text,integer,boolean)', 'EXECUTE')
    """) == "f|f"
    assert sql("""
        SELECT has_table_privilege('tokencraft_checkout', 'users', 'SELECT'),
               has_table_privilege('tokencraft_checkout', 'sessions', 'SELECT'),
               has_function_privilege('tokencraft_checkout', 'gateway_checkout_lock_owner(text,text,text,text,integer)', 'EXECUTE')
    """) == "f|f|t"

    login = {"email": f"checkout-owner-{token_hex(8)}@example.test", "password": token_hex(24)}
    _, account, _ = provision(port, **login)
    query = "?" + urlencode({"account_id": account})
    topups = "/v1/billing/topups"
    intent = {"amount_cents": 1000, "processor": "fixture"}
    key = token_hex(24)

    def login_owner():
        _, headers = call(peer, "/v1/auth/login", 200, method="POST", body=login)
        return {"Cookie": headers["Set-Cookie"].split(";", 1)[0], "Idempotency-Key": key}

    def deny(held, marker, path, method="GET", body=None):
        acting = login_owner()
        denied = credential_denial_while_waiting(
            sql, held, marker,
            lambda: call(port, path + query, 401, method=method, body=body, headers=acting, timeout=12),
            lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=acting), "unauthorized",
        )
        assert "checkout_url" not in denied and "topups" not in denied

    def state():
        return sql("""
            SELECT (SELECT count(*) FROM gateway_checkout_topups WHERE account_id = :'account'),
                   (SELECT count(payment_id) FROM gateway_checkout_topups WHERE account_id = :'account'),
                   (SELECT count(refund_status) FROM gateway_checkout_topups WHERE account_id = :'account'),
                   (SELECT count(*) FROM gateway_checkout_events e JOIN gateway_checkout_topups t ON t.order_id = e.order_id
                      WHERE t.account_id = :'account'),
                   (SELECT count(*) FROM gateway_credit_postings WHERE account_id = :'account'),
                   (SELECT coalesce(sum(reserved_usd_nanos), 0) FROM gateway_credit_accounts WHERE account_id = :'account')
        """, account=account)

    @contextmanager
    def hold_checkout_claims():
        with hold("LOCK TABLE gateway_checkout_topups, gateway_checkout_events IN SHARE MODE;"):
            def claims_waiting():
                return int(sql("""
                    SELECT count(*) FROM pg_stat_activity
                    WHERE usename = 'tokencraft_checkout' AND wait_event_type = 'Lock'
                      AND query LIKE '%FROM due WHERE%'
                      AND (query LIKE '%UPDATE gateway_checkout_topups%'
                           OR query LIKE '%UPDATE gateway_checkout_events%')
                """))

            # Run the owner check with the background pools of both replicas busy.
            eventually(
                lambda: claims_waiting() >= 4,
                "checkout claims from both replicas to wait on the held tables",
                timeout=5,
            )
            yield
            assert claims_waiting() == 4, "checkout workers exceeded their database capacity"

    deny(hold_checkout_claims(),
         "INSERT INTO gateway_checkout_topups", topups, "POST", intent)
    assert state() == "0|0|0|0|0|0"

    recorded = token_hex(16)
    sql("""
        INSERT INTO gateway_checkout_topups (id, account_id, intent_key, processor, merchant, amount_cents)
        VALUES (:'id', :'account', :'intent', 'fixture', 'tokencraft-test', 1000)
    """, id=recorded, account=account, intent=sha256(key.encode()).hexdigest())
    deny(hold("LOCK TABLE gateway_checkout_topups IN SHARE MODE;"),
         "SET link_return_url = COALESCE", topups, "POST", intent)
    assert sql("""SELECT link_lease_until IS NULL AND link_return_url IS NULL
                 FROM gateway_checkout_topups WHERE id = :'id'""", id=recorded) == "t"
    acting = login_owner()
    pending, _ = call(port, topups + query, 200, method="POST", body=intent, headers=acting)
    assert pending["id"] == recorded and pending["checkout_url"]
    path = topups + "/" + recorded
    deny(hold("LOCK TABLE gateway_checkout_topups IN ACCESS EXCLUSIVE MODE;"),
         "ORDER BY created_at DESC, id DESC LIMIT 50", topups)
    deny(hold("LOCK TABLE gateway_checkout_topups IN ACCESS EXCLUSIVE MODE;"),
         "WHERE account_id = $1 AND id = $2", path)
    deny(hold("LOCK TABLE gateway_checkout_events IN SHARE MODE;"),
         "INSERT INTO gateway_checkout_events", path + "/confirm-fixture", "POST")
    assert state() == "1|0|0|0|0|0"

    acting = login_owner()
    paid, _ = call(port, path + "/confirm-fixture" + query, 200, method="POST", headers=acting)
    assert paid["status"] == "credited" and state() == "1|1|0|1|1|0"
    deny(hold("SELECT id FROM gateway_checkout_topups WHERE id = :'id' FOR UPDATE\n\\gset", id=recorded),
         "SELECT refund_status FROM gateway_checkout_topups", path + "/refund", "POST")
    assert state() == "1|1|0|1|1|0"
    refunded, _ = call(port, path + "/refund" + query, 200, method="POST", headers=login_owner())
    assert refunded["status"] == "refunded" and state() == "1|1|1|1|2|0"

    other, _, _ = provision(port)
    identity, _ = call(port, "/v1/auth/me", 200, headers=other)
    add_member = r"""
        SELECT id FROM accounts WHERE id = :'account' FOR UPDATE
        \gset
        INSERT INTO account_members (id, account_id, user_id, role) VALUES (:'member', :'account', :'user', 'member');
    """
    acting = {**login_owner(), "Idempotency-Key": token_hex(24)}
    credential_denial_while_waiting(
        sql, hold(add_member, commit=True, account=account, user=identity["user"]["id"],
                  member="mem_0" + token_hex(13)[:25]),
        "SELECT gateway_checkout_lock_subject",
        lambda: call(port, topups + query, 403, method="POST", body=intent, headers=acting, timeout=12),
        lambda: None, "forbidden",
    )
    assert state() == "1|1|1|1|2|0"
    print("PASS busy checkout workers left room for owner rechecks, and interrupted intents recovered once")


def verify_checkout_link_claim(port, peer, directory, owner):
    sql, hold = credential_fixture_database(directory, owner)
    headers, account, _ = provision(port)
    path = "/v1/billing/topups?" + urlencode({"account_id": account})
    intent = {"amount_cents": 1000, "processor": "fixture"}
    headers["Idempotency-Key"] = token_hex(24)
    sql("""
        CREATE FUNCTION checkout_fixture_delay_link() RETURNS trigger
        LANGUAGE plpgsql AS $$
        BEGIN
            PERFORM pg_advisory_xact_lock(8174021);
            RETURN NEW;
        END
        $$;
        CREATE TRIGGER checkout_fixture_delay_link BEFORE UPDATE OF checkout_url
        ON gateway_checkout_topups FOR EACH ROW EXECUTE FUNCTION checkout_fixture_delay_link()
    """)
    storing = """SELECT pid FROM pg_stat_activity
        WHERE usename = 'tokencraft_checkout' AND wait_event = 'advisory'
          AND query LIKE 'UPDATE gateway_checkout_topups%SET order_id = %'"""
    try:
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with hold("SELECT pg_advisory_xact_lock(8174021) AS barrier\n\\gset"):
                first = tasks.submit(call, port, path, 500, headers=headers, body=intent,
                                     method="POST", timeout=15)
                eventually(lambda: sql(storing), "the first replica to wait before saving the link", timeout=5)
                retry, _ = call(peer, path, 503, headers=headers, body=intent, method="POST", timeout=3)
                assert retry["error"]["code"] == "service_unavailable" and "checkout_url" not in retry
                call(peer, path, 409, headers=headers, body={**intent, "amount_cents": 2500}, method="POST")
                assert sql(f"SELECT pg_cancel_backend(pid) FROM ({storing}) waiting") == "t"
                assert first.result(timeout=5)[0]["error"]["code"] == "internal_error"
    finally:
        sql("""DROP TRIGGER checkout_fixture_delay_link ON gateway_checkout_topups;
               DROP FUNCTION checkout_fixture_delay_link()""")

    id, original_url, reserved = sql("""
        SELECT id, link_return_url, order_id IS NULL AND link_lease_until > clock_timestamp()
        FROM gateway_checkout_topups WHERE account_id = :'account'
    """, account=account).split("|")
    assert reserved == "t" and urlsplit(original_url).port != peer
    sql("UPDATE gateway_checkout_topups SET link_lease_until = clock_timestamp() WHERE id = :'id'", id=id)
    recovered, _ = call(peer, path, 200, headers=headers, body=intent, method="POST")
    assert recovered["id"] == id and recovered["checkout_url"] == original_url + "&fixture_checkout=true"
    assert call(port, path, 200, headers=headers, body=intent, method="POST")[0] == recovered
    assert sql("""SELECT count(*), count(*) FILTER (WHERE order_id = id AND link_lease_until IS NULL)
                FROM gateway_checkout_topups WHERE account_id = :'account'""", account=account) == "1|1"
    print("PASS checkout link creation had one claimant and recovered the original attempt and return URL across replicas")


def new_fixture_topup(port):
    headers, account, _ = provision(port)
    scope = "?" + urlencode({"account_id": account})
    topup, _ = call(port, "/v1/billing/topups" + scope, 200, method="POST",
                    headers={**headers, "Idempotency-Key": "fixture-topup"},
                    body={"amount_cents": 1000, "processor": "fixture"})
    return account, topup["id"], headers, scope


def enqueue_fixture_payment(sql, id):
    sql("""
        INSERT INTO gateway_checkout_events (processor, merchant, event_id, order_id, payment_id)
        VALUES ('fixture', 'tokencraft-test', :'id', :'id', 'fixture-' || :'id')
    """, id=id)


def reserve_fixture_refund(port, sql):
    account, id, headers, scope = new_fixture_topup(port)
    path = f"/v1/billing/topups/{id}"
    credited, _ = call(port, path + "/confirm-fixture" + scope, 200, method="POST", headers=headers)
    assert credited["status"] == "credited"
    assert sql("""
        BEGIN;
        SELECT gateway_checkout_hold_refund(:'id', :'account');
        UPDATE gateway_checkout_topups SET refund_retry_at = clock_timestamp() + interval '1 hour'
        WHERE id = :'id';
        COMMIT
    """, id=id, account=account) == "pending"
    return account, id, path, scope, headers


def verify_checkout_inbox(port, directory, owner):
    sql, hold = credential_fixture_database(directory, owner)

    def state(id):
        return sql("""
            SELECT e.processed_at IS NOT NULL, e.processed_at IS NULL AND e.retry_at > clock_timestamp(),
                   (SELECT count(*) FROM gateway_credit_postings WHERE source_ref = 'checkout:' || :'id')
            FROM gateway_checkout_events e WHERE e.event_id = :'id'
        """, id=id)

    def reconcile(id):
        sql("UPDATE gateway_checkout_events SET retry_at = clock_timestamp() WHERE event_id = :'id'", id=id)
        eventually(lambda: state(id) == "t|f|1", "a replica to recover the event", timeout=5)

    blocked_account, blocked, _, _ = new_fixture_topup(port)
    _, other, _, _ = new_fixture_topup(port)
    _, superseded, _, _ = new_fixture_topup(port)
    sql("INSERT INTO gateway_credit_accounts (account_id) VALUES (:'account') ON CONFLICT DO NOTHING",
        account=blocked_account)
    capture_waits = """SELECT pid FROM pg_stat_activity
        WHERE usename = 'tokencraft_checkout' AND wait_event_type = 'Lock'
          AND query LIKE 'SELECT gateway_checkout_capture(%'"""
    with hold("SELECT account_id FROM gateway_credit_accounts WHERE account_id = :'account' FOR UPDATE\n\\gset",
              account=blocked_account):
        enqueue_fixture_payment(sql, blocked)
        eventually(lambda: sql(capture_waits), "checkout capture to wait on the locked wallet", timeout=5)
        enqueue_fixture_payment(sql, other)
        eventually(lambda: state(other) == "t|f|1", "another replica to process the next event", timeout=5)
        assert state(blocked) == "f|t|0"
        assert sql(f"SELECT pg_cancel_backend(pid) FROM ({capture_waits}) waiting") == "t"
        eventually(lambda: not sql(capture_waits), "interrupted capture to release its database transaction", timeout=5)
        assert state(blocked) == "f|t|0"

    # Advance the disposable database's retry schedule instead of sleeping for the lease.
    reconcile(blocked)
    assert state(other) == "t|f|1"

    sql("""
        CREATE FUNCTION checkout_fixture_delay_ack() RETURNS trigger
        LANGUAGE plpgsql AS $$
        BEGIN
            PERFORM pg_advisory_xact_lock(8174022);
            RETURN NULL;
        END
        $$;
        CREATE TRIGGER checkout_fixture_delay_ack BEFORE UPDATE OF processed_at
        ON gateway_checkout_events FOR EACH STATEMENT EXECUTE FUNCTION checkout_fixture_delay_ack()
    """)
    try:
        with hold("SELECT pg_advisory_xact_lock(8174022) AS barrier\n\\gset"):
            enqueue_fixture_payment(sql, superseded)
            finish_waits = """SELECT pid FROM pg_stat_activity
                WHERE usename = 'tokencraft_checkout' AND wait_event = 'advisory'
                  AND query LIKE 'UPDATE gateway_checkout_events SET%'"""
            eventually(lambda: sql(finish_waits), "settlement to wait before acknowledging the event", timeout=5)
            finishing = int(sql(finish_waits))
            sql("""UPDATE gateway_checkout_events SET retry_at = clock_timestamp() + interval '1 hour'
                   WHERE event_id = :'id'""", id=superseded)
        eventually(lambda: sql("SELECT xact_start IS NULL FROM pg_stat_activity WHERE pid = :pid",
                                pid=finishing) == "t", "the superseded claim to finish", timeout=5)
    finally:
        sql("""DROP TRIGGER checkout_fixture_delay_ack ON gateway_checkout_events;
               DROP FUNCTION checkout_fixture_delay_ack()""")
    assert state(superseded) == "f|t|0"
    reconcile(superseded)
    print("PASS checkout replicas skipped claimed events, rejected stale claims, and recovered interrupted postings exactly once")


def verify_checkout_refund_claim(port, peer, directory, owner):
    sql, hold = credential_fixture_database(directory, owner)

    def state(id):
        return sql("""
            SELECT t.refund_status, w.reserved_usd_nanos, w.posted_usd_nanos,
                   (SELECT count(*) FROM gateway_credit_postings p WHERE p.source_ref = 'checkout-refund:' || t.id)
            FROM gateway_checkout_topups t JOIN gateway_credit_accounts w USING (account_id)
            WHERE t.id = :'id'
        """, id=id)

    def make_due(id):
        sql("UPDATE gateway_checkout_topups SET refund_retry_at = clock_timestamp() WHERE id = :'id'", id=id)

    account, blocked, path, scope, headers = reserve_fixture_refund(port, sql)
    _, other, _, _, _ = reserve_fixture_refund(port, sql)
    pending, refunded = "pending|10000000000|10000000000|0", "refunded|0|0|1"
    settlement_waits = """SELECT pid FROM pg_stat_activity
        WHERE usename = 'tokencraft_checkout' AND wait_event_type = 'Lock'
          AND query LIKE 'SELECT gateway_checkout_observe_refund(%'"""
    with hold("SELECT account_id FROM gateway_credit_accounts WHERE account_id = :'account' FOR UPDATE\n\\gset",
              account=account):
        make_due(blocked)
        eventually(lambda: sql(settlement_waits), "refund processor to wait on the locked wallet", timeout=5)
        status, _ = call(peer, path + scope, 200, headers=headers, timeout=3)
        assert status["status"] == "refund_pending"
        duplicate, _ = call(port, path + "/refund" + scope, 200, method="POST", headers=headers, timeout=3)
        assert duplicate["status"] == "refund_pending"
        make_due(other)
        eventually(lambda: state(other) == refunded, "another replica to finish the next refund", timeout=5)
        assert state(blocked) == pending
        assert sql(f"SELECT pg_cancel_backend(pid) FROM ({settlement_waits}) waiting") == "t"
        eventually(lambda: not sql(settlement_waits), "interrupted refund settlement to release its transaction", timeout=5)
        assert state(blocked) == pending

    make_due(blocked)
    eventually(lambda: state(blocked) == refunded, "a replica to recover the interrupted refund", timeout=5)
    assert state(other) == refunded
    print("PASS browser and worker shared the refund claim; interrupted settlement preserved one hold until recovery")


def verify_checkout_lifecycle(port, api, directory, owner, restart):
    sql, hold = credential_fixture_database(directory, owner)

    def payment_state(id):
        return sql("""
            SELECT e.processed_at IS NOT NULL, e.processed_at IS NULL AND e.retry_at > clock_timestamp(),
                   (SELECT count(*) FROM gateway_credit_postings WHERE source_ref = 'checkout:' || :'id')
            FROM gateway_checkout_events e WHERE e.event_id = :'id'
        """, id=id)

    def is_ready():
        return call(port, "/ready", (200, 503))[0]["ready"]

    def reconnect_runtime():
        sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = 'tokencraft_runtime'")

    _, paused, _, _ = new_fixture_topup(port)
    sql("ALTER ROLE tokencraft_runtime SET default_transaction_read_only = on")
    try:
        reconnect_runtime()
        eventually(lambda: not is_ready(), "checkout API to withdraw readiness", timeout=12)
        enqueue_fixture_payment(sql, paused)
        sleep(2.4)  # Observe at least one checkout tick with the runtime role read-only.
        paused_state = payment_state(paused)
        assert paused_state == "f|f|0", f"Checkout claimed work before readiness recovered: {paused_state}"
    finally:
        sql("ALTER ROLE tokencraft_runtime RESET default_transaction_read_only")
        reconnect_runtime()
    eventually(is_ready, "checkout API to observe a writable database", timeout=12)
    eventually(lambda: payment_state(paused) == "t|f|1", "checkout to resume the queued payment", timeout=5)
    print("PASS checkout left payment events queued while the API lost database readiness and resumed them on recovery")

    account, blocked, _, _ = new_fixture_topup(port)
    _, refund, _, _, _ = reserve_fixture_refund(port, sql)
    _, deferred, _, _ = new_fixture_topup(port)
    sql("INSERT INTO gateway_credit_accounts (account_id) VALUES (:'account') ON CONFLICT DO NOTHING", account=account)

    def listener_closed():
        try:
            call(port, "/ready", (200, 503), timeout=0.3)
        except ConnectionRefusedError:
            return True
        except OSError:
            return False
        return False

    with hold("SELECT account_id FROM gateway_credit_accounts WHERE account_id = :'account' FOR UPDATE\n\\gset",
              account=account):
        enqueue_fixture_payment(sql, blocked)
        capture_waits = """SELECT pid FROM pg_stat_activity
            WHERE usename = 'tokencraft_checkout' AND wait_event_type = 'Lock'
              AND query LIKE 'SELECT gateway_checkout_capture(%'"""
        eventually(lambda: sql(capture_waits), "payment settlement to wait on the locked wallet", timeout=5)
        sql("UPDATE gateway_checkout_topups SET refund_retry_at = clock_timestamp() WHERE id = :'id'", id=refund)
        eventually(lambda: sql("SELECT refund_status FROM gateway_checkout_topups WHERE id = :'id'",
                               id=refund) == "refunded", "the same replica to settle an independent refund", timeout=5)
        assert payment_state(blocked) == "f|t|0"

        api.terminate()
        eventually(listener_closed, "checkout API to close its listener", timeout=3)
        sleep(0.25)
        assert api.poll() is None, "checkout API exited before recording the claimed payment"
        enqueue_fixture_payment(sql, deferred)

    assert api.wait(timeout=8) == 0
    assert payment_state(blocked) == "t|f|1"
    assert payment_state(deferred) == "f|f|0"
    restart()
    eventually(lambda: payment_state(deferred) == "t|f|1", "the next gateway to settle the deferred payment", timeout=5)
    print("PASS one checkout replica settled an independent refund, drained its claimed payment, and left new work for restart")


def verify(gateway, directory, settings, session, account, named_project, *, owner, console=None, checkout=False):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    addresses = directory / "consumer-addresses.json"
    image = fixture_png((40, 100, 200), 1024, 1024)
    (directory / "fixture.png").write_bytes(image)
    credentials = {name: token_hex(24) for name in (
        "FIXTURE_CUSTOMER_KEY", "FIXTURE_ROTATED_KEY", "FIXTURE_MANAGED_KEY",
    )}
    invalid_key = token_hex(24)
    tokens = {f"TOKENCRAFT_CONNECTOR_TOKEN_{mode.upper()}": token_hex(32) for mode in ("connected", "managed")}
    tokens["TOKENCRAFT_LOCAL_CHAT_KEY_FIXTURE"] = token_hex(32)
    provider_env = {key: settings[key] for key in ("PATH", "LANG")} | credentials | tokens

    def write_json(filename, value):
        path = directory / filename
        path.write_text(json.dumps(value))
        return str(path)

    def sql(query, config=settings):
        return command(postgres_bin() / "psql", "-XAtwq", "-v", "ON_ERROR_STOP=1",
                       config["DATABASE_URL"], "-c", query, cwd=directory, env={"PATH": settings["PATH"]})

    def pause_managed(paused):
        sql(f"UPDATE gateway_credit_admission_control SET paused = {str(paused).lower()} WHERE singleton", owner)

    def grant(account, source, amount=ESTIMATE):
        return sql(f"SELECT gateway_credit_grant('{account}', 'fixture:{source}', {amount})", owner)

    with ExitStack() as stack:
        stack.enter_context(service("consumer-provider", ["node", ROOT / "scripts/consumer_byok_fixture.mjs"],
                                    directory, provider_env, addresses.is_file))
        sites = json.loads(addresses.read_bytes())
        supplier = urlsplit(sites["supplier"]).port
        offers = [{
            "id": f"fal_{mode}", "provider": "fal", "model": IMAGE["model"], "adapter": "connector_queue",
            "local_binding": mode, "upstream_model": "fal-ai/flux/dev",
            "pricing": {"kind": "image", "usd_nanos_per_image": ESTIMATE, "aspect_ratios": ["1:1"]},
            "data_handling": {"processing_regions": ["us-east-1"], "retention_seconds": 3600},
        } for mode in ("connected", "managed")]
        offers.append({
            "id": "chat_byok", "provider": CHAT_BYOK["provider"], "model": CHAT["model"],
            "adapter": "openai_compatible_chat", "local_binding": CHAT_BYOK["binding"], "upstream_model": "fixture-chat",
            "pricing": {"kind": "text", "usd_nanos_per_1000_input_tokens": 1000000,
                        "usd_nanos_per_1000_output_tokens": 2000000},
        })
        bindings = [{
            "name": mode, "revision": "consumer-fixture", "origin": sites[mode] + "/",
            "tenant_keys": mode == "connected", "token_env": f"TOKENCRAFT_CONNECTOR_TOKEN_{mode.upper()}",
        } for mode in ("connected", "managed")]
        bindings[0]["consumer_byok"] = {
            "name": "fal", "key_help_url": "https://fal.ai/dashboard/keys",
            "managed_offers": {"fal_connected": "fal_managed"},
        }
        env = dict(settings, **tokens, TOKENCRAFT_PROVIDER_CREDENTIAL_KEY=token_hex(32),
                   TOKENCRAFT_ENABLE_MANAGED_CREDITS="true",
                   TOKENCRAFT_CORE_CATALOG=write_json("consumer-catalog.json", {"version": 1, "offers": offers}),
                   TOKENCRAFT_CONNECTORS=write_json("consumer-bindings.json", {"version": 1, "bindings": bindings}),
                   TOKENCRAFT_LOCAL_CHAT_BINDINGS=write_json("consumer-chat-bindings.json", {"version": 1, "bindings": [{
                       "name": CHAT_BYOK["binding"], "revision": "chat-fixture", "tenant_keys": True,
                       "endpoint": sites["supplier"] + "/v1/chat/completions", "key_env": "TOKENCRAFT_LOCAL_CHAT_KEY_FIXTURE",
                       "consumer_byok": {"name": "Fixture chat", "key_help_url": "https://example.com/keys"},
                   }]}))
        if checkout:
            from billing_ingress import check_browser, ingress
            from urllib.parse import urlunsplit
            db = urlsplit(owner["DATABASE_URL"])
            checkout_password = token_hex(24)
            sql(f"CREATE ROLE tokencraft_checkout LOGIN PASSWORD '{checkout_password}'", owner)
            command(postgres_bin() / "psql", "-Xqw", "-v", "checkout_role=tokencraft_checkout",
                    owner["DATABASE_URL"], "-f", ROOT / "deploy/postgres/grant-checkout.sql",
                    cwd=directory, env={"PATH": settings["PATH"]})
            env.update(
                       TOKENCRAFT_CHECKOUT_PROCESSOR="fixture,stripe_test,square_sandbox,paypal_sandbox",
                       TOKENCRAFT_STRIPE_TEST_KEY="sk_test_fixture",
                       TOKENCRAFT_STRIPE_ACCOUNT_ID="acct_fixture",
                       TOKENCRAFT_STRIPE_WEBHOOK_SECRET="whsec_fixture",
                       TOKENCRAFT_SQUARE_SANDBOX_TOKEN="fixture",
                       TOKENCRAFT_SQUARE_LOCATION_ID="fixture",
                       TOKENCRAFT_SQUARE_MERCHANT_ID="fixture",
                       TOKENCRAFT_SQUARE_WEBHOOK_URL="https://fixture.example/v1/billing/webhooks/square",
                       TOKENCRAFT_SQUARE_WEBHOOK_KEY="fixture",
                       TOKENCRAFT_PAYPAL_SANDBOX_CLIENT_ID="fixture",
                       TOKENCRAFT_PAYPAL_SANDBOX_CLIENT_SECRET="fixture",
                       TOKENCRAFT_PAYPAL_MERCHANT_ID="fixture",
                       TOKENCRAFT_PAYPAL_WEBHOOK_ID="fixture",
                       TOKENCRAFT_CHECKOUT_DATABASE_URL=urlunsplit(
                           db._replace(netloc=f"tokencraft_checkout:{checkout_password}@{db.hostname}:{db.port}")))
            if console:
                env["APP_BASE_URL"] = stack.enter_context(ingress(port, console))
        apis = stack.enter_context(ExitStack())
        workers = stack.enter_context(ExitStack())
        api_runs, worker_runs = count(1), count(1)

        def start_api(*, paused=False, features_disabled=False, managed_enabled=True, expose_personal=True,
                      checkout_paused=False):
            config = dict(env, TOKENCRAFT_PAUSE_CONSUMER_BYOK=str(paused).lower(),
                          TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS=str(features_disabled).lower(),
                          TOKENCRAFT_ENABLE_MANAGED_CREDITS=str(managed_enabled).lower(),
                          TOKENCRAFT_PAUSE_NEW_CHECKOUTS=str(checkout_paused).lower())
            if not expose_personal:
                for field in ("TOKENCRAFT_CONNECTORS", "TOKENCRAFT_LOCAL_CHAT_BINDINGS"):
                    package = json.loads(Path(config[field]).read_bytes())
                    for binding in package["bindings"]:
                        binding.pop("consumer_byok", None)
                    config[field] = write_json(field.lower() + ".json", package)
            return apis.enter_context(service(f"consumer-api-{next(api_runs)}", [gateway], directory, config, lambda: ready(port)))

        def start_worker():
            config = dict(env, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
            workers.enter_context(service(f"consumer-worker-{next(worker_runs)}", [gateway], directory, config, lambda: ready(worker_port)))

        start_api(expose_personal=False, managed_enabled=False)
        assert call(port, f"/v1/consumer-providers?account_id={account}", 200, headers=session)[0] == []
        apis.close()
        print("PASS deployed connector types do not expose personal BYOK until their bindings opt in")
        api = start_api()
        peer = loopback_port()
        peer_env = dict(env, API_GATEWAY_PORT=str(peer), APP_BASE_URL=f"http://localhost:{peer}")
        with service("consumer-credential-peer", [gateway], directory, peer_env, lambda: ready(peer)):
            verify_consumer_credential_authority(port, peer, directory, settings, credentials["FIXTURE_CUSTOMER_KEY"])
            if checkout:
                verify_checkout_authority(port, peer, directory, settings, owner)
                verify_checkout_link_claim(port, peer, directory, owner)
                verify_checkout_inbox(port, directory, owner)
                verify_checkout_refund_claim(port, peer, directory, owner)
        if checkout:
            def restart_after_drain():
                apis.close()
                start_api()

            verify_checkout_lifecycle(port, api, directory, owner, restart_after_drain)
        start_worker()
        projects, _ = call(port, f"/v1/projects?account_id={account}", 200, headers=session)
        project, = (row["id"] for row in projects if row["is_default"])
        scope = urlencode({"account_id": account, "project_id": project})
        status_path = lambda receipt, path="": f"/v1/model-requests/{receipt['id']}{path}?{scope}"
        key_path = f"/v1/consumer-providers/connected?{scope}"
        sql(f"INSERT INTO account_balances(account_id,balance_micros,updated_at) VALUES ('{account}', 0, now()) ON CONFLICT DO NOTHING")

        def balance():
            return sql(f"""SELECT balance_micros,
                (SELECT count(*) FROM ledger_entries WHERE account_id = '{account}'),
                (SELECT count(*) FROM billing_events WHERE account_id = '{account}')
                FROM account_balances WHERE account_id = '{account}'""")

        def wallet(receipt=None, *, expected=200, caller=None, query=None):
            target = "/v1/consumer-credits?" + (scope if query is None else query)
            if receipt:
                target += f"&request_id={receipt['id']}"
            data, headers = call(port, target, expected, headers=session if caller is None else caller)
            assert headers["Cache-Control"] == "private, no-store"
            return data

        def journal():
            return sql(f"""SELECT
                coalesce((SELECT posted_usd_nanos FROM gateway_credit_accounts WHERE account_id = '{account}'), 0),
                coalesce((SELECT reserved_usd_nanos FROM gateway_credit_accounts WHERE account_id = '{account}'), 0),
                (SELECT count(*) FROM gateway_credit_holds WHERE account_id = '{account}'),
                (SELECT count(*) FROM gateway_credit_postings WHERE account_id = '{account}'),
                (SELECT count(*) FROM gateway_credit_accounts WHERE account_id = '{account}')""")

        def assert_wallet(posted, reserved, *, paused=False, receipt=None, charge=None):
            assert wallet(receipt) == {
                "currency": "USD", "posted_usd_nanos": str(posted), "reserved_usd_nanos": str(reserved),
                "available_usd_nanos": str(posted - reserved), "admissions_paused": paused, "request": charge,
            }

        def connection(binding="connected"):
            servers, headers = call(port, f"/v1/consumer-providers?{scope}", 200, headers=session)
            assert headers["Cache-Control"] == "private, no-store"
            assert {item["binding"] for item in servers} == {"connected", CHAT_BYOK["binding"]}
            result, = (item for item in servers if item["binding"] == binding)
            assert result["models"] == [IMAGE["model"] if binding == "connected" else CHAT["model"]]
            return result

        def save(version, key, expected=204):
            return call(port, key_path, expected, method="PUT", headers=session, body={"expected_version": version, "key": key})

        def quote(funding=BYOK, expected=200, workload=IMAGE):
            return call(port, f"/v1/provider-runs/quote?{scope}", expected, method="POST",
                        headers=session, body={"input": workload, "funding": funding})[0]

        def intent(quoted, prompt, funding=BYOK):
            return {"quote_id": quoted["id"], "input": quoted["input"], "funding": funding, "prompt": prompt}

        def submit(body, key, expected=202, headers=None):
            return call(port, f"/v1/provider-runs?{scope}", expected, method="POST",
                        headers={**(session if headers is None else headers), "Idempotency-Key": key}, body=body)[0]

        def stats():
            return call(supplier, "/stats", 200)[0]

        assert connection()["status"] == "disconnected"
        quote(expected=409)
        call(port, f"/v1/quotes/scoped?{scope}&pinned_offer_id=fal_connected", 404,
             method="POST", headers=session, body=IMAGE)
        other_user, other_account, _ = provision(port)
        call(port, f"/v1/consumer-providers?{scope}", 404, headers=other_user)
        call(port, key_path, 404, headers=other_user, method="PUT",
             body={"expected_version": 0, "key": credentials["FIXTURE_CUSTOMER_KEY"]})
        named = urlencode({"account_id": account, "project_id": named_project})
        call(port, f"/v1/provider-runs/quote?{named}", 403, headers=session, method="POST",
             body={"input": IMAGE, "funding": BYOK})
        assert stats()["submissions"] == []
        assert_wallet(0, 0, paused=True)
        assert journal() == "0|0|0|0|0"
        assert sql("""SELECT has_function_privilege(current_user, 'gateway_credit_grant(text,text,bigint)', 'EXECUTE'),
            has_table_privilege(current_user, 'gateway_credit_postings', 'INSERT'),
            has_table_privilege(current_user, 'gateway_credit_accounts', 'UPDATE'),
            has_table_privilege(current_user, 'gateway_credit_admission_control', 'UPDATE')""") == "f|f|f|f"
        managed_paused = submit(intent(quote(MANAGED), "Paused before activation", MANAGED), "managed-initial-pause", 409)
        assert managed_paused["error"]["code"] == "managed_credits_paused"
        assert stats()["submissions"] == []
        pause_managed(False)
        if console:
            browser_env = provider_env | {
                "FIXTURE_CONSOLE_DIST": str(console), "FIXTURE_GATEWAY_PORT": str(port),
                "FIXTURE_SUPPLIER_PORT": str(supplier), "FIXTURE_ACCOUNT": account,
                "FIXTURE_PROJECT": project, "FIXTURE_SESSION": session["Cookie"],
            }
            browser_env.update({name: os.environ[name] for name in ("PLAYWRIGHT_MODULE", "CHROMIUM_PATH") if name in os.environ})
            subprocess.run(["node", ROOT / "scripts/browser_consumer_byok.mjs"], env=browser_env,
                           cwd=directory, check=True, timeout=180)
            assert balance() == "0|0|0"
            assert journal() == "0|0|0|0|0"
            assert [row["account"] for row in stats()["submissions"]] == ["customer", "customer"]
            usage, _ = call(port, f"/v1/usage?{scope}", 200, headers=session)
            assert usage["totals"]["estimated_usd_nanos"] == str(2 * ESTIMATE)
            print("PASS the zero-balance browser account recovered both receipts with no wallet, hold, or posting")
            assert grant(account, "browser") == "t"
            subprocess.run(["node", ROOT / "scripts/browser_consumer_byok.mjs"],
                           env=dict(browser_env, FIXTURE_MANAGED_BROWSER="true"),
                           cwd=directory, check=True, timeout=180)
            assert journal() == "0|0|1|2|1"
            assert [row["account"] for row in stats()["submissions"]] == ["customer", "customer", "managed"]
            # Start the API assertions with a fresh account so browser usage and versions are independent.
            session, account, named_project = provision(port)
            projects, _ = call(port, f"/v1/projects?account_id={account}", 200, headers=session)
            project, = (row["id"] for row in projects if row["is_default"])
            scope = urlencode({"account_id": account, "project_id": project})
            key_path = f"/v1/consumer-providers/connected?{scope}"
            sql(f"INSERT INTO account_balances(account_id,balance_micros,updated_at) VALUES ('{account}', 0, now()) ON CONFLICT DO NOTHING")
        browser_managed = [row for row in stats()["submissions"] if row["account"] == "managed"]
        assert grant(account, "api") == "t"
        assert grant(account, "api") == "f"
        for target, amount in ((other_account, ESTIMATE), (account, 2 * ESTIMATE)):
            try:
                grant(target, "api", amount)
            except RuntimeError as error:
                assert "Credit grant reference already has a different account or amount" in str(error)
            else:
                raise AssertionError("Mismatched credit grant replay succeeded")
        assert journal() == f"{ESTIMATE}|0|0|1|1"
        assert connection(CHAT_BYOK["binding"])["managed_models"] == []
        quote(CHAT_BYOK, 409, CHAT)
        call(port, f"/v1/consumer-providers/{CHAT_BYOK['binding']}?{scope}", 204, method="PUT",
             headers=session, body={"expected_version": 0, "key": credentials["FIXTURE_ROTATED_KEY"]})
        chat = quote(CHAT_BYOK, workload=CHAT)
        assert chat["funding"]["binding"] == CHAT_BYOK["binding"]
        chat_receipt = submit(intent(chat, "Chat without a hosted offer", CHAT_BYOK), "byok-chat")
        wait_for_status(port, chat_receipt, session, "succeeded", 18)
        result, _ = call(port, status_path(chat_receipt, "/result"), 200, headers=session)
        assert "Provider-funded text fixture" in json.dumps(result)
        assert stats()["chats"] == [{"account": "rotated", "prompt": "Chat without a hosted offer"}]
        assert connection(CHAT_BYOK["binding"])["status"] == "verified"
        assert_wallet(ESTIMATE, 0, receipt=chat_receipt)
        assert journal() == f"{ESTIMATE}|0|0|1|1"
        print("PASS a deployed chat binding with no hosted pair accepted a personal API key and ran with zero wallet activity")
        save(0, credentials["FIXTURE_CUSTOMER_KEY"])
        assert connection()["status"] == "saved"
        quote1 = quote()
        assert quote1["funding"]["tokencraft_credits_spent"] == 0
        assert "managed_wallet_estimate_usd_nanos" not in quote1["funding"]
        assert quote1["candidates"][0]["estimated_usd_nanos"] == ESTIMATE
        prepared = intent(quote1, "Recover a lost receipt")
        wrong_mode = {**prepared, "funding": MANAGED}
        submit(wrong_mode, "consumer-tampered-mode", 409)
        bad_id = quote1["id"][:-1] + ("A" if quote1["id"][-1] != "A" else "B")
        submit({**prepared, "quote_id": bad_id}, "consumer-tampered-id", 409)
        submit(prepared, "consumer-wrong-session", 404, headers=other_user)
        submit(prepared, "consumer-no-session", 401, headers={})

        receipt = submit(prepared, "consumer-lost-receipt")
        assert wait_for_status(port, receipt, session, "succeeded", 18)["funding"] == quote1["funding"]
        result, _ = call(port, status_path(receipt, "/result"), 200, headers=session)
        output, = result["result"]["images"]
        assert call(port, f"{output['url']}?{scope}", 200, headers=session)[0] == image
        assert connection()["status"] == "verified"
        assert [row for row in stats()["submissions"] if row["prompt"] == prepared["prompt"]] == [
            {"account": "customer", "prompt": prepared["prompt"]},
        ]
        assert balance() == "0|0|0"
        assert_wallet(ESTIMATE, 0, receipt=receipt)
        assert journal() == f"{ESTIMATE}|0|0|1|1"
        usage, _ = call(port, f"/v1/usage?{scope}", 200, headers=session)
        assert usage["totals"]["estimated_usd_nanos"] == str(ESTIMATE + chat["candidates"][0]["estimated_usd_nanos"])
        trace, _ = call(port, f"/v1/requests/{receipt['id']}/trace?{scope}", 200, headers=session)
        assert trace["evidence"]["routing"]["admitted_offer_id"] == "fal_connected"
        settlement_path = f"/v1/projects/{project}/requests/{receipt['id']}/settlements?account_id={account}"
        settlement, _ = call(port, settlement_path, 200, headers=session)
        assert not settlement["eligible"] and settlement["entries"] == []
        call(port, settlement_path, 409, method="POST", headers={**session, "Idempotency-Key": "consumer-no-settle"},
             body={"expected_revision": 0, "amount_usd_nanos": str(ESTIMATE), "evidence_ref": "synthetic"})
        print("PASS BYOK used the customer's key, metered supplier usage, returned a PNG, and left the funded wallet untouched")

        call(supplier, "/pause-poll", 200)
        in_flight = submit(intent(quote(), "Rotate during poll"), "consumer-in-flight")
        deadline = monotonic() + 12
        while not any(row["prompt"] == "Rotate during poll" for row in stats()["polls"]):
            assert monotonic() < deadline, "worker did not poll the staged fixture"
            sleep(0.1)
        stale = quote()
        save(1, credentials["FIXTURE_ROTATED_KEY"])
        assert connection()["status"] == "saved"
        submit(intent(stale, "Stale key quote"), "consumer-stale-key", 409)
        apis.close()
        workers.close()
        start_api()
        start_worker()
        assert submit(prepared, "consumer-lost-receipt", 200) == receipt
        call(supplier, "/resume-poll", 200)
        wait_for_status(port, in_flight, session, "succeeded", 20)
        assert {row["account"] for row in stats()["polls"] if row["prompt"] == "Rotate during poll"} == {"customer"}
        assert [row for row in stats()["submissions"] if row["prompt"] == prepared["prompt"]] == [
            {"account": "customer", "prompt": prepared["prompt"]},
        ]
        print("PASS rotation, stale quotes, API/worker restart, and one upstream submission after receipt replay")

        save(2, invalid_key)
        bad = submit(intent(quote(), "Rejected fixture"), "consumer-rejected")
        rejected = wait_for_status(port, bad, session, "failed", 16)
        assert rejected["funding"]["mode"] == "provider_account"
        assert rejected["upstream"]["error_code"] == "connector_rejected"
        assert [row for row in stats()["submissions"] if row["account"] == "managed"] == browser_managed
        save(3, credentials["FIXTURE_ROTATED_KEY"])
        ambiguous = submit(intent(quote(), "Ambiguous fixture"), "consumer-ambiguous")
        wait_for_status(port, ambiguous, session, "awaiting_reconciliation", 18)
        assert [row["account"] for row in stats()["submissions"] if row["prompt"] == "Ambiguous fixture"] == ["rotated"]
        call(supplier, "/pause-poll", 200)
        revoked = submit(intent(quote(), "Hold for disconnect"), "consumer-in-flight-revoke")
        deadline = monotonic() + 12
        while not any(row["prompt"] == "Hold for disconnect" for row in stats()["polls"]):
            assert monotonic() < deadline, "worker did not poll the job before disconnection"
            sleep(0.1)
        saved_quote = quote()
        throttled = submit(intent(saved_quote, "Throttled fixture"), "consumer-throttled")
        failed = wait_for_status(port, throttled, session, "failed", 18)
        assert failed["upstream"]["error_code"] == "provider_rate_limited"
        assert all(row["account"] == "rotated" for row in stats()["submissions"] if row["prompt"] == "Throttled fixture")
        apis.close()
        start_api(paused=True)
        assert not connection()["can_connect"]
        quote(expected=409)
        save(4, credentials["FIXTURE_CUSTOMER_KEY"], 409)
        submit(intent(saved_quote, "Blocked while paused"), "consumer-pause-new", 409)
        assert submit(prepared, "consumer-lost-receipt", 200) == receipt

        apis.close()
        start_api(features_disabled=True)
        assert call(port, "/v1/features", 200)[0] == {"byok": False, "workflows": False}
        call(port, "/v1/workflows/capabilities", 404)
        connections, _ = call(port, f"/v1/consumer-providers?{scope}", 200, headers=session)
        connected, = (item for item in connections if item["binding"] == "connected")
        assert not connected["can_connect"] and connected["models"] == []
        assert connected["managed_models"] == [IMAGE["model"]]
        models, _ = call(port, f"/v1/catalog/models/scoped?{scope}", 200, headers=session)
        assert CHAT["model"] not in {model["id"] for model in models["models"]}
        quote(expected=409)
        save(4, credentials["FIXTURE_CUSTOMER_KEY"], 409)
        submit(intent(saved_quote, "Blocked by feature flag"), "consumer-flag-new", 409)
        assert submit(prepared, "consumer-lost-receipt", 200) == receipt
        call(port, key_path, 204, method="DELETE", headers=session, body={"expected_version": 4})
        print("PASS feature flag blocks BYOK and Workflows and preserves managed funding, receipt replay, and revocation")
        apis.close()
        start_api(paused=True)
        assert connection()["status"] == "disconnected"
        wait_for_status(port, revoked, session, "awaiting_reconciliation", 20)
        revoked_state, _ = call(port, f"/v1/requests/{revoked['id']}?{scope}", 200, headers=session)
        assert revoked_state["provider_handle"] and revoked_state["quote"]["funding"]["mode"] == "provider_account"
        call(supplier, "/resume-poll", 200)
        assert balance() == "0|0|0"
        assert journal() == f"{ESTIMATE}|0|0|1|1"
        print("PASS invalid and ambiguous provider responses stayed on the selected funding path; pause retained replay and disconnect")

        apis.close()
        start_api()
        quote(expected=409)
        managed_quote = quote(MANAGED)
        assert managed_quote["funding"]["managed_wallet_estimate_usd_nanos"] == ESTIMATE
        assert "tokencraft_credits_spent" not in managed_quote["funding"]
        call(port, f"/v1/quotes/scoped?{scope}&pinned_offer_id=fal_managed", 404,
             method="POST", headers=session, body=IMAGE)
        held = {"amount_usd_nanos": str(ESTIMATE), "status": "held", "charged_usd_nanos": None}
        released = {**held, "status": "released"}
        captured = {**held, "status": "captured", "charged_usd_nanos": str(ESTIMATE)}
        failed = submit(intent(managed_quote, "Managed rejected fixture", MANAGED), "managed-rejected")
        wait_for_status(port, failed, session, "failed", 18)
        assert_wallet(ESTIMATE, 0, receipt=failed, charge=released)
        workers.close()
        canceled = submit(intent(quote(MANAGED), "Cancel before dispatch", MANAGED), "managed-canceled")
        assert_wallet(ESTIMATE, ESTIMATE, receipt=canceled, charge=held)
        assert call(port, f"/v1/requests/{canceled['id']}/cancel?{scope}", 200,
                    method="POST", headers=session, body={})[0]["status"] == "canceled"
        assert_wallet(ESTIMATE, 0, receipt=canceled, charge=released)
        assert not any(row["prompt"] == "Cancel before dispatch" for row in stats()["submissions"])
        for marker in ("provider_submit_started_at", "connector_submit_started_at"):
            fenced = sql(f"""DO $block$ BEGIN
                UPDATE gateway_requests SET {marker} = clock_timestamp()
                    WHERE id = '{canceled["id"]}';
                RAISE EXCEPTION 'Test expected the provider boundary to reject the absent hold';
            EXCEPTION WHEN raise_exception THEN
                IF SQLERRM <> 'Managed provider send requires an active credit hold' THEN RAISE; END IF;
            END $block$; SELECT 'rejected'""")
            assert fenced == "rejected"
        print("PASS rejection and cancellation released the full hold; the database provider fence rejected an unheld managed send")

        managed_body = intent(quote(MANAGED), "Explicit managed control", MANAGED)
        managed = submit(managed_body, "consumer-managed")
        assert_wallet(ESTIMATE, ESTIMATE, receipt=managed, charge=held)
        assert sql(f"""SELECT (h.account_id, h.project_id, h.offer_id, h.price_revision, h.currency, h.amount_usd_nanos)
            = (r.account_id, r.project_id, r.offer_id, r.quote ->> 'catalog_revision', r.quote ->> 'currency', r.estimated_usd_nanos)
            FROM gateway_credit_holds h JOIN gateway_requests r ON h.request_id = r.id
            WHERE r.id = '{managed["id"]}'""") == "t"
        assert journal() == f"{ESTIMATE}|{ESTIMATE}|3|1|1"
        assert not any(row["prompt"] == managed_body["prompt"] for row in stats()["submissions"])
        pause_managed(True)
        assert_wallet(ESTIMATE, ESTIMATE, paused=True, receipt=managed, charge=held)
        paused = submit(intent(quote(MANAGED), "Paused new managed admission", MANAGED), "managed-paused", 409)
        assert paused["error"]["code"] == "managed_credits_paused"
        wallet(managed, expected=404, caller=other_user)
        isolated = wallet(managed, caller=other_user, query=urlencode({"account_id": other_account}))
        assert isolated["request"] is None and isolated["posted_usd_nanos"] == "0"
        start_worker()
        wait_for_status(port, managed, session, "succeeded", 18)
        assert_wallet(0, 0, paused=True, receipt=managed, charge=captured)
        assert submit(managed_body, "consumer-managed", 200) == managed
        sql(f"""UPDATE gateway_requests SET succeeded_at = succeeded_at WHERE id = '{managed["id"]}'""")
        assert journal() == "0|0|3|2|1"
        assert [row for row in stats()["submissions"] if row["prompt"] == managed_body["prompt"]] == [
            {"account": "managed", "prompt": "Explicit managed control"},
        ]
        pause_managed(False)
        empty = submit(intent(quote(MANAGED), "Depleted balance", MANAGED), "managed-depleted", 402)
        assert empty["error"]["code"] == "insufficient_managed_credits"
        assert submit(managed_body, "consumer-managed", 200) == managed
        assert_wallet(0, 0, receipt=managed, charge=captured)
        supplier_path = f"/v1/projects/{project}/requests/{managed['id']}/settlements?account_id={account}"
        for revision, amount in enumerate((ESTIMATE * 2, ESTIMATE // 2)):
            call(port, supplier_path, 201, method="POST", headers={
                **session, "Idempotency-Key": f"consumer-supplier-{revision}",
            }, body={"expected_revision": revision, "amount_usd_nanos": str(amount), "evidence_ref": "synthetic"})
        assert_wallet(0, 0, receipt=managed, charge=captured)
        assert journal() == "0|0|3|2|1"
        assert not any(row["prompt"] in {"Paused new managed admission", "Depleted balance"}
                       for row in stats()["submissions"])
        print("PASS restart honored the committed hold; replay, exact-once capture and independent supplier corrections preserved the balance")

        workers.close()
        assert grant(account, "concurrency") == "t"
        shared_quote = quote(MANAGED)

        def compete(index):
            return submit(intent(shared_quote, f"Competing managed {index}", MANAGED),
                          f"managed-compete-{index}", (202, 402))

        with ThreadPoolExecutor(max_workers=2) as executor:
            results = list(executor.map(compete, [1, 2]))
        winner, = [item for item in results if "id" in item]
        loser, = [item for item in results if "error" in item]
        assert loser["error"]["code"] == "insufficient_managed_credits"
        assert_wallet(ESTIMATE, ESTIMATE, receipt=winner, charge=held)
        start_worker()
        wait_for_status(port, winner, session, "succeeded", 18)
        assert_wallet(0, 0, receipt=winner, charge=captured)
        assert len([row for row in stats()["submissions"] if row["prompt"].startswith("Competing managed ")]) == 1
        print("PASS concurrent requests for the last credit admitted one hold and sent one provider submission")

        assert grant(account, "poll-recovery") == "t"
        call(supplier, "/pause-poll", 200)
        recovery_body = intent(quote(MANAGED), "Managed poll recovery", MANAGED)
        recovery = submit(recovery_body, "managed-poll-recovery")
        eventually(lambda: any(row["prompt"] == recovery_body["prompt"] for row in stats()["polls"]),
                   "managed job to be polled", timeout=12)
        # Shorten the fixture's actual polling window while it has an acknowledged provider job.
        sql(f"""UPDATE gateway_provider_runs SET poll_deadline = clock_timestamp() - interval '1 second'
                WHERE request_id = '{recovery["id"]}'""")
        unconfirmed = wait_for_status(port, recovery, session, "awaiting_reconciliation", 18)
        assert unconfirmed["upstream"]["error_code"] == "provider_poll_deadline"
        assert_wallet(ESTIMATE, ESTIMATE, receipt=recovery, charge=held)
        pause_managed(True)
        recheck = f"/v1/projects/{project}/requests/{recovery['id']}/recheck?account_id={account}"
        call(supplier, "/resume-poll", 200)
        call(port, recheck, 202, method="POST", headers=session, body={})
        wait_for_status(port, recovery, session, "succeeded", 18)
        call(port, recheck, 409, method="POST", headers=session, body={})
        assert submit(recovery_body, "managed-poll-recovery", 200) == recovery
        assert_wallet(0, 0, paused=True, receipt=recovery, charge=captured)
        assert [row for row in stats()["submissions"] if row["prompt"] == recovery_body["prompt"]] == [
            {"account": "managed", "prompt": recovery_body["prompt"]},
        ]
        print("PASS ambiguity retained the original hold and a real operator recheck captured it once while admission was paused")

        save(4, credentials["FIXTURE_ROTATED_KEY"])
        while_paused = submit(intent(quote(), "BYOK while managed is paused"), "consumer-independent-pause")
        wait_for_status(port, while_paused, session, "succeeded", 18)
        assert_wallet(0, 0, paused=True, receipt=while_paused)
        with hold_dispatch_boundary(directory, settings, account) as blocked:
            unsent_prompt = "Disconnect before provider authorization"
            unsent = submit(intent(quote(), unsent_prompt), "consumer-disconnect-unsent")
            eventually(blocked, "BYOK request to wait at the provider authorization boundary", timeout=5)
            call(port, key_path, 204, method="DELETE", headers=session, body={"expected_version": 5})
        unsent_state = wait_for_status(port, unsent, session, "failed", 10)
        assert unsent_state["upstream"]["error_code"] == "provider_credential_unavailable"
        assert not any(row["prompt"] == unsent_prompt for row in stats()["submissions"])
        print("PASS disconnect before provider authorization stopped the queued BYOK request before any supplier call")
        persisted = sql(f"""SELECT quote #>> '{{funding,mode}}',
            coalesce(quote #>> '{{funding,managed_wallet_estimate_usd_nanos}}', '-'),
            coalesce(provider_credential_version::text, '-')
            FROM gateway_requests WHERE id IN ('{receipt["id"]}', '{managed["id"]}') ORDER BY sid""")
        assert persisted == f"provider_account|-|1\nmanaged_credits|{ESTIMATE}|-"
        assert balance() == "0|0|0"
        assert journal() == "0|0|5|6|1"
        assert sql("""SELECT bool_and(
            a.posted_usd_nanos = coalesce((SELECT sum(p.amount_usd_nanos) FROM gateway_credit_postings p
                WHERE p.account_id = a.account_id), 0)
            AND a.reserved_usd_nanos = coalesce((SELECT sum(h.amount_usd_nanos) FROM gateway_credit_holds h
                WHERE h.account_id = a.account_id AND h.status = 'held'), 0))
            FROM gateway_credit_accounts a""") == "t"
        assert sql("""SELECT count(*) FROM gateway_credit_holds h JOIN gateway_requests r ON r.id = h.request_id
            WHERE r.quote #>> '{funding,mode}' = 'provider_account'""") == "0"
        assert sql(f"""SELECT count(*) FROM gateway_credit_postings p JOIN gateway_credit_holds h ON h.request_id = p.request_id
            WHERE h.account_id = '{account}' AND p.account_id = h.account_id AND
              p.amount_usd_nanos = -{ESTIMATE} AND h.status = 'captured'""") == "3"
        if checkout:
            pause_managed(False)
            def restart_checkout_api(*, paused=False):
                apis.close()
                start_api(checkout_paused=paused)
            verify_checkout(port, sql, owner, restart_checkout_api)
            if console:
                check_browser(env["APP_BASE_URL"], "on")
        apis.close()
        pause_managed(False)
        start_api(managed_enabled=False)
        wallet(managed, expected=404)
        assert call(port, "/v1/commerce", 200)[0] == {"managed_credits": False, "checkout": False}
        call(port, f"/v1/billing/topups?{scope}", 404, headers=session)
        quote(MANAGED, expected=409)
        assert submit(managed_body, "consumer-managed", 200) == managed
        deadline = monotonic() + 8
        while True:
            export, _ = call(port, f"/v1/exports/events?{scope}", 200, headers=session)
            exported = [json.loads(line) for line in export.splitlines()]
            if any(event["request_id"] == receipt["id"] and event["type"] == "request.succeeded"
                   for event in exported):
                break
            assert monotonic() < deadline, "request export did not publish the successful BYOK request"
            sleep(0.1)
        for secret in [*credentials.values(), invalid_key]:
            assert secret not in json.dumps([connection(), trace, usage, receipt, result, rejected, ambiguous, managed, exported])
            for log in directory.glob("*.log"):
                assert secret.encode() not in log.read_bytes(), "synthetic key appeared in a runtime log"
        print("PASS the balance projection matched the journal and holds across accounts; no BYOK request reached the credit journal")
        print("PASS synthetic keys stayed out of request errors, traces, exports, and runtime logs")


def verify_checkout(port, sql, owner, restart):
    headers, account, _ = provision(port)
    other, _, _ = provision(port)
    scope = urlencode({"account_id": account})
    topups = f"/v1/billing/topups?{scope}"
    assert call(port, "/v1/commerce", 200)[0] == {"managed_credits": True, "checkout": True}
    assert sql("""SELECT has_table_privilege(current_user, 'gateway_checkout_topups', 'SELECT'),
        has_function_privilege(current_user, 'gateway_checkout_capture(text,text,text,text,text,bigint)', 'EXECUTE')""") == "f|f"
    assert sql("SELECT has_function_privilege('tokencraft_checkout', 'gateway_credit_grant(text,text,bigint)', 'EXECUTE')", owner) == "f"
    call(port, topups, 401)
    call(port, topups, 404, headers=other)

    processor_options = call(port, topups, 200, headers=headers)[0]["processors"]
    assert [option["id"] for option in processor_options] == [
        "fixture", "stripe_test", "square_sandbox", "paypal_sandbox",
    ]
    assert processor_options[1]["methods"] == ["Credit or debit card", "Link"]
    for slug in ("stripe", "square", "paypal"):
        call(port, f"/v1/billing/webhooks/{slug}", 401, method="POST", body={})
    call(port, "/v1/billing/webhooks/unknown", 404, method="POST", body={})

    def create(cents, key, expected=200, *, processor=None):
        body = {"amount_cents": cents}
        if processor is not None:
            body["processor"] = processor
        return call(port, topups, expected, method="POST", body=body,
                    headers={**headers, "Idempotency-Key": key})[0]

    def attempt(row, method="GET", operation="", expected=200):
        path = f"/v1/billing/topups/{row['id']}{operation}?{scope}"
        return call(port, path, expected, method=method, headers=headers)[0]

    def wallet(posted):
        summary = call(port, f"/v1/consumer-credits?{scope}", 200, headers=headers)[0]
        assert summary["posted_usd_nanos"] == str(posted)
        assert summary["reserved_usd_nanos"] == "0"

    create(49, "invalid-checkout", 400)
    create(2500, "unknown-processor", 400, processor="stripe_live")
    topup = create(2500, "checkout-first")
    assert topup["status"] == "pending"
    assert topup["processor"] == "fixture"
    assert create(2500, "checkout-first", processor="fixture") == topup
    create(2500, "checkout-first", 409, processor="stripe_test")
    assert attempt(topup)["status"] == "pending"
    wallet(0)
    restart(paused=True)
    assert call(port, topups, 200, headers=headers)[0]["amounts_cents"] == []
    create(2500, "paused-new-checkout", 409)
    assert create(2500, "checkout-first") == topup
    create(1000, "checkout-first", 409)
    assert attempt(topup, "POST", "/confirm-fixture")["status"] == "credited"
    assert attempt(topup, "POST", "/confirm-fixture")["status"] == "credited"
    wallet(25_000_000_000)
    assert sql(f"SELECT count(*) FROM gateway_credit_postings WHERE account_id = '{account}'") == "1"

    quote, _ = call(port, f"/v1/consumer-image/quote?{scope}", 200, method="POST",
                    body={"input": IMAGE, "funding": MANAGED}, headers=headers)
    body = {"quote_id": quote["id"], "input": quote["input"], "funding": MANAGED, "prompt": "Paid checkout fixture"}
    receipt, _ = call(port, f"/v1/consumer-image?{scope}", 202, method="POST", body=body,
                      headers={**headers, "Idempotency-Key": "checkout-inference"})
    wait_for_status(port, receipt, headers, "succeeded", 18)
    wallet(25_000_000_000 - ESTIMATE)
    assert sql(f"""SELECT source_ref, -amount_usd_nanos FROM gateway_credit_postings
                   WHERE request_id = '{receipt['id']}'""") == f"inference:{receipt['id']}|{ESTIMATE}"
    attempt(topup, "POST", "/refund", expected=409)
    restart()
    second = create(1000, "checkout-refunded")
    assert attempt(second, "POST", "/confirm-fixture")["status"] == "credited"
    assert attempt(second, "POST", "/refund")["status"] == "refunded"
    restart()
    assert attempt(second, "POST", "/refund")["status"] == "refunded"
    wallet(25_000_000_000 - ESTIMATE)
    assert sql(f"""SELECT amount_usd_nanos FROM gateway_credit_postings
                   WHERE source_ref = 'checkout-refund:{second['id']}'""") == "-10000000000"
    delayed = create(1000, "delayed-checkout")
    sql(f"""INSERT INTO gateway_checkout_events
            (processor,merchant,event_id,order_id,payment_id,retry_at)
            VALUES ('fixture','tokencraft-test','delayed-browser-independent','{delayed['id']}',
            'fixture-{delayed['id']}',clock_timestamp() + interval '1 hour')""", owner)
    restart()
    sql("UPDATE gateway_checkout_events SET retry_at = clock_timestamp() WHERE event_id = 'delayed-browser-independent'", owner)

    def wait_history(id, expected):
        deadline = monotonic() + 10
        while monotonic() < deadline:
            history = call(port, topups, 200, headers=headers)[0]["topups"]
            if any(row["id"] == id and row["status"] == expected for row in history):
                return
            sleep(0.1)
        raise AssertionError(f"Checkout worker did not recover {expected}")

    wait_history(delayed["id"], "credited")
    assert sql(f"SELECT gateway_checkout_hold_refund('{delayed['id']}', '{account}')", owner) == "pending"
    restart()
    sql(f"UPDATE gateway_checkout_topups SET refund_retry_at = clock_timestamp() WHERE id = '{delayed['id']}'", owner)
    wait_history(delayed["id"], "refunded")
    wallet(25_000_000_000 - ESTIMATE)
    print("PASS checkout grant, idempotent recovery across restart, managed debit, scoped history and refund")
    print("PASS checkout listed configured processors and rejected unsigned callbacks and cross-processor retries")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--console", type=Path, help="Run browser checks against this built console directory")
    parser.add_argument("--checkout", action="store_true", help="Exercise an actual fixture top-up and refund")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-consumer-byok-") as directory:
        console = args.console.resolve(strict=True) if args.console else None
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                 verification=lambda *inputs, **kwargs: verify(*inputs, console=console, checkout=args.checkout, **kwargs), with_owner=True)


if __name__ == "__main__":
    main()
