"""Check connector cooldowns, retries, and callback recovery with a disposable database."""

import argparse
from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlsplit

from postgres_tools import postgres_bin
from smoke_cell_faults import Connector, ConnectorHandler, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_workflow_contract import HOST, ROOT, call, command, loopback_port, ready, rehearse, service


class ThrottledConnector(ConnectorHandler):
    def do_POST(self):
        if self.path != "/v1/jobs" or not self.authorized():
            self.reply(404, {})
            return
        job = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        request = job["request_id"]
        assert self.headers["Idempotency-Key"] == request
        with self.server.lock:
            self.server.jobs[request] += 1
            attempt = self.server.jobs[request]
        if job["input"]["prompt"] == "Healthy follow-on":
            return self.reply(200, {"version": 1, "request_id": request,
                                    "outcome": {"status": "accepted", "handle": request}})
        if job["model"] == "callback-image":
            callback = job["completion"]
            call(self.server.gateway_port, callback["path"], 204, method="POST", body={"version": 1},
                 headers={"Authorization": "Bearer " + callback["token"]})
        elif attempt == 1:
            self.server.started.set()
            if not self.server.release.wait(timeout=10):
                self.reply(503, {})
                return
        self.reply(200, {"version": 1, "request_id": request,
                         "outcome": {"status": "unavailable", "retry_after_ms": 2_000}})


