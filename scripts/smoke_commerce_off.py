"""Run production self-hosting over HTTPS and PostgreSQL TLS, with commerce off."""

import argparse
from contextlib import ExitStack
from http.client import HTTPSConnection
import json
import os
from pathlib import Path
from secrets import token_hex
import signal
import ssl
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlencode, urlsplit

from billing_ingress import check_browser, ingress
from postgres_tools import create_tls_files, postgres_bin
from smoke_workflow_contract import ComputeFixture, FIXTURES, HOST, ROOT, command, compute_profile, loopback_port, ready, service


class KeyedProvider(ComputeFixture):
    def do_POST(self):
        if self.headers.get("Authorization") != f"Bearer {self.server.fixture_key}":
            return self.json_reply(401, {"error": "missing configured provider key"})
        super().do_POST()


def verify(gateway, admin, folder, console):
    path = {"PATH": os.environ["PATH"], "LANG": "C"}
    pg = postgres_bin()
    data, passfile = folder / "pg", folder / "db-password"
    owner_password, runtime_password = token_hex(24), token_hex(24)
    passfile.write_text(owner_password + "\n")
    command(pg / "initdb", "-D", data, "--no-locale", "--encoding=UTF8", "--wal-segsize=1",
            "--auth=scram-sha-256", "--username=tokencraft", "--pwfile", passfile, cwd=folder, env=path)
    passfile.unlink()
    ca, server_key, certificate = create_tls_files(folder, lambda *args: command(*args, cwd=folder, env=path))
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
                   TOKENCRAFT_DEMO_PAYLOAD_KEY=token_hex(32), TOKENCRAFT_WORKFLOW_KEY=token_hex(32))
        stack.enter_context(service("production-commerce-off", [gateway], folder, env, lambda: ready(gateway_port)))
        tls = ssl.create_default_context(cafile=str(ca))

        def call(pathname, expected, *, method="GET", body=None, headers=None):
            connection = HTTPSConnection("localhost", urlsplit(origin).port, context=tls, timeout=15)
            values = {"Origin": origin, **(headers or {})}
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
