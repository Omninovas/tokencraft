"""Verify pinned credential rotation and revocation across queued connector calls."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
from secrets import token_hex
import subprocess
from tempfile import TemporaryDirectory
from threading import Event
from urllib.parse import urlencode, urlsplit

from postgres_tools import hold_database_locks, postgres_bin
from smoke_cell_faults import Connector, ConnectorHandler, PIXELS, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_workflow_contract import HOST, ROOT, assert_private_response, call, command, loopback_port, ready, rehearse, service


class Gate:
    def __init__(self, operation):
        self.operation = operation
        self.entered = Event()
        self.release = Event()


class TenantConnector(ConnectorHandler):
    def credential(self):
        return self.server.labels.get(self.headers.get("X-TokenCraft-Upstream-Key"))

    def do_POST(self):
        key = self.credential()
        if self.path != "/v1/jobs" or not self.authorized() or key is None:
            self.reply(403, {})
            return
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        request = payload["request_id"]
        with self.server.lock:
            self.server.jobs[request] += 1
            self.server.inputs[request] = (key, payload["input"]["prompt"])
            self.server.calls.append((request, "submit", key))
        self.reply(200, {"version": 1, "request_id": request, "outcome": {"status": "accepted", "handle": request}})

    def do_GET(self):
        segments = self.path.split("/")
        if len(segments) not in (4, 6) or segments[1:3] != ["v1", "jobs"] or not self.authorized():
            self.reply(404, {})
            return
        request = segments[3]
        key = self.credential()
        with self.server.lock:
            pinned, name = self.server.inputs.get(request, (None, None))
            operation = "poll" if len(segments) == 4 else f"artifact-{segments[-1]}"
            self.server.calls.append((request, operation, key))
        if key is None or key != pinned:
            self.reply(403, {})
            return
        gate = self.server.gates.get(name)
        if gate is not None and operation == gate.operation:
            gate.entered.set()
            if not gate.release.wait(3):
                self.reply(503, {})
                return
        if operation == "poll":
            self.reply(200, {"version": 1, "status": "succeeded", "handle": request,
                             "provider_charge": {"unit": "credit", "quantity": "1.25"}})
        else:
            self.reply(200, PIXELS, "image/png")


@contextmanager
def hold_dispatch_boundary(directory, settings, account):
    database = urlsplit(settings["DATABASE_URL"])
    assert database.hostname == HOST and database.path == "/postgres"
    env = dict(settings, PGHOST=HOST, PGPORT=str(database.port), PGUSER=database.username,
               PGPASSWORD=database.password, PGDATABASE="postgres", PGOPTIONS="-c statement_timeout=5000")
    psql = (postgres_bin() / "psql", "-XqwAt", "-v", "ON_ERROR_STOP=1")
    with subprocess.Popen([*psql, "-v", f"account={account}"], cwd=directory, env=env, text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as holder:
        try:
            holder.stdin.write("BEGIN;\nSELECT pg_backend_pid() FROM (SELECT pg_advisory_xact_lock("
                               "hashtextextended('gateway_dispatch_boundary:' || :'account', 0))) AS held;\n")
            holder.stdin.flush()
            pid = int(holder.stdout.readline())
            yield lambda: command(*psql, "-c", f"SELECT EXISTS (SELECT 1 FROM pg_stat_activity "
                                  f"WHERE {pid} = ANY(pg_blocking_pids(pid)) "
                                  "AND query LIKE '%gateway_dispatch_boundary:%')", cwd=directory, env=env) == "t"
        finally:
            holder.stdin.close()
            assert holder.wait(timeout=5) == 0


def credential_fixture_database(directory, settings):
    database = urlsplit(settings["DATABASE_URL"])
    assert database.hostname == HOST and database.path == "/postgres"
    env = dict(settings, PGHOST=HOST, PGPORT=str(database.port), PGUSER=database.username,
               PGPASSWORD=database.password, PGDATABASE="postgres")
    psql = (postgres_bin() / "psql", "-XqwAt", "-v", "ON_ERROR_STOP=1")

    def arguments(bindings):
        return [piece for name, value in bindings.items() for piece in ("-v", f"{name}={value}")]

    def sql(statement, **bindings):
        return command(*psql, *arguments(bindings), "-f", "-", cwd=directory, env=env, stdin=statement + ";\n")

    def hold(statement, *, commit=False, **bindings):
        return hold_database_locks((*psql, *arguments(bindings)), directory, env, statement, commit=commit)

    return sql, hold


def credential_denial_while_waiting(sql, held, marker, request, change, code):
    with ThreadPoolExecutor(max_workers=1) as tasks:
        with held:
            pending = tasks.submit(request)
            eventually(
                lambda: sql("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                            "AND query LIKE '%' || :'marker' || '%')", marker=marker) == "t",
                f"the credential operation to wait on {marker}", timeout=5,
            )
            change()
        denied, headers = pending.result(timeout=8)
    assert denied["error"]["code"] == code
    assert "versions" not in denied and "organization_default" not in denied
    assert_private_response(headers)
    return denied


def verify_credential_authority(port, peer, owner, account, binding, directory, settings):
    sql, hold = credential_fixture_database(directory, settings)
    scope = urlencode({"account_id": account})
    project, _ = call(port, "/v1/projects?" + scope, 201, method="POST", headers=owner,
                      body={"name": "Provider credential authority fixture"})
    organization = binding + "?" + scope
    scoped = binding + "?" + scope + "&" + urlencode({"project_id": project["id"]})
    remove = binding + "/1?" + scope + "&" + urlencode({"project_id": project["id"]})
    current_key = {"expected_version": 0, "key": token_hex(24)}
    call(port, scoped, 204, method="PUT", headers=owner, body=current_key)

    login = {"email": f"provider-keys-{token_hex(8)}@example.test", "password": token_hex(24)}
    invitation, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                         body={"email": login["email"], "role": "admin"})
    member, _ = call(port, "/v1/auth/signup", 201, method="POST", body={**login, "invitation": invitation["code"]})

    def login_admin():
        _, headers = call(peer, "/v1/auth/login", 200, method="POST", body=login)
        return {"Cookie": headers["Set-Cookie"].split(";", 1)[0]}

    def version_state():
        metadata = tuple(call(port, path, 200, headers=owner)[0] for path in (organization, scoped))
        audits = sql("SELECT count(*) FROM account_audit_logs "
                     "WHERE account_id = :'account' AND target_type = 'gateway_provider_credential'", account=account)
        return (*metadata, audits)

    def logout(auth):
        call(peer, "/v1/auth/logout", 200, method="POST", headers=auth)

    before = version_state()
    acting = login_admin()
    credential_denial_while_waiting(
        sql, hold("SELECT id FROM accounts WHERE id = :'id' FOR UPDATE\n\\gset", id=account),
        "FROM accounts WHERE id = $1 FOR NO KEY UPDATE",
        lambda: call(port, organization, 401, method="PUT", headers=acting, timeout=12,
                     body={"expected_version": 1, "key": token_hex(24)}),
        lambda: logout(acting), "unauthorized",
    )
    assert version_state() == before

    acting = login_admin()
    credential_denial_while_waiting(
        sql, hold("SELECT version FROM gateway_provider_credentials "
                  "WHERE account_id = :'account' AND project_id = :'project' AND version = 1 FOR UPDATE\n\\gset",
                  account=account, project=project["id"]),
        "UPDATE gateway_provider_credentials SET revoked_at",
        lambda: call(port, remove, 401, method="DELETE", headers=acting, timeout=12),
        lambda: logout(acting), "unauthorized",
    )
    assert version_state() == before

    acting = login_admin()
    credential_denial_while_waiting(
        sql, hold("LOCK TABLE gateway_provider_credentials IN ACCESS EXCLUSIVE MODE;"),
        "FROM gateway_provider_credentials",
        lambda: call(port, scoped, 404, headers=acting, timeout=12),
        lambda: call(peer, f"/v1/accounts/{account}/members/{member['user']['id']}", 200, method="DELETE", headers=owner),
        "not_found",
    )
    assert version_state() == before

    call(peer, scoped, 204, method="PUT", headers=owner, body={"expected_version": 1, "inherit": True})
    inherited, _ = call(port, scoped, 200, headers=owner)
    assert inherited["versions"][0]["status"] == "inheriting" and inherited["versions"][0]["version"] == 2
    assert inherited["organization_default"] == before[0]["versions"][0]
    print("PASS waiting provider credential changes and reads required current authority and preserved explicit inheritance")


def verify(gateway, directory, settings, session, account, project, case):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    account_query = urlencode({"account_id": account})
    keys = {name: token_hex(24) for name in ("organization", "original", "rotated", "replacement", "boundary")}
    connector = Connector()
    connector.RequestHandlerClass = TenantConnector
    connector.labels = {value: name for name, value in keys.items()}
    connector.calls, connector.inputs, connector.gates = [], {}, {}
    with ExitStack() as stack:
        stack.enter_context(serve(connector))
        settings = dict(settings, TOKENCRAFT_PROVIDER_CREDENTIAL_KEY=token_hex(32),
                        TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=connector.token,
                        TOKENCRAFT_CORE_CATALOG=str(ROOT / "examples/connector/catalog.json"))
        settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
        bindings = directory / "tenant-connector.json"
        bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "example", "revision": "tenant-key-fixture", "tenant_keys": True,
            "origin": f"http://{HOST}:{connector.server_port}/", "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE",
        }]}))
        settings["TOKENCRAFT_CONNECTORS"] = str(bindings)
        stack.enter_context(service("key-api", [gateway], directory, settings, lambda: ready(port)))

        def principal(target):
            result, _ = call(port, f"/v1/projects/{target}/service-principals?{account_query}", 201,
                             method="POST", headers=session, body={
                                 "name": "Provider credential fixture", "scopes": ["requests:submit", "requests:read"],
                             })
            return {"Authorization": "Bearer " + result["token"]}

        binding = "/v1/provider-credentials/example"
        project_query = account_query + "&" + urlencode({"project_id": project})

        def save(label, expected, query=project_query):
            call(port, binding + "?" + query, 204, method="PUT", headers=session,
                 body={"expected_version": expected, "key": keys[label]})

        def revoke(version):
            call(port, binding + f"/{version}?{project_query}", 204, method="DELETE", headers=session)

        def submit(auth, name, intent, expected=202, *, count=2):
            result, _ = call(port, "/v1/image", expected, method="POST",
                             headers={**auth, "Idempotency-Key": intent}, body={
                                 "model": "example_image", "task": "text_to_image", "prompt": name,
                                 "count": count, "aspect_ratio": "1:1",
                             })
            return result

        def begin(auth, stage, pause):
            gate = Gate(pause)
            connector.gates[stage] = gate
            stack.callback(gate.release.set)
            intent = token_hex(16)
            receipt = submit(auth, stage, intent)
            assert gate.entered.wait(15), f"connector did not reach {pause}"
            return receipt, intent, gate

        def operations(receipt):
            return [(operation, key) for request, operation, key in connector.calls if request == receipt["id"]]

        auth = principal(project)
        save("organization", 0, account_query)
        peer = loopback_port()
        peer_settings = dict(settings, API_GATEWAY_PORT=str(peer), APP_BASE_URL=f"http://localhost:{peer}")
        with service("key-peer", [gateway], directory, peer_settings, lambda: ready(peer)):
            verify_credential_authority(port, peer, session, account, binding, directory, settings)
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        stack.enter_context(service("key-worker", [gateway], directory, worker, lambda: ready(worker_port)))
        save("original", 0)
        receipt, intent, gate = begin(auth, "rotate_during_poll", "poll")
        try:
            save("rotated", 1)
        finally:
            gate.release.set()
        wait_for_status(port, receipt, auth, "succeeded", 10)
        assert operations(receipt) == [(operation, "original") for operation in
                                       ("submit", "poll", "artifact-0", "artifact-1")]
        assert submit(auth, "rotate_during_poll", intent, 200) == receipt
        print("PASS an in-flight poll and both artifacts kept the original key after rotation")

        version = 2
        key_label = "rotated"
        scenarios = [("poll", ["submit", "poll"]), ("artifact-0", ["submit", "poll", "artifact-0"])]
        for stage, expected in scenarios:
            if case not in ("both", stage):
                continue
            name = "revoke_at_" + stage
            current, token, gate = begin(auth, name, stage)
            try:
                revoke(version)
            finally:
                gate.release.set()
            wait_for_status(port, current, auth, "awaiting_reconciliation", 10)
            assert operations(current) == [(operation, key_label) for operation in expected]
            native = f"/v1/requests/{current['id']}"
            result, _ = call(port, native, 200, headers=auth)
            assert result["provider_handle"] == current["id"]
            call(port, native + "/result", 404, headers=auth)
            upstream = result["upstream"]
            assert upstream["error_code"] == "provider_credential_unavailable"
            assert upstream["provider_charge"]["unit"] == "credit"
            assert upstream["provider_charge"]["quantity"] == "1.25"
            assert upstream["provider_charge"]["observed_at"]
            assert submit(auth, name, token, 200) == current
            print(f"PASS revocation during {stage} stopped later downloads and preserved the charge and receipt")
            if case == "both" and stage == "poll":
                save("replacement", version)
                version += 1
                key_label = "replacement"

        denied = submit(auth, "revoked_project", token_hex(16), 409)
        assert denied["error"]["code"] == "provider_credential_unavailable"
        metadata, _ = call(port, binding + "?" + project_query, 200, headers=session)
        assert all(key not in json.dumps(metadata) for key in keys.values())
        assert metadata["versions"][0]["status"] == "revoked"
        sibling, _ = call(port, f"/v1/projects?{account_query}", 201, method="POST", headers=session,
                          body={"name": "Inherited provider key"})
        sibling_auth = principal(sibling["id"])
        inherited = submit(sibling_auth, "organization_default", token_hex(16), count=1)
        wait_for_status(port, inherited, sibling_auth, "succeeded", 10)
        assert operations(inherited) == [(operation, "organization") for operation in ("submit", "poll", "artifact-0")]
        assert all(count == 1 for count in connector.jobs.values())
        print("PASS a sibling project retained organization inheritance and every job submitted once")

        def check_unsent(receipt, caller, expected_error):
            try:
                wait_for_status(port, receipt, caller, "failed", 8)
            finally:
                assert operations(receipt) == [], "The connector received a blocked submission"
            detail, _ = call(port, f"/v1/requests/{receipt['id']}", 200, headers=caller)
            assert detail["upstream"]["error_code"] == expected_error
            assert [event["kind"] for event in detail["events"]] == ["accepted", "provider_failed"]
            trace, _ = call(port, f"/v1/requests/{receipt['id']}/trace", 200, headers=caller)
            steps = {step["id"]: step for step in trace["evidence"]["steps"]}
            assert "provider" not in steps and steps["outcome"]["parent_id"] == "queue"
            settlement = f"/v1/projects/{detail['project_id']}/requests/{receipt['id']}/settlements?{account_query}"
            ledger, _ = call(port, settlement, 200, headers=session)
            assert not ledger["eligible"] and not ledger["reversal_available"] and not ledger["entries"]

        save("boundary", version)
        with hold_dispatch_boundary(directory, settings, account) as blocked:
            held = submit(auth, "rotate before authorization", token_hex(16), count=1)
            eventually(blocked, "submission to wait at the authorization boundary", timeout=5)
            save("rotated", version + 1)
        wait_for_status(port, held, auth, "succeeded", 8)
        assert operations(held) == [(operation, "boundary") for operation in ("submit", "poll", "artifact-0")]
        print("PASS rotation before authorization kept the pinned key usable")

        with hold_dispatch_boundary(directory, settings, account) as blocked:
            held = submit(auth, "revoke before authorization", token_hex(16), count=1)
            eventually(blocked, "submission to wait at the authorization boundary", timeout=5)
            revoke(version + 2)
        check_unsent(held, auth, "provider_credential_unavailable")
        print("PASS a credential revoked before authorization was never sent to the connector")

        with hold_dispatch_boundary(directory, settings, account) as blocked:
            held = submit(sibling_auth, "exclude before authorization", token_hex(16), count=1)
            eventually(blocked, "submission to wait at the authorization boundary", timeout=5)
            call(port, f"/v1/provider-access?{account_query}&project_id={sibling['id']}", 200,
                 method="PUT", headers=session, body={
                     "connection_id": "self_hosted/connector_queue/example", "expected_revision": 0,
                     "change": {"kind": "exclude", "excluded": True},
                 })
        check_unsent(held, sibling_auth, "provider_blocked_by_policy")
        print("PASS a project exclusion stopped the queued submission and the trace ended before the provider")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--case", choices=("both", "poll", "artifact-0"), default="both")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-provider-credentials-") as temporary:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(temporary),
                 verification=lambda *parameters: verify(*parameters, args.case))


if __name__ == "__main__":
    main()