@contextmanager
def hold_provider_run(psql, directory, env, request):
    with subprocess.Popen([*psql, "-v", f"request={request}"], cwd=directory, env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as holder:
        try:
            holder.stdin.write("SET statement_timeout = '5s';\nBEGIN;\n"
                               "SELECT pg_backend_pid() FROM gateway_provider_runs "
                               "WHERE request_id = :'request' FOR UPDATE;\n")
            holder.stdin.flush()
            yield int(holder.stdout.readline())
        finally:
            holder.stdin.close()
            holder.wait(timeout=5)


@contextmanager
def hold_routing_policies(psql, directory, env):
    # The claim does not read routing policies. The worker does, before authorizing a supplier call.
    with subprocess.Popen(psql, cwd=directory, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as holder:
        try:
            holder.stdin.write("BEGIN;\nLOCK TABLE gateway_routing_policies IN ACCESS EXCLUSIVE MODE;\n"
                               "SELECT 'held';\n")
            holder.stdin.flush()
            assert holder.stdout.readline().strip() == "held"
            yield
        finally:
            holder.stdin.close()
            assert holder.wait(timeout=5) == 0


def verify(gateway, directory, settings, session, account, project):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    db = urlsplit(settings["DATABASE_URL"])
    pg_env = dict(settings, PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
                  PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"), PGOPTIONS="-c statement_timeout=5000")
    psql = (postgres_bin() / "psql", "-XqwAt", "-v", "ON_ERROR_STOP=1")

    def query(statement, **values):
        variables = [arg for key, value in values.items() for arg in ("-v", f"{key}={value}")]
        script = directory / "verify-throttle.sql"
        script.write_text(statement + ";\n")
        return command(*psql, *variables, "-f", script, cwd=directory, env=pg_env)

    connector = Connector()
    connector.RequestHandlerClass = ThrottledConnector
    connector.gateway_port = port
    bindings = directory / "connector.json"
    bindings.write_text(json.dumps({"version": 1, "bindings": [{
        "name": "example", "revision": "throttle-v1", "origin": f"http://{HOST}:{connector.server_port}/",
        "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE", "completion_webhooks": True,
    }]}))
    catalog = directory / "catalog.json"
    config = json.loads((ROOT / "examples/connector/catalog.json").read_bytes())
    offer = config["offers"][0]
    price = 1_250_000
    offer["pricing"]["usd_nanos_per_image"] = price
    config["offers"].append({**offer, "id": "callback_image", "model": "callback_image",
                             "upstream_model": "callback-image"})
    config["offers"].append({**offer, "id": "boundary_image", "model": "boundary_image",
                             "upstream_model": "boundary-image"})
    catalog.write_text(json.dumps(config))
    settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog), TOKENCRAFT_CONNECTORS=str(bindings),
                    TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=connector.token)
    settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
    worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
    peer_port = loopback_port()
    peer = dict(worker, API_GATEWAY_PORT=str(peer_port))

    with ExitStack() as stack:
        stack.enter_context(serve(connector))
        stack.enter_context(service("throttle-api", [gateway], directory, settings, lambda: ready(port)))
        stack.enter_context(service("throttle-worker", [gateway], directory, worker, lambda: ready(worker_port)))
        stack.enter_context(service("throttle-peer", [gateway], directory, peer, lambda: ready(peer_port)))

        def auth_for(project_id):
            key, _ = call(port, f"/v1/projects/{project_id}/service-principals?account_id={account}", 201,
                          method="POST", headers=session,
                          body={"name": "Throttle fixture", "scopes": ["requests:submit", "requests:read"]})
            return {"Authorization": "Bearer " + key["token"]}

        auth = auth_for(project)
        sibling, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST",
                          headers=session, body={"name": "Independent connector scope"})
        sibling_auth = auth_for(sibling["id"])

        def submit(model, *, key=None, caller=auth, prompt="fixture"):
            return call(port, "/v1/image", (200, 202), method="POST",
                        headers={**caller, "Idempotency-Key": key or "throttle-" + model},
                        body={"model": model, "task": "text_to_image", "prompt": prompt,
                              "count": 1, "aspect_ratio": "1:1"})[0]

        receipt = submit("example_image")
        assert connector.started.wait(timeout=8), "Worker did not start the connector submission"
        with hold_provider_run(psql, directory, pg_env, receipt["id"]) as holder:
            held_at = monotonic()
            connector.release.set()
            eventually(lambda: query(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE :'holder'::integer = ANY(pg_blocking_pids(pid)) "
                "AND (query LIKE '%UPDATE gateway_requests r SET dispatched_at = NULL%' "
                "OR (query LIKE '%FOR UPDATE OF p%' AND query LIKE '%p.request_payload IS NOT NULL%')))", holder=holder,
            ) == "t", "the retry write to wait on the held provider run", timeout=5)
            assert query("SELECT count(*) FROM gateway_queue_cooldowns") == "0", (
                "Cooldown became visible while the retry was still blocked"
            )
            same_scope = submit("example_image", key="throttle-follow-on", prompt="Healthy follow-on")
            sibling_job = submit("example_image", key="throttle-sibling", caller=sibling_auth, prompt="Healthy follow-on")
            callback = submit("callback_image")
            wait_for_status(port, sibling_job, sibling_auth, "succeeded", 5)
            wait_for_status(port, callback, auth, "succeeded", 5)
            sleep(max(0, held_at + 2.2 - monotonic()))
            with connector.lock:
                assert connector.jobs[same_scope["id"]] == 0, "A worker submitted inside the pending cooldown scope"
            assert query("SELECT dispatched_at IS NULL FROM gateway_requests WHERE id = :'request'",
                         request=same_scope["id"]) == "t"
        cooldown_until = ""

        def cooldown_published():
            nonlocal cooldown_until
            cooldown_until = query(
                "SELECT c.available_after::text FROM gateway_provider_runs p "
                "JOIN gateway_requests r ON r.id = p.request_id "
                "JOIN gateway_queue_cooldowns c ON c.account_id = r.account_id AND c.project_id = r.project_id "
                "AND c.upstream_model = p.upstream_model AND c.binding_digest = p.binding_digest "
                "WHERE p.request_id = :'request' AND jsonb_array_length(p.route_retries) = 1 "
                "AND c.available_after > statement_timestamp() + interval '1 second'", request=receipt["id"],
            )
            return bool(cooldown_until)

        eventually(cooldown_published, "the full committed cooldown and retry", timeout=5)
        print("PASS a pending cooldown deferred matching work while the sibling project and other model finished")
        wait_for_status(port, receipt, auth, "failed", 8)
        run = json.loads(query(
            "SELECT json_build_object('error', error_code, 'retries', route_retries) "
            "FROM gateway_provider_runs WHERE request_id = :'request'", request=receipt["id"],
        ))
        assert run["error"] == "provider_rate_limited"
        retry, = run["retries"]
        assert retry["decision"] == {"offer_id": "example_image", "next_offer_id": "example_image",
                                     "estimated_usd_nanos": price, "delay_ms": 2_000}
        assert connector.jobs[receipt["id"]] == 2
        print("PASS cooldown and retry became visible together; one retry kept the admitted offer and price")
        wait_for_status(port, same_scope, auth, "succeeded", 8)
        assert connector.jobs[same_scope["id"]] == 1
        assert query("SELECT connector_submit_started_at >= :'until'::timestamptz FROM gateway_requests "
                     "WHERE id = :'request'", request=same_scope["id"], until=cooldown_until) == "t"

        assert connector.jobs[callback["id"]] == 1
        assert query(
            "SELECT count(*) FROM gateway_queue_cooldowns WHERE upstream_model = 'callback-image'"
        ) == "0", "A conflicting throttle response paused a model after its callback was recorded"
        print("PASS callback recovery completed with one submission and no spurious cooldown")

        control_path = f"/v1/operations/dispatch?account_id={account}"
        dispatch_revision = 0

        def set_paused(paused):
            nonlocal dispatch_revision
            row, _ = call(port, control_path, 200, method="PUT", headers=session, body={
                "expected_revision": dispatch_revision, "pause_all": False,
                "paused_providers": ["self_hosted"] if paused else [],
            })
            dispatch_revision = row["revision"]

        for gate in ("pause", "cooldown"):
            set_paused(True)
            pending = submit("boundary_image", key="dispatch-boundary-" + gate, prompt="Healthy follow-on")
            request = pending["id"]
            with hold_routing_policies(psql, directory, pg_env):
                set_paused(False)
                eventually(lambda: query(
                    "SELECT dispatched_at IS NOT NULL AND connector_submit_started_at IS NULL "
                    "AND billable_dispatch_at IS NULL FROM gateway_requests WHERE id = :'request'",
                    request=request,
                ) == "t", "a claim waiting before supplier authorization", timeout=5)
                if gate == "pause":
                    set_paused(True)
                else:
                    query(
                        "INSERT INTO gateway_queue_cooldowns "
                        "(account_id, project_id, binding_digest, upstream_model, available_after) "
                        "SELECT r.account_id, r.project_id, p.binding_digest, p.upstream_model, "
                        "clock_timestamp() + interval '1 minute' FROM gateway_requests r "
                        "JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = :'request' "
                        "ON CONFLICT (account_id, project_id, binding_digest, upstream_model) DO UPDATE "
                        "SET available_after = excluded.available_after",
                        request=request,
                    )
            wait_for_status(port, pending, auth, "queued", 8)
            assert query(
                "SELECT r.connector_submit_started_at IS NULL AND r.billable_dispatch_at IS NULL "
                "AND p.lease_until IS NULL AND p.request_payload IS NOT NULL FROM gateway_requests r "
                "JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = :'request'",
                request=request,
            ) == "t"
            with connector.lock:
                assert connector.jobs[request] == 0
            if gate == "pause":
                set_paused(False)
            else:
                query(
                    "DELETE FROM gateway_queue_cooldowns c USING gateway_requests r, gateway_provider_runs p "
                    "WHERE r.id = :'request' AND p.request_id = r.id "
                    "AND (c.account_id, c.project_id, c.binding_digest, c.upstream_model) "
                    "= (r.account_id, r.project_id, p.binding_digest, p.upstream_model)",
                    request=request,
                )
            wait_for_status(port, pending, auth, "succeeded", 8)
            with connector.lock:
                assert connector.jobs[request] == 1
            print(f"PASS a {gate} committed after claim requeued the job before sending it")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-provider-throttle-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)


if __name__ == "__main__":
    main()
