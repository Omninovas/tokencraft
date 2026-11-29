"""Check provider cooldowns, retries, and worker recovery with a disposable database."""

import argparse
from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Event
from time import monotonic, sleep
from urllib.parse import urlsplit

from postgres_tools import postgres_bin
from smoke_cell_faults import Connector, ConnectorHandler, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_workflow_contract import (
    ComputeFixture, HOST, ROOT, call, command, compute_profile, loopback_port, ready, rehearse, service,
)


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
        prompt = job["input"]["prompt"]
        if prompt == "Healthy follow-on" or (prompt == "Recover retry" and attempt > 1):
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
            if prompt == "Hold acknowledgement":
                return self.reply(200, {"version": 1, "request_id": request,
                                        "outcome": {"status": "accepted", "handle": request}})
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


def database_fixture(directory, settings):
    db = urlsplit(settings["DATABASE_URL"])
    pg_env = dict(settings, PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
                  PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"), PGOPTIONS="-c statement_timeout=5000")
    psql = (postgres_bin() / "psql", "-XqwAt", "-v", "ON_ERROR_STOP=1")

    def query(statement, **values):
        variables = [arg for key, value in values.items() for arg in ("-v", f"{key}={value}")]
        script = directory / "verify-provider-leases.sql"
        script.write_text(statement + ";\n")
        return command(*psql, *variables, "-f", script, cwd=directory, env=pg_env)

    return psql, pg_env, query


class InterruptedChat(ComputeFixture):
    def json_reply(self, status, payload):
        if payload.get("id") == "completion-partner" and self.server.requests == 1:
            self.server.started.set()
            self.server.release.wait(timeout=12)
            self.close_connection = True
            return
        return super().json_reply(status, payload)


def verify_chat_recovery(gateway, directory, settings, session, account, project):
    port, worker_port, peer_port = int(settings["API_GATEWAY_PORT"]), loopback_port(), loopback_port()
    psql, pg_env, query = database_fixture(directory, settings)
    profile_directory = directory / "chat-lease"
    profile_directory.mkdir()
    with ExitStack() as stack:
        profile, servers = stack.enter_context(compute_profile(profile_directory))
        supplier = servers["partner"]
        supplier.RequestHandlerClass = InterruptedChat
        supplier.started, supplier.release = Event(), Event()
        stack.callback(supplier.release.set)
        settings = dict(settings, TOKENCRAFT_CORE_CATALOG=profile["catalog"],
                        TOKENCRAFT_LOCAL_CHAT_BINDINGS=profile["bindings"])
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        peer = dict(worker, API_GATEWAY_PORT=str(peer_port))
        stack.enter_context(service("chat-lease-api", [gateway], directory, settings, lambda: ready(port)))
        first = stack.enter_context(service("chat-lease-worker", [gateway], directory, worker,
                                            lambda: ready(worker_port)))
        second = stack.enter_context(service("chat-lease-peer", [gateway], directory, peer,
                                             lambda: ready(peer_port)))
        principal, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                            method="POST", headers=session,
                            body={"name": "Chat recovery fixture", "scopes": ["requests:submit", "requests:read"]})
        auth = {"Authorization": "Bearer " + principal["token"]}
        quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=auth,
                        body={"model": "fixture-partner", "workload": {
                            "kind": "text", "max_input_tokens": 64, "max_output_tokens": 16}})

        def submit(key, expected=202):
            return call(port, "/v1/requests", expected, method="POST",
                        headers={**auth, "Idempotency-Key": "chat-lease-" + key},
                        body={"quote_id": quote["id"], "input": quote["input"],
                              "messages": [{"role": "user", "content": "Synthetic chat lease fixture"}]})[0]

        dispatch_revision = 0

        def set_paused(paused):
            nonlocal dispatch_revision
            response, _ = call(port, f"/v1/operations/dispatch?account_id={account}", 200,
                               method="PUT", headers=session, body={
                                   "expected_revision": dispatch_revision, "pause_all": paused,
                                   "paused_providers": [],
                               })
            dispatch_revision = response["revision"]

        sent = submit("sent")
        assert supplier.started.wait(timeout=8), "Expected a provider call before the worker stopped"
        set_paused(True)
        pending, aged, legacy = submit("pending"), submit("aged"), submit("legacy")
        ids = {"sent": sent["id"], "pending": pending["id"], "aged": aged["id"], "legacy": legacy["id"]}
        with hold_routing_policies(psql, directory, pg_env):
            set_paused(False)
            eventually(lambda: query(
                "SELECT count(*) FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
                "WHERE r.id IN (:'pending', :'aged', :'legacy') AND r.dispatched_at = r.guarded_dispatch_at "
                "AND r.provider_submit_started_at IS NULL AND p.lease_until > clock_timestamp()", **ids,
            ) == "3", "all pre-submission chat leases", timeout=8)
            set_paused(True)
            for stopped in (first, second):
                stopped.kill()
                stopped.wait(timeout=5)
        supplier.release.set()
        assert supplier.requests == 1
        payload = query("SELECT md5(request_payload) FROM gateway_provider_runs WHERE request_id = :'pending'", **ids)
        assert payload
        assert query("SELECT provider_submit_started_at IS NOT NULL AND billable_dispatch_at IS NULL "
                     "FROM gateway_requests WHERE id = :'sent'", **ids) == "t"
        # Reproduce the evidence available for an older claim without a pending marker.
        query("UPDATE gateway_requests SET chat_submission_pending = DEFAULT WHERE id = :'legacy'", **ids)
        query("UPDATE gateway_requests SET created_at = clock_timestamp() - interval '16 minutes' WHERE id = :'aged'", **ids)
        query("UPDATE gateway_provider_runs SET lease_until = clock_timestamp() - interval '1 second' "
              "WHERE request_id IN (:'sent', :'pending', :'aged', :'legacy')", **ids)
        stack.enter_context(service("replacement-chat-worker", [gateway], directory, worker, lambda: ready(worker_port)))

        wait_for_status(port, pending, auth, "queued", 8)
        assert query("SELECT md5(request_payload) FROM gateway_provider_runs WHERE request_id = :'pending'", **ids) == payload
        wait_for_status(port, aged, auth, "failed", 8)
        assert query("SELECT error_code FROM gateway_provider_runs WHERE request_id = :'aged'", **ids) == "queued_payload_expired"
        for ambiguous in (sent, legacy):
            wait_for_status(port, ambiguous, auth, "awaiting_reconciliation", 8)
        assert query("SELECT count(*) FROM gateway_provider_runs WHERE request_id IN (:'sent', :'legacy') "
                     "AND request_payload IS NULL AND lease_until IS NULL", **ids) == "2"
        assert submit("pending", expected=(200, 202))["id"] == pending["id"]
        set_paused(False)
        wait_for_status(port, pending, auth, "succeeded", 8)
        result, _ = call(port, pending["status_url"] + "/result", 200, headers=auth)
        assert result["result"]["text"] == "partner"
        assert supplier.requests == 2
        print("PASS chat lease recovery preserved the unsent request, expired the aged claim, "
              "and kept authorized and legacy claims in reconciliation")


