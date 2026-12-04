"""Verify production with commerce off and with Stripe infrastructure staged."""

import argparse
from contextlib import ExitStack
from functools import partial
import hmac
from http.client import HTTPSConnection
import json
import os
from pathlib import Path
from secrets import token_hex
import signal
import ssl
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep, time
from urllib.parse import urlencode, urlsplit

from billing_ingress import check_browser, ingress
from postgres_tools import create_tls_files, postgres_bin
from smoke_workflow_contract import ComputeFixture, FIXTURES, HOST, ROOT, command, compute_profile, loopback_port, ready, service


def verify_stripe_staging(call, session, scope, signing_key):
    assert call("/v1/commerce", 200)[0] == {"managed_credits": True, "checkout": True}
    assert call("/v1/consumer-credits" + scope, 200, headers=session)[0]["available_usd_nanos"] == "0"
    call("/v1/billing/topups" + scope, 401)
    history, _ = call("/v1/billing/topups" + scope, 200, headers=session)
    assert history["amounts_cents"] == [] and history["topups"] == []
    assert [provider["id"] for provider in history["processors"]] == ["stripe_live"]
    call("/v1/billing/topups" + scope, 409, method="POST",
         headers={**session, "Idempotency-Key": "paused-stripe-fixture"},
         body={"processor": "stripe_live", "amount_cents": 1000})

    webhook = "/v1/billing/webhooks/stripe"
    call(webhook, 401, method="POST", body={}, send_origin=False)
    event = {
        "id": "evt_fixture", "livemode": True, "account": "acct_fixture",
        "type": "checkout.session.completed",
        "data": {"object": {"id": "cs_live_fixture", "payment_status": "unpaid"}},
    }

    def signed_headers():
        timestamp = int(time())
        body = f"{timestamp}." + json.dumps(event)
        signature = hmac.new(signing_key.encode(), body.encode(), "sha256").hexdigest()
        return {"Stripe-Signature": f"t={timestamp},v1={signature}"}

    call(webhook, 204, method="POST", body=event, headers=signed_headers(), send_origin=False)
    event["livemode"] = False
    call(webhook, 401, method="POST", body=event, headers=signed_headers(), send_origin=False)
    print("PASS staged Stripe authenticated billing reads, paused purchases and signed raw webhooks")


class KeyedProvider(ComputeFixture):
    def do_POST(self):
        if self.headers.get("Authorization") != f"Bearer {self.server.fixture_key}":
            return self.json_reply(401, {"error": "missing configured provider key"})
        super().do_POST()


def verify(gateway, admin, folder, console):
    path = {"PATH": os.environ["PATH"], "LANG": "C"}
    pg = postgres_bin()
    data = folder / "pg"
    owner_password, runtime_password = token_hex(24), token_hex(24)
    command(pg / "initdb", "-D", data, "--no-locale", "--encoding=UTF8", "--wal-segsize=1",
            "--auth=scram-sha-256", "--username=tokencraft", "--pwfile=/dev/stdin",
            cwd=folder, env=path, stdin=owner_password + "\n")
    ca, server_key, certificate = create_tls_files(folder, lambda *args: command(*args, cwd=folder, env=path))
    server_key.chmod(0o600)
    db_port, gateway_port = loopback_port(), loopback_port()
    ssl_query = urlencode({"sslmode": "verify-full", "sslrootcert": ca})

    def url(login, password):
        return f"postgresql://{login}:{password}@localhost:{db_port}/postgres?{ssl_query}"

    postgres_env = dict(path, PGHOST="localhost", PGPORT=str(db_port), PGUSER="tokencraft",
                        PGPASSWORD=owner_password, PGSSLMODE="verify-full", PGSSLROOTCERT=str(ca))
    psql = (pg / "psql", "-XAtw", "-d", "postgres", "-v", "ON_ERROR_STOP=1")

    def db_ready():
        return subprocess.run([pg / "pg_isready", "-qt", "1", "-d", "postgres"],
                              env=postgres_env, timeout=3, check=False).returncode == 0

    with ExitStack() as stack:
        stack.enter_context(service("postgres-tls", [pg / "postgres", "-D", data, "-h", HOST, "-p", str(db_port),
            "-c", "unix_socket_directories=", "-c", "ssl=on", "-c", f"ssl_cert_file={certificate}",
            "-c", f"ssl_key_file={server_key}"], folder, path, db_ready, shutdown=signal.SIGINT))
        command(admin, "migrate", cwd=folder, env=dict(path, FOUNDATION_ENV="production",
                DATABASE_URL=url("tokencraft", owner_password)))
        command(*psql, "-v", "runtime_role=tokencraft_runtime", "-f", FIXTURES / "create-runtime-role.sql",
                "-f", ROOT / "deploy/postgres/grant-runtime.sql", cwd=folder,
                env=dict(postgres_env, TOKENCRAFT_RUNTIME_APP_PASSWORD=runtime_password))
        profile, servers = stack.enter_context(compute_profile(folder))
        catalog_path, bindings_path = Path(profile["catalog"]), Path(profile["bindings"])
        catalog, bindings = json.loads(catalog_path.read_text()), json.loads(bindings_path.read_text())
        catalog["offers"] = [offer for offer in catalog["offers"] if offer["id"] in ("fixture-chat", "fixture-partner")]
        for offer in catalog["offers"]:
            offer["pricing"]["usd_nanos_per_1000_input_tokens"] = 1_000_000
        catalog_path.write_text(json.dumps(catalog))
        target = next(binding["targets"][0] for binding in bindings["bindings"] if binding["name"] == "fixture-partner")
        target["key_env"] = "TOKENCRAFT_LOCAL_CHAT_KEY_PARTNER"
        bindings_path.write_text(json.dumps(bindings))
        servers["partner"].RequestHandlerClass = KeyedProvider
        servers["partner"].fixture_key = token_hex(24)
        origin = stack.enter_context(ingress(gateway_port, console or folder, tls=(certificate, server_key)))
        env = dict(path, FOUNDATION_ENV="production", COOKIE_SECURE="true", APP_BASE_URL=origin,
                   DATABASE_URL=url("tokencraft_runtime", runtime_password), API_GATEWAY_PORT=str(gateway_port),
                   TOKENCRAFT_CORE_CATALOG=str(catalog_path), TOKENCRAFT_LOCAL_CHAT_BINDINGS=str(bindings_path),
                   TOKENCRAFT_LOCAL_CHAT_KEY_PARTNER=servers["partner"].fixture_key, SESSION_SECRET=token_hex(32),
                   TOKENCRAFT_DEMO_PAYLOAD_KEY=token_hex(32))
        stack.enter_context(service("production-commerce-off", [gateway], folder, env, lambda: ready(gateway_port)))
        tls = ssl.create_default_context(cafile=str(ca))

        def call(pathname, expected, *, method="GET", body=None, headers=None, target=origin, send_origin=True):
            connection = HTTPSConnection("localhost", urlsplit(target).port, context=tls, timeout=15)
            values = dict(headers or {})
            if send_origin:
                values["Origin"] = target
            if body is not None:
                values["Content-Type"] = "application/json"
            try:
                connection.request(method, pathname, None if body is None else json.dumps(body), values)
                response = connection.getresponse()
                data = response.read()
                payload = json.loads(data) if response.headers.get_content_type() == "application/json" else data
                assert response.status in (expected if isinstance(expected, tuple) else (expected,)), (
                    method, pathname, response.status, payload,
                )
                return payload, response.headers
            finally:
                connection.close()

        assert call("/v1/commerce", 200)[0] == {"managed_credits": False, "checkout": False}
        _, signed = call("/v1/auth/signup", 201, method="POST", body={
            "email": "commerce-off@example.test", "display_name": "Self-hosted fixture", "password": token_hex(24),
        })
        assert "; Secure" in signed["Set-Cookie"]
        session = {"Cookie": signed["Set-Cookie"].split(";", 1)[0]}
        account = call("/v1/accounts", 200, headers=session)[0]["accounts"][0]["account_id"]
        scope = f"?account_id={account}"
        project = next(row["id"] for row in call("/v1/projects" + scope, 200, headers=session)[0] if row["is_default"])
        capabilities, _ = call(f"/v1/workflows/capabilities{scope}&project_id={project}", 200, headers=session)
        assert capabilities["logic_steps"]
        workflows = f"/v1/projects/{project}/workflows"
        draft, _ = call(workflows + scope, 201, method="POST", headers=session, body={
            "schema": 1, "title": "Hosted draft", "inputs": {}, "nodes": [], "outputs": {}, "max_usd_nanos": 0,
        })
        saved, _ = call(f"{workflows}/{draft['id']}{scope}", 200, headers=session)
        assert saved["draft"] == draft["draft"]
        print("PASS production workflow draft creation uses the gateway payload key")
        principal, _ = call(f"/v1/projects/{project}/service-principals" + scope, 201, method="POST", headers=session,
                            body={"name": "Commerce-free project", "scopes": [
                                "requests:submit", "requests:read", "usage:read", "exports:read",
                            ], "client_ref": "compute-fixture"})
        credential = {"Authorization": "Bearer " + principal["token"]}
        request_ids = []
        for model, expected in (("fixture-chat", "standby"), ("fixture-partner", "partner")):
            response, headers = call("/v1/chat/completions", 200, method="POST", headers=credential,
                                     body={"model": model, "messages": [{"role": "user", "content": "Self-hosted fixture"}],
                                           "max_tokens": 8})
            assert response["choices"][0]["message"]["content"] == expected
            request_ids.append(headers["TokenCraft-Request-Id"])
        assert servers["partner"].requests == 1
        usage = call("/v1/usage", 200, headers=credential)[0]
        assert usage["totals"]["requests"] == 2 and usage["client_ref"] == "compute-fixture"
        deadline = monotonic() + 8
        while True:
            exported, _ = call("/v1/exports/events", 200, headers=credential)
            if all(any(request.encode() in line and b"request.succeeded" in line for line in exported.splitlines())
                   for request in request_ids):
                break
            assert monotonic() < deadline, "missing scoped successful request exports"
            sleep(0.1)
        call("/v1/routing-policy" + scope + f"&project_id={project}", 200, method="PUT", headers=session,
             body={"expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": 1}})
        denied, _ = call("/v1/chat/completions", (402, 409, 429), method="POST", headers=credential,
                         body={"model": "fixture-partner", "messages": [{"role": "user", "content": "Over budget"}]})
        assert denied["error"]["code"] == "monthly_budget_exceeded" and servers["partner"].requests == 1
        call("/v1/consumer-image/quote" + scope, (404, 409), method="POST", headers=session,
             body={"input": {"model": "fixture-chat", "workload": {"kind": "image", "count": 1, "aspect_ratio": "1:1"}},
                   "funding": {"provider": "openrouter", "mode": "managed_credits"}})
        call("/v1/billing/topups" + scope, 404, headers=session)
        call("/v1/consumer-credits" + scope, 404, headers=session)
        for processor in ("stripe", "square", "paypal"):
            call(f"/v1/billing/webhooks/{processor}", 404, method="POST", body={})
        assert command(*psql, "-c", """SELECT (SELECT count(*) FROM gateway_credit_postings),
            (SELECT count(*) FROM gateway_credit_holds), (SELECT count(*) FROM gateway_checkout_topups)""",
                       cwd=folder, env=postgres_env) == "0|0|0"
        print("PASS production HTTPS and PostgreSQL TLS, operator key and compute, budgets, scoped exports and zero checkout or wallet activity")
        if console:
            check_browser(origin, "off")

        checkout_password = token_hex(24)
        command(*psql, "-c", f"CREATE ROLE tokencraft_checkout LOGIN PASSWORD '{checkout_password}'",
                "-v", "checkout_role=tokencraft_checkout", "-f", ROOT / "deploy/postgres/grant-checkout.sql",
                cwd=folder, env=postgres_env)
        stripe_port = loopback_port()
        stripe_origin = stack.enter_context(ingress(stripe_port, console or folder, tls=(certificate, server_key)))
        signing_key = "whsec_" + token_hex(24)
        stripe_env = dict(env, API_GATEWAY_PORT=str(stripe_port), APP_BASE_URL=stripe_origin,
                          TOKENCRAFT_ENABLE_MANAGED_CREDITS="true", TOKENCRAFT_PAUSE_NEW_CHECKOUTS="true",
                          TOKENCRAFT_CHECKOUT_PROCESSOR="stripe_live",
                          TOKENCRAFT_CHECKOUT_DATABASE_URL=url("tokencraft_checkout", checkout_password),
                          TOKENCRAFT_STRIPE_LIVE_KEY="rk_live_fixture", TOKENCRAFT_STRIPE_ACCOUNT_ID="acct_fixture",
                          TOKENCRAFT_STRIPE_WEBHOOK_SECRET=signing_key)
        stack.enter_context(service("production-stripe-paused", [gateway], folder, stripe_env, lambda: ready(stripe_port)))
        verify_stripe_staging(partial(call, target=stripe_origin), session, scope, signing_key)
        if console:
            check_browser(stripe_origin, "stripe-paused")
        unpaused = subprocess.run([gateway], cwd=folder, env=dict(stripe_env,
            API_GATEWAY_PORT=str(loopback_port()), TOKENCRAFT_PAUSE_NEW_CHECKOUTS="false"),
            capture_output=True, text=True, timeout=15)
        assert unpaused.returncode != 0 and "requires new checkouts to be paused" in unpaused.stderr
        assert command(*psql, "-c", """SELECT (SELECT count(*) FROM gateway_credit_postings),
            (SELECT count(*) FROM gateway_checkout_topups), (SELECT count(*) FROM gateway_checkout_events)""",
                       cwd=folder, env=postgres_env) == "0|0|0"
        captured = command(*psql, "-q", "-v", f"fixture_account={account}", cwd=folder, env=postgres_env, stdin="""
            BEGIN;
            SET LOCAL ROLE tokencraft_checkout;
            INSERT INTO gateway_checkout_topups (id, account_id, intent_key, processor, merchant, amount_cents)
                VALUES (repeat('a', 32), :'fixture_account', 'production-fixture', 'stripe_live', 'acct_fixture', 1000);
            UPDATE gateway_checkout_topups
                SET order_id = 'cs_live_fixture', checkout_url = 'https://checkout.stripe.com/c/pay/cs_live_fixture'
                WHERE id = repeat('a', 32);
            SELECT gateway_checkout_capture(
                repeat('a', 32), 'stripe_live', 'acct_fixture', 'cs_live_fixture', 'pi_fixture', 1000
            );
            SELECT gateway_checkout_capture(
                repeat('a', 32), 'stripe_live', 'acct_fixture', 'cs_live_fixture', 'pi_fixture', 1000
            );
            RESET ROLE;
            SELECT count(*), sum(amount_usd_nanos), EXISTS (SELECT 1 FROM gateway_checkout_test_funding)
                FROM gateway_credit_postings;
            ROLLBACK;
        """)
        assert captured.splitlines() == ["t", "f", "1|10000000000|f"]
        print("PASS restricted Stripe settlement posts once and keeps the production journal separate from tests")

        command(*psql, "-c", "INSERT INTO gateway_checkout_test_funding VALUES (true)", cwd=folder, env=postgres_env)
        refused = subprocess.run([gateway], cwd=folder, env=dict(env, API_GATEWAY_PORT=str(loopback_port())),
                                 capture_output=True, text=True, timeout=15)
        assert refused.returncode != 0 and "cannot serve real managed inference" in refused.stderr
        print("PASS production startup refused a database carrying test checkout funds")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--console", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-production-commerce-off-") as folder:
        verify(args.gateway.resolve(strict=True), args.admin.resolve(strict=True),
               Path(folder), args.console.resolve(strict=True) if args.console else None)


if __name__ == "__main__":
    main()