def verify(gateway, directory, settings, session, account, project):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    psql, pg_env, query = database_fixture(directory, settings)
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
    config["offers"].append({**offer, "id": "restart_retry_image", "model": "restart_retry_image",
                             "upstream_model": "restart-retry-image"})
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
        first_worker = stack.enter_context(service("throttle-worker", [gateway], directory, worker,
                                                   lambda: ready(worker_port)))
        second_worker = stack.enter_context(service("throttle-peer", [gateway], directory, peer,
                                                    lambda: ready(peer_port)))

        def auth_for(project_id, client_ref=None):
            key, _ = call(port, f"/v1/projects/{project_id}/service-principals?account_id={account}", 201,
                          method="POST", headers=session,
                          body={"name": "Throttle fixture", "client_ref": client_ref,
                                "scopes": ["requests:submit", "requests:read", "requests:cancel", "exports:read"]})
            return {"Authorization": "Bearer " + key["token"]}

        auth = auth_for(project)
        sibling, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST",
                          headers=session, body={"name": "Independent connector scope"})
        sibling_auth = auth_for(sibling["id"])

        def submit(model, *, key=None, caller=auth, prompt="fixture", expected=(200, 202)):
            return call(port, "/v1/image", expected, method="POST",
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
        transitions = json.loads(query(
            "SELECT json_agg(json_build_object('type', event_type, 'evidence', data->>'dispatch_evidence', "
            "'has_delay', (data->>'dispatch_after')::timestamptz > occurred_at) ORDER BY sid) "
            "FROM gateway_export_events WHERE request_id = :'request'", request=receipt["id"],
        ))
        assert [event["type"] for event in transitions] == [
            "request.accepted", "request.dispatched", "request.requeued", "request.dispatched", "request.failed",
        ]
        assert transitions[1]["evidence"] == transitions[3]["evidence"] == "submission_authorized"
        assert transitions[2]["has_delay"]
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

        connector.started.clear()
        connector.release.clear()
        retry = submit("restart_retry_image", key="lease-before-retry", prompt="Recover retry")
        assert connector.started.wait(timeout=5), "Expected the first supplier attempt to be throttled"
        set_paused(True)
        connector.release.set()

        def retry_state():
            return query(
                "SELECT json_build_array(r.connector_submit_started_at, r.billable_dispatch_at, r.dispatch_after, "
                "p.route_retries) FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
                "WHERE r.id = :'retry' AND r.dispatched_at IS NULL AND p.lease_until IS NULL "
                "AND jsonb_array_length(p.route_retries) = 1", retry=retry["id"],
            )

        eventually(retry_state, "the queued retry after throttling", timeout=5)
        original_retry = retry_state()
        # Leave the retry paused by its scope while the other model starts its supplier call.
        query("UPDATE gateway_queue_cooldowns SET available_after = clock_timestamp() + interval '1 minute' "
              "WHERE project_id = :'project' AND upstream_model = 'restart-retry-image'", project=project)
        eventually(lambda: query("SELECT dispatch_after <= clock_timestamp() FROM gateway_requests WHERE id = :'retry'",
                                 retry=retry["id"]) == "t", "the retry delay to elapse", timeout=5)
        connector.started.clear()
        connector.release.clear()
        set_paused(False)
        sent = submit("boundary_image", key="lease-after-send", prompt="Hold acknowledgement")
        assert connector.started.wait(timeout=5), "Expected a supplier submission without a saved handle"
        call(port, f"/v1/requests/{sent['id']}/cancel", 409, method="POST", headers=auth, body={})
        set_paused(True)
        pending = submit("boundary_image", key="lease-before-send", prompt="Healthy follow-on")
        aged = submit("boundary_image", key="lease-after-queue-window", prompt="Healthy follow-on")
        ids = {"pending": pending["id"], "aged": aged["id"], "sent": sent["id"], "retry": retry["id"]}
        with hold_routing_policies(psql, directory, pg_env):
            query("DELETE FROM gateway_queue_cooldowns WHERE project_id = :'project' "
                  "AND upstream_model = 'restart-retry-image'", project=project)
            set_paused(False)
            eventually(lambda: query(
                "SELECT count(*) FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
                "WHERE r.id IN (:'pending', :'aged', :'retry') AND r.guarded_dispatch_at = r.dispatched_at "
                "AND (r.connector_submit_started_at IS NULL OR r.connector_submit_started_at < r.dispatched_at) "
                "AND p.lease_until > clock_timestamp()", **ids,
            ) == "3", "all pre-submission claims", timeout=5)
            set_paused(True)
            for stopped in (first_worker, second_worker):
                stopped.kill()
                stopped.wait(timeout=5)
        connector.release.set()

        payload = query("SELECT md5(request_payload) FROM gateway_provider_runs WHERE request_id = :'pending'", **ids)
        assert payload
        assert query(
            "SELECT r.connector_submit_started_at >= r.dispatched_at AND r.uncertain_at IS NULL "
            "AND p.lease_until IS NOT NULL AND p.upstream_handle IS NULL FROM gateway_requests r "
            "JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = :'sent'", **ids,
        ) == "t", "The sent job must still have its original lease and no handle"
        # Advance only the synthetic rows' clocks. Maintenance and the replacement submitter run normally.
        query("UPDATE gateway_requests SET created_at = clock_timestamp() - interval '16 minutes' WHERE id = :'aged'", **ids)
        query("UPDATE gateway_provider_runs SET lease_until = clock_timestamp() - interval '1 second' "
              "WHERE request_id IN (:'pending', :'aged', :'sent', :'retry')", **ids)
        stack.enter_context(service("replacement-worker", [gateway], directory, worker, lambda: ready(worker_port)))

        wait_for_status(port, pending, auth, "queued", 8)
        assert query(
            "SELECT r.dispatched_at IS NULL AND r.connector_submit_started_at IS NULL "
            "AND r.billable_dispatch_at IS NULL AND r.estimated_usd_nanos = :'price'::bigint "
            "AND p.lease_until IS NULL AND md5(p.request_payload) = :'payload' FROM gateway_requests r "
            "JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = :'pending'",
            **ids, payload=payload, price=price,
        ) == "t"
        wait_for_status(port, retry, auth, "queued", 8)
        assert retry_state() == original_retry, "Recovering the claim changed the existing retry or send history"
        wait_for_status(port, aged, auth, "failed", 8)
        assert query("SELECT error_code FROM gateway_provider_runs WHERE request_id = :'aged'", **ids) == "queued_payload_expired"
        wait_for_status(port, sent, auth, "succeeded", 8)
        assert query("SELECT reconciled_at IS NOT NULL FROM gateway_connector_completions WHERE request_id = :'sent'",
                     **ids) == "t"
        assert submit("boundary_image", key="lease-before-send", prompt="Healthy follow-on")["id"] == pending["id"]
        set_paused(False)
        wait_for_status(port, pending, auth, "succeeded", 8)
        wait_for_status(port, retry, auth, "succeeded", 8)
        with connector.lock:
            assert {case: connector.jobs[request] for case, request in ids.items()} == {
                "pending": 1, "aged": 0, "sent": 1, "retry": 2,
            }
        print("PASS expired leases recovered two unsent claims, expired an aged claim, "
              "and reconciled a sent job without resubmitting")

        budget_project, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST", headers=session,
                                 body={"name": "Cancellation budget"})
        budget_project = budget_project["id"]
        budget_auth = auth_for(budget_project, "cancel-fixture")
        organization = f"/v1/routing-policy?account_id={account}"
        scoped_policy = organization + f"&project_id={budget_project}"
        client = f"/v1/projects/{budget_project}/client-budgets/cancel-fixture?account_id={account}"

        def reserved():
            org, _ = call(port, organization, 200, headers=session)
            project_view, _ = call(port, scoped_policy, 200, headers=session)
            client_view, _ = call(port, client, 200, headers=session)
            return (int(org["monthly_budget"]["reserved_usd_nanos"]),
                    int(project_view["monthly_budget"]["reserved_usd_nanos"]), int(client_view["reserved_usd_nanos"]))

        for path, limit in ((organization, 1_000_000_000), (scoped_policy, price)):
            call(port, path, 200, method="PUT", headers=session,
                 body={"expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": limit}})
        call(port, client, 200, method="PUT", headers=session,
             body={"expected_revision": 0, "limit_usd_nanos": price})
        org_before, empty_project, empty_client = reserved()
        assert (empty_project, empty_client) == (0, 0)
        call(port, organization, 200, method="PUT", headers=session, body={
            "expected_revision": 1, "policy": {"monthly_estimated_budget_usd_nanos": org_before + price},
        })

        set_paused(True)
        pending = submit("boundary_image", key="budget-before-cancellation", caller=budget_auth, prompt="Healthy follow-on")
        assert reserved() == (org_before + price, price, price)
        replacement = dict(key="budget-after-cancellation", caller=budget_auth, prompt="Healthy follow-on")
        assert submit("boundary_image", expected=409, **replacement)["error"]["code"] == "monthly_budget_exceeded"

        request = pending["id"]
        cancel_path = f"/v1/requests/{request}/cancel"
        with hold_routing_policies(psql, directory, pg_env):
            set_paused(False)
            eventually(lambda: query(
                "SELECT dispatched_at = guarded_dispatch_at AND billable_dispatch_at IS NULL "
                "AND connector_submit_started_at IS NULL FROM gateway_requests WHERE id = :'request'", request=request,
            ) == "t", "the paid job to be claimed before authorization", timeout=5)
            preparing, _ = call(port, f"/v1/requests/{request}/trace", 200, headers=budget_auth)
            set_paused(True)
            result, _ = call(port, cancel_path, 200, method="POST", headers=budget_auth, body={})
            assert result["status"] == "canceled"

        assert [event["kind"] for event in result["events"]] == ["accepted", "canceled"], (
            "A canceled worker claim was recorded as a supplier submission")
        assert preparing["evidence"]["status"] == "running"
        assert preparing["evidence"]["summary"]["headline"] == "Preparing provider submission."
        assert preparing["provider_path"]["attempts"][-1]["step_id"] == "queue"
        canceled, _ = call(port, f"/v1/requests/{request}/trace", 200, headers=budget_auth)
        steps = {step["id"]: step for step in canceled["evidence"]["steps"]}
        assert "provider" not in steps and steps["outcome"]["parent_id"] == "queue"
        assert steps["queue"]["ended_at"] == result["events"][-1]["at"]
        assert canceled["provider_path"]["attempts"][-1]["step_id"] == "outcome"

        replay, _ = call(port, cancel_path, 200, method="POST", headers=budget_auth, body={})
        assert replay["status"] == "canceled" and replay["id"] == request
        assert query(
            "SELECT r.dispatched_at IS NOT NULL AND r.billable_dispatch_at IS NULL AND p.request_payload IS NULL "
            "AND p.lease_until IS NULL FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
            "WHERE r.id = :'request'", request=request,
        ) == "t"
        assert reserved() == (org_before, 0, 0), "An unsent canceled claim retained its estimate"
        kinds = query("SELECT string_agg(event_type, ',' ORDER BY sid) FROM gateway_export_events "
                      "WHERE request_id = :'request'", request=request)
        assert kinds == "request.accepted,request.canceled", f"Unsent canceled work exported a dispatch: {kinds}"

        def canceled_feed():
            body, _ = call(port, f"/v1/exports/events?project_id={budget_project}", 200, headers=budget_auth)
            return [json.loads(line) for line in body.splitlines()]

        eventually(lambda: len(canceled_feed()) >= 2, "the canceled request to be published to the client feed", timeout=8)
        events = canceled_feed()
        assert [event["type"] for event in events] == ["request.accepted", "request.canceled"]
        assert all(event["request_id"] == request and event["client_ref"] == "cancel-fixture" for event in events)
        settlement = f"/v1/projects/{budget_project}/requests/{request}/settlements?account_id={account}"

        def post_settlement(revision, amount, key, expected):
            return call(port, settlement, expected, method="POST", headers={**session, "Idempotency-Key": key},
                        body={"expected_revision": revision, "amount_usd_nanos": str(amount),
                              "evidence_ref": "fixture-supplier-statement"})[0]

        post_settlement(0, price, "unsent-provider-settlement", 409)
        rejected, _ = call(port, settlement, 200, headers=session)
        assert not rejected["eligible"] and not rejected["reversal_available"] and not rejected["entries"]
        try:
            query("INSERT INTO gateway_supplier_settlements "
                  "(request_id, revision, amount_usd_nanos, evidence_ref, idempotency_digest) "
                  "VALUES (:'request', 1, :'amount', 'fixture', repeat('a', 64))", request=request, amount=price)
        except RuntimeError as error:
            assert "requires recorded submission evidence" in str(error), error
        else:
            raise AssertionError("The ledger accepted a new posting for an unsent claim")
        admitted = submit("boundary_image", **replacement)
        set_paused(False)
        wait_for_status(port, admitted, budget_auth, "succeeded", 8)
        completed, _ = call(port, f"/v1/requests/{admitted['id']}", 200, headers=budget_auth)
        started, = [event["at"] for event in completed["events"] if event["kind"] == "provider_submit_started"]
        assert query(
            "SELECT provider_submit_started_at = :'started' AND provider_submit_started_at >= dispatched_at "
            "AND provider_submit_started_at = connector_submit_started_at FROM gateway_requests "
            "WHERE id = :'request'", started=started, request=admitted["id"],
        ) == "t"
        assert query(
            "SELECT occurred_at = :'started' AND data->>'dispatch_evidence' = 'submission_authorized' "
            "FROM gateway_export_events WHERE request_id = :'request' AND event_type = 'request.dispatched'",
            started=started, request=admitted["id"],
        ) == "t"
        with connector.lock:
            assert connector.jobs[request] == 0 and connector.jobs[admitted["id"]] == 1
        assert reserved() == (org_before + price, price, price)
        print("PASS canceling an unsent claim released all three budgets and only the replacement recorded a send")

        # A historical dispatch without the guarded claim marker may have reached the supplier.
        query("UPDATE gateway_requests SET guarded_dispatch_at = NULL WHERE id = :'request'", request=request)
        assert reserved() == (org_before + 2 * price, 2 * price, 2 * price)
        historical, _ = call(port, cancel_path, 200, method="POST", headers=budget_auth, body={})
        assert [event["kind"] for event in historical["events"]] == [
            "accepted", "provider_submit_started", "canceled"]
        print("PASS budget accounting and trace retained a canceled historical dispatch without a claim marker")

        previous, _ = call(port, settlement, 200, headers=session)
        assert previous["eligible"] and not previous["reversal_available"]
        original = post_settlement(0, price, "legacy-provider-settlement", 201)
        # Recreate a claimed-only row with an existing posting from the older eligibility rule.
        query("UPDATE gateway_requests SET guarded_dispatch_at = dispatched_at WHERE id = :'request'", request=request)
        correction, _ = call(port, settlement, 200, headers=session)
        assert not correction["eligible"] and correction["reversal_available"] and correction["entries"] == [original]
        assert post_settlement(0, price, "legacy-provider-settlement", 200) == original
        post_settlement(1, price + 1, "nonzero-settlement-correction", 409)
        reversal = post_settlement(1, 0, "reverse-provider-settlement", 201)
        assert reversal["revision"] == 2 and reversal["amount_usd_nanos"] == "0"
        assert reversal["delta_usd_nanos"] == str(-price)
        assert post_settlement(1, 0, "reverse-provider-settlement", 200) == reversal
        post_settlement(2, 0, "repeat-provider-reversal", 409)
        ledger, _ = call(port, settlement, 200, headers=session)
        assert not ledger["eligible"] and not ledger["reversal_available"] and ledger["entries"] == [reversal, original]
        assert query("SELECT string_agg(data->>'delta_usd_nanos', ',' ORDER BY observation_key) "
                     "FROM gateway_export_events WHERE request_id = :'request' AND event_type = 'usage.supplier_settled'",
                     request=request) == f"{price},-{price}"
        print("PASS unsent claims reject new charges and can reverse an existing posting once without rewriting history")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-provider-throttle-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)
    with TemporaryDirectory(prefix="tokencraft-chat-lease-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                 verification=verify_chat_recovery)


if __name__ == "__main__":
    main()
