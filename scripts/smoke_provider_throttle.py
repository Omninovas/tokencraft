"""Check provider cooldowns, retries, and worker recovery with a disposable database."""

import argparse
from contextlib import contextmanager, ExitStack
from functools import partial
import json
from pathlib import Path
from secrets import token_hex
import subprocess
from tempfile import TemporaryDirectory
from threading import Event
from time import monotonic, sleep
from urllib.parse import urlsplit

from postgres_tools import hold_database_locks, postgres_bin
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
def hold_provider_row(psql, directory, env, request, *, history=False):
    table = "gateway_content_history" if history else "gateway_provider_runs"
    with subprocess.Popen([*psql, "-v", f"request={request}"], cwd=directory, env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as holder:
        try:
            holder.stdin.write("SET statement_timeout = '5s';\nBEGIN;\n"
                               f"SELECT pg_backend_pid() FROM {table} "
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


def verify_fallback_price_authorization(directory, psql, pg_env, account, project):
    authorize = (ROOT / "crates/db-queries/src/gateway_requests/authorize_provider_submission.sql").read_text()
    fixture = directory / "fallback-price-boundary.sql"
    fixture.write_text(f"BEGIN;\nPREPARE authorize(text,timestamptz,int,int,text,bigint) AS {authorize};\n" + r"""
        SELECT clock_timestamp() + interval '60 seconds' AS lease,
               jsonb_build_object(
                   'expires_at', clock_timestamp() + interval '60 seconds',
                   'input', '{"fallback_offer_ids":["alternate"]}'::jsonb,
                   'candidates', '[{"offer_id":"alternate","reason":"eligible","estimated_usd_nanos":80}]'::jsonb
               ) AS recorded_quote \gset
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest, model, offer_id, provider,
            adapter, quote, estimated_usd_nanos, budget_reserved_usd_nanos, dispatched_at, guarded_dispatch_at
        )
        SELECT 'req_' || repeat(n::text, 26), :'account', :'project', 'fallback-price-fixture',
               repeat(n::text, 64), repeat('0', 64), 'fixture_model', 'primary', 'fixture_provider',
               'connector_queue', :'recorded_quote'::jsonb, CASE WHEN n=1 THEN 0 ELSE 20 END,
               CASE WHEN n=4 THEN 60 ELSE 100 END, now(), now()
        FROM generate_series(1, 5) n;
        INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, request_payload, lease_until, route_retries)
        SELECT 'req_' || repeat(n::text, 26), repeat('a', 64), 'fixture-upstream', decode('abcd','hex'), :'lease',
               CASE WHEN n=5 THEN '[]'::jsonb
                    ELSE '[{"kind":"offer_fallback","decision":{"next_offer_id":"alternate"}}]'::jsonb END
        FROM generate_series(1, 5) n;
        EXECUTE authorize('req_' || repeat('1', 26), :'lease', 0, 0, 'alternate', 40);
        EXECUTE authorize('req_' || repeat('2', 26), :'lease', 0, 0, 'alternate', 90);
        EXECUTE authorize('req_' || repeat('3', 26), :'lease', 1, 0, 'alternate', 50);
        EXECUTE authorize('req_' || repeat('4', 26), :'lease', 0, 0, 'alternate', 70);
        EXECUTE authorize('req_' || repeat('5', 26), :'lease', 0, 0, 'primary', NULL);
        SELECT jsonb_agg(jsonb_build_object(
            'estimate', r.estimated_usd_nanos,
            'reservation', r.budget_reserved_usd_nanos,
            'billable', r.billable_dispatch_at IS NOT NULL,
            'authorized', r.provider_submit_started_at IS NOT NULL,
            'claimed', r.dispatched_at IS NOT NULL,
            'leased', p.lease_until IS NOT NULL,
            'staged', p.request_payload IS NOT NULL,
            'quote_intact', r.quote = :'recorded_quote'::jsonb,
            'dispatches', COALESCE((
                SELECT jsonb_agg(jsonb_build_array(data->>'dispatch_evidence', data->>'estimated_usd_nanos') ORDER BY sid)
                FROM gateway_export_events
                WHERE request_id = r.id AND event_type = 'request.dispatched'
            ), '[]'::jsonb)
        ) ORDER BY r.id)
        FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
        WHERE r.account_id = :'account' AND r.project_id = :'project' AND r.actor_id = 'fallback-price-fixture';
        ROLLBACK;
    """, encoding="utf-8")
    *decisions, encoded = command(*psql, "-q", "-v", f"account={account}", "-v", f"project={project}",
                                  "-f", fixture, cwd=directory, env=pg_env).splitlines()
    # These operator-funded requests still have to pass the wallet funding gate.
    assert decisions == ["t|t|t|t", "t|t|f|t", "f|t|t|t", "t|t|f|t", "t|t|t|t"], decisions
    sent, capped, stale, reserved, primary = json.loads(encoded)
    assert all(row["staged"] and row["quote_intact"] for row in (sent, capped, stale, reserved, primary))
    assert sent["estimate"] == 40 and sent["reservation"] == 100
    assert sent["authorized"] and sent["billable"] and sent["leased"]
    assert sent["dispatches"] == [["submission_authorized", "40"]]
    assert capped["estimate"] == 20 and capped["reservation"] == 100 and not capped["authorized"]
    assert reserved["estimate"] == 20 and reserved["reservation"] == 60 and not reserved["authorized"]
    assert stale["estimate"] == 20 and stale["reservation"] == 100
    assert not stale["authorized"] and not stale["claimed"] and not stale["leased"]
    assert all(not row["dispatches"] for row in (capped, stale, reserved))
    assert primary["authorized"] and primary["estimate"] == 20
    assert primary["dispatches"] == [["submission_authorized", "20"]]
    print("PASS only live approved dispatches export prices within their original reservations")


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


class RejectPaidChat(ComputeFixture):
    def json_reply(self, status, payload):
        if payload.get("id") == "completion-partner":
            self.server.started.set()
            assert self.server.release.wait(timeout=12)
            return super().json_reply(429, {"error": {"message": "fixture capacity busy"}})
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


def verify_paid_chat_fallback(gateway, directory, settings, session, account, project, *, repoint=None):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    psql, pg_env, query = database_fixture(directory, settings)
    with ExitStack() as stack:
        profile, servers = stack.enter_context(compute_profile(directory))
        primary = servers["partner"]
        primary.RequestHandlerClass = RejectPaidChat
        primary.started, primary.release = Event(), Event()
        stack.callback(primary.release.set)
        alternate, admitted = "fixture-chat", "fixture-partner"
        catalog_path, bindings_path = Path(profile["catalog"]), Path(profile["bindings"])
        catalog, bindings = json.loads(catalog_path.read_text()), json.loads(bindings_path.read_text())
        for offer in catalog["offers"]:
            if offer["id"] in (alternate, admitted):
                offer["model"] = admitted
                rate = 10_000_000 if offer["id"] == admitted else 5_000_000
                offer["pricing"].update(usd_nanos_per_1000_input_tokens=rate, usd_nanos_per_1000_output_tokens=rate)
        for binding in bindings["bindings"]:
            if binding["name"] == alternate:
                binding["targets"] = [target for target in binding["targets"] if target["id"] == "standby"]
        catalog_path.write_text(json.dumps(catalog))
        bindings_path.write_text(json.dumps(bindings))
        settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog_path),
                        TOKENCRAFT_LOCAL_CHAT_BINDINGS=str(bindings_path))
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))

        def repoint_offer():
            next_offer = next(offer for offer in catalog["offers"] if offer["id"] == alternate)
            next_offer["upstream_model"] = "replacement-local-chat"
            servers["standby"].model = next_offer["upstream_model"]
            catalog_path.write_text(json.dumps(catalog))

        stack.enter_context(service("paid-chat-api", [gateway], directory, settings, lambda: ready(port)))
        principal, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                            method="POST", headers=session,
                            body={"name": "Paid chat fixture", "scopes": ["requests:submit", "requests:read"]})
        auth = {"Authorization": "Bearer " + principal["token"], "Idempotency-Key": "paid-chat-fallback"}
        quote, _ = call(port, f"/v1/quotes/scoped?pinned_offer_id={admitted}", 200, method="POST", headers=auth,
                        body={"model": admitted, "fallback_offer_ids": [alternate], "workload": {
                            "kind": "text", "max_input_tokens": 64, "max_output_tokens": 16}})
        reservation = int(quote["fallback_max_estimated_usd_nanos"])
        assert reservation > 0
        payload = {"quote_id": quote["id"], "input": quote["input"], "pinned_offer_id": admitted,
                   "messages": [{"role": "user", "content": "Paid chat lease fixture"}]}
        if repoint == "admission":
            repoint_offer()
            peer_port = loopback_port()
            peer = dict(settings, API_GATEWAY_PORT=str(peer_port), APP_BASE_URL=f"http://localhost:{peer_port}")
            stack.enter_context(service("paid-chat-new-catalog", [gateway], directory, peer, lambda: ready(peer_port)))
            before, _ = call(peer_port, "/v1/requests", 409, method="POST", headers=auth, body=payload)
            assert before["error"]["code"] == "quote_stale"
            assert query("SELECT count(*) FROM gateway_requests WHERE account_id = :'account'", account=account) == "0"
            print("PASS a signed quote with a changed alternate target was rejected before admission")
            return
        receipt, _ = call(port, "/v1/requests", (202, 409), method="POST", headers=auth, body=payload)
        assert "id" in receipt, receipt.get("error")
        request = {"request": receipt["id"]}
        if repoint == "switch":
            repoint_offer()
        if repoint in (None, "legacy"):
            unapproved = next(offer for offer in catalog["offers"] if offer["id"] not in (alternate, admitted))
            unapproved["id"] += "-updated"
            next_offer = next(offer for offer in catalog["offers"] if offer["id"] == alternate)
            next_offer["pricing"]["usd_nanos_per_1000_output_tokens"] = 4_000_000
            catalog_path.write_text(json.dumps(catalog))
        first_worker = stack.enter_context(service("paid-chat-worker", [gateway], directory, worker,
                                                   lambda: ready(worker_port)))
        assert primary.started.wait(timeout=8), "Expected the paid primary to reach its supplier"
        if repoint == "switch":
            primary.release.set()
            wait_for_status(port, receipt, auth, "failed", 10)
            replay, _ = call(port, "/v1/requests", (200, 202), method="POST", headers=auth, body=payload)
            assert replay["id"] == receipt["id"]
            assert primary.requests == 1 and servers["standby"].requests == 0
            assert query(
                "SELECT r.offer_id, p.upstream_model, p.error_code, jsonb_array_length(p.route_retries) "
                "FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
                "WHERE r.id = :'request'", **request,
            ) == f"{admitted}|partner-chat|provider_rate_limited|0"
            print("PASS a repointed offer stayed unsent after definitive rejection and replay kept the original receipt")
            return

        # The scheduler can switch routes while this lock blocks the alternate's send.
        with subprocess.Popen([*psql, "-v", f"account={account}"], cwd=directory, env=pg_env,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as holder:
            holder.stdin.write("BEGIN;\nSELECT pg_advisory_xact_lock("
                               "hashtextextended('gateway_dispatch_boundary:' || :'account', 0));\nSELECT 'held';\n")
            holder.stdin.flush()
            assert holder.stdout.readline().strip() == ""
            assert holder.stdout.readline().strip() == "held"
            try:
                primary.release.set()
                eventually(lambda: query(
                    "SELECT r.chat_submission_pending AND r.provider_submit_started_at IS NULL "
                    "AND r.billable_dispatch_at < r.dispatched_at AND p.route_retries->-1->>'kind' = 'offer_fallback' "
                    "FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
                    "WHERE r.id = :'request'", **request,
                ) == "t", "the unsent alternate with previous paid dispatch evidence", timeout=8)
                first_worker.kill()
                first_worker.wait(timeout=5)
            finally:
                holder.stdin.close()
                assert holder.wait(timeout=5) == 0
        assert primary.requests == 1 and servers["standby"].requests == 0

        def set_paused(revision, paused):
            call(port, f"/v1/operations/dispatch?account_id={account}", 200, method="PUT", headers=session,
                 body={"expected_revision": revision, "pause_all": paused, "paused_providers": []})

        set_paused(0, True)
        saved_state = ("SELECT md5(p.request_payload), r.created_at, r.quote->>'expires_at', "
                       "r.billable_dispatch_at, r.budget_reserved_usd_nanos FROM gateway_requests r "
                       "JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = :'request'")
        retained = query(saved_state, **request)
        assert retained.split("|")[0] and int(retained.rsplit("|", 1)[-1]) == reservation
        if repoint == "send":
            repoint_offer()
        if repoint == "legacy":
            # A previously switched request still has its exact active target in the run row.
            query("UPDATE gateway_provider_runs SET approved_fallback_targets = NULL WHERE request_id = :'request'", **request)
        query("UPDATE gateway_provider_runs SET lease_until = clock_timestamp() - interval '1 second' "
              "WHERE request_id = :'request'", **request)
        stack.enter_context(service("paid-chat-replacement", [gateway], directory, worker, lambda: ready(worker_port)))
        wait_for_status(port, receipt, auth, "queued", 8)
        assert query(saved_state, **request) == retained
        replay, _ = call(port, "/v1/requests", (200, 202), method="POST", headers=auth, body=payload)
        assert replay["id"] == receipt["id"]
        set_paused(1, False)
        wait_for_status(port, receipt, auth, "failed" if repoint == "send" else "succeeded", 10)
        events = query(
            "SELECT string_agg(data->>'provider', ',' ORDER BY sid) FROM gateway_export_events "
            "WHERE request_id = :'request' AND event_type = 'request.dispatched'", **request,
        )
        assert primary.requests == 1
        if repoint == "send":
            assert servers["standby"].requests == 0 and events == "openrouter"
            assert query(
                "SELECT r.offer_id, p.error_code, r.provider_submit_started_at IS NULL "
                "FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
                "WHERE r.id = :'request'", **request,
            ) == f"{admitted}|provider_fallback_offer_unavailable|t"
            failure, _ = call(port, receipt["status_url"], 200, headers=auth)
            assert failure["quote"]["selected_offer_id"] == admitted
            assert "replacement-local-chat" not in json.dumps(failure)
            print("PASS a catalog change left the switched alternate unsent and preserved the original admission")
            return
        result, _ = call(port, receipt["status_url"] + "/result", 200, headers=auth)
        assert result["result"]["text"] == "standby"
        assert servers["standby"].requests == 1 and events == "openrouter,self_hosted"
        current, _ = call(port, receipt["status_url"], 200, headers=auth)
        assert "approved_fallback_targets" not in json.dumps(current)
        if repoint == "legacy":
            print("PASS a previously switched alternate without a new approval map could recover its exact target")
        else:
            print("PASS an approved alternate recovered its receipt and reservation after a qualifying rate and unrelated catalog change")


def verify_provider_lock_contention(gateway, directory, settings, session, account, project, *, lane):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    psql, pg_env, query = database_fixture(directory, settings)
    connector = Connector()
    bindings = directory / "claim-connectors.json"
    bindings.write_text(json.dumps({"version": 1, "bindings": [{
        "name": "example", "revision": "claim-fixture", "origin": f"http://{HOST}:{connector.server_port}/",
        "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE",
    }]}))
    settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(ROOT / "examples/connector/catalog.json"),
                    TOKENCRAFT_CONNECTORS=str(bindings), TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=connector.token)
    settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
    worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))

    with ExitStack() as services:
        services.enter_context(serve(connector))
        services.enter_context(service("claim-api", [gateway], directory, settings, lambda: ready(port)))
        principal, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                            method="POST", headers=session, body={"name": "Claim lock fixture", "scopes": [
                                "requests:submit", "requests:read",
                            ]})
        auth = {"Authorization": f"Bearer {principal['token']}"}

        def admit():
            return call(port, "/v1/image", 202, method="POST", headers={**auth, "Idempotency-Key": token_hex(16)},
                        body={"model": "example_image", "task": "text_to_image", "prompt": "Claim lock fixture",
                              "count": 1, "aspect_ratio": "1:1"})[0]

        held, healthy = admit(), admit()
        if lane == "queue expiry":
            query("""
                UPDATE gateway_requests SET created_at = statement_timestamp() - interval '16 minutes'
                WHERE id IN (:'held', :'healthy')
            """, held=held["id"], healthy=healthy["id"])
        elif lane != "submission":
            # Seed two acknowledged jobs that are either ready to poll or past their deadline.
            query("""
                UPDATE gateway_requests SET dispatched_at = statement_timestamp() - interval '4 seconds'
                WHERE id IN (:'held', :'healthy');
                UPDATE gateway_provider_runs SET request_payload = NULL, upstream_handle = request_id,
                    accepted_at = statement_timestamp() - interval '4 seconds', queue_state = 'in_queue',
                    poll_after = statement_timestamp() - CASE WHEN request_id = :'held'
                        THEN interval '3 seconds' ELSE interval '2 seconds' END,
                    poll_deadline = statement_timestamp() + :'deadline'::interval
                WHERE request_id IN (:'held', :'healthy')
            """, held=held["id"], healthy=healthy["id"],
                 deadline="-1 second" if lane == "poll expiry" else "1 minute")
            if lane != "poll expiry":
                with connector.lock:
                    connector.jobs.update([held["id"], healthy["id"]])
            if lane == "saturated polling":
                # Only the full search reaches the two live requests behind the terminal rows.
                query("""
                    WITH fillers AS (
                        INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                            intent_digest, model, offer_id, provider, adapter, quote, estimated_usd_nanos,
                            dispatched_at, succeeded_at)
                        SELECT 'req_' || lpad(n::text, 26, '0'), r.account_id, r.project_id, 'claim-filler',
                            encode(sha256(convert_to(n::text, 'UTF8')), 'hex'),
                            r.intent_digest, r.model, r.offer_id, r.provider, r.adapter, r.quote, 0,
                            statement_timestamp() - interval '12 seconds', statement_timestamp() - interval '2 seconds'
                        FROM gateway_requests r CROSS JOIN generate_series(1, 1024) n WHERE r.id = :'healthy'
                        RETURNING id
                    )
                    INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, upstream_handle,
                        accepted_at, poll_after, poll_deadline, queue_state)
                    SELECT f.id, p.binding_digest, p.upstream_model, f.id,
                        statement_timestamp() - interval '11 seconds', statement_timestamp() - interval '10 seconds',
                        statement_timestamp() + interval '1 minute', 'in_queue'
                    FROM fillers f CROSS JOIN gateway_provider_runs p WHERE p.request_id = :'healthy'
                """, healthy=healthy["id"])

        status, expiry_code = {
            "queue expiry": ("failed", "queued_payload_expired"),
            "poll expiry": ("awaiting_reconciliation", "provider_poll_deadline"),
        }.get(lane, ("succeeded", None))
        with hold_provider_row(psql, directory, pg_env, held["id"]) as holder:
            services.enter_context(service("claim-worker", [gateway], directory, worker,
                                           lambda: call(worker_port, "/ready", (200, 503))[0] is not None))
            try:
                wait_for_status(port, healthy, auth, status, 5)
            except AssertionError as error:
                blocked = query("SELECT EXISTS (SELECT 1 FROM pg_stat_activity "
                                "WHERE :'holder'::integer = ANY(pg_blocking_pids(pid)))", holder=holder)
                raise AssertionError(f"{lane} peer request stalled with the provider row held. Lock wait was {blocked}.") from error
            eventually(lambda: call(worker_port, "/ready", (200, 503))[0]["ready"],
                       "the worker to remain ready with the provider row locked", timeout=5)
            if expiry_code is None:
                assert query("SELECT lease_until IS NULL FROM gateway_provider_runs WHERE request_id = :'held'",
                             held=held["id"]) == "t"
            else:
                assert query("SELECT error_code IS NULL FROM gateway_provider_runs WHERE request_id = :'held'",
                             held=held["id"]) == "t"
        wait_for_status(port, held, auth, status, 5)
        if expiry_code is not None:
            assert query("""
                SELECT count(*) FROM gateway_provider_runs
                WHERE request_id IN (:'held', :'healthy') AND error_code = :'error'
            """, held=held["id"], healthy=healthy["id"], error=expiry_code) == "2"
            with connector.lock:
                assert all(connector.jobs[receipt["id"]] == 0 for receipt in (held, healthy))
            print(f"PASS {lane} skipped the locked provider row and expired both jobs without a submission")
            return
        with connector.lock:
            assert all(connector.jobs[receipt["id"]] == 1 for receipt in (held, healthy))
        print(f"PASS {lane} skipped the locked provider row, completed independent work, and resumed without a duplicate send")


def verify_retention_contention(gateway, directory, settings, session, account, project, *, lane):
    psql, pg_env, query = database_fixture(directory, settings)
    stream = lane == "chat stream cleanup"
    history = lane in ("retained content expiry", "retained metadata expiry")
    held, peer = (f"req_{index:026d}" for index in (1, 2))
    query("""
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest,
            model, offer_id, provider, adapter, quote, estimated_usd_nanos, dispatched_at, succeeded_at, uncertain_at
        )
        SELECT id, :'account', :'project', 'retention-lock-fixture', encode(sha256(convert_to(id, 'UTF8')), 'hex'),
               repeat('a', 64), 'fixture', 'fixture', 'self_hosted', 'openai_compatible_chat', '{}', 0,
               now() - interval '3 hours',
               CASE WHEN NOT :'stream'::boolean THEN now() - interval '2 hours' END,
               CASE WHEN :'stream'::boolean THEN now() - interval '2 hours' END
        FROM (VALUES (:'held'), (:'peer')) requests(id);
        INSERT INTO gateway_provider_runs (
            request_id, binding_digest, upstream_model, response_payload, result_expires_at, stream_cleanup_at
        )
        SELECT id, repeat('a', 64), 'fixture',
               CASE WHEN NOT :'stream'::boolean THEN decode('aa', 'hex') END,
               CASE WHEN NOT :'stream'::boolean THEN now() - interval '1 hour' END,
               CASE WHEN :'stream'::boolean THEN now() - interval '1 hour' END
        FROM gateway_requests WHERE id IN (:'held', :'peer');
        INSERT INTO gateway_chat_deltas (request_id, ordinal, payload, stored_at)
        SELECT id, 1, decode(repeat('aa', 29), 'hex'), now() - interval '2 hours'
        FROM gateway_requests WHERE id IN (:'held', :'peer')
    """, account=account, project=project, held=held, peer=peer, stream=str(stream))
    if history:
        query("""
            INSERT INTO gateway_content_history (request_id, target, input, archive_at, expires_at)
            SELECT id, repeat('b', 64), decode('aa', 'hex'), now() - interval '2 hours', now() - interval '1 hour'
            FROM gateway_requests WHERE id IN (:'held', :'peer')
        """, held=held, peer=peer)

    def cleaned(request):
        return query("""
            SELECT NOT EXISTS (SELECT 1 FROM gateway_chat_deltas d WHERE d.request_id = r.id)
               AND p.response_payload IS NULL AND p.stream_cleanup_at IS NULL
               AND ((r.content_removed_at IS NULL) = :'stream'::boolean)
               AND (c.request_id IS NULL OR (c.input IS NULL AND c.purge_requested_at = r.content_removed_at))
            FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
            LEFT JOIN gateway_content_history c ON c.request_id = r.id
            WHERE r.id = :'request'
        """, request=request, stream=str(stream)) == "t"

    port = loopback_port()
    worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(port))
    with ExitStack() as services:
        with hold_provider_row(psql, directory, pg_env, held, history=lane == "retained metadata expiry") as holder:
            services.enter_context(service("retention-worker", [gateway], directory, worker,
                                           lambda: call(port, "/ready", (200, 503))[0] is not None))
            try:
                eventually(lambda: cleaned(peer), f"{lane} to clean up the independent request", timeout=5)
            except RuntimeError as error:
                blocked = query("SELECT EXISTS (SELECT 1 FROM pg_stat_activity "
                                "WHERE :'holder'::integer = ANY(pg_blocking_pids(pid)))", holder=holder)
                raise AssertionError(f"{lane} stalled on the held row. Lock wait was {blocked}.") from error
            assert not cleaned(held)
        eventually(lambda: cleaned(held), f"{lane} to clean up the released request", timeout=5)
    print(f"PASS {lane} cleaned up independent content and resumed the held request after release")


def verify_maintenance_isolation(gateway, directory, settings, session, account, project):
    port = loopback_port()
    psql, pg_env, query = database_fixture(directory, settings)
    worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(port))
    request = f"req_{1:026d}"
    query("""
        INSERT INTO gateway_queue_cooldowns (account_id, project_id, binding_digest, upstream_model, available_after)
        VALUES (:'account', :'project', repeat('a', 64), 'fixture', now() - interval '1 minute');
        INSERT INTO gateway_webhook_cooldowns (receiver_digest, available_after)
        VALUES (sha256(convert_to('maintenance fixture', 'UTF8')), now() - interval '1 minute')
    """, account=account, project=project)

    def maintenance_waiting():
        return query("""
            SELECT EXISTS (SELECT 1 FROM pg_locks
                WHERE relation = 'gateway_queue_cooldowns'::regclass AND mode = 'RowExclusiveLock' AND NOT granted)
        """) == "t"

    with ExitStack() as services:
        lock = "LOCK TABLE gateway_queue_cooldowns IN SHARE MODE;"
        with hold_database_locks(psql, directory, pg_env, lock):
            process = services.enter_context(service("maintenance-worker", [gateway], directory, worker,
                                                     lambda: call(port, "/ready", (200, 503))[0] is not None))
            eventually(maintenance_waiting, "cooldown cleanup to wait on the held table", timeout=6)
            query("""
                INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest, intent_digest,
                    model, offer_id, provider, adapter, quote, mock_latency_ms, estimated_usd_nanos)
                VALUES (:'request', :'account', :'project', 'maintenance-fixture', repeat('b', 64), repeat('c', 64),
                        'fixture', 'fixture', 'mock', 'mock', '{}', 100, 0)
            """, request=request, account=account, project=project)
            try:
                eventually(lambda: query("SELECT succeeded_at IS NOT NULL FROM gateway_requests WHERE id = :'request'",
                                         request=request) == "t", "the mock request to finish", timeout=6)
            except RuntimeError as error:
                raise AssertionError(f"The request queue stalled during cooldown cleanup. Lock wait: {maintenance_waiting()}.") from error
            eventually(lambda: query("SELECT NOT EXISTS (SELECT 1 FROM gateway_webhook_cooldowns)") == "t",
                       "the independent webhook cooldown cleanup", timeout=5)
            assert call(port, "/ready", 200)[0]["ready"]
        eventually(lambda: query("SELECT NOT EXISTS (SELECT 1 FROM gateway_queue_cooldowns)") == "t",
                   "the released provider cooldown cleanup", timeout=5)
        with hold_database_locks(psql, directory, pg_env, lock):
            eventually(maintenance_waiting, "cooldown cleanup to wait during shutdown", timeout=6)
            process.terminate()
            assert process.wait(timeout=4) == 0
    print("PASS a blocked maintenance step left request processing ready and allowed later cleanup to finish")
    print("PASS the worker drained while the maintenance lock was still held")


def verify(gateway, directory, settings, session, account, project):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    psql, pg_env, query = database_fixture(directory, settings)
    verify_fallback_price_authorization(directory, psql, pg_env, account, project)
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
        with hold_provider_row(psql, directory, pg_env, receipt["id"]) as holder:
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
        alternate = submit("boundary_image", key="lease-before-alternate-send", prompt="Healthy follow-on")
        ids = {"pending": pending["id"], "aged": aged["id"], "sent": sent["id"], "retry": retry["id"],
               "alternate": alternate["id"]}
        with hold_routing_policies(psql, directory, pg_env):
            query("DELETE FROM gateway_queue_cooldowns WHERE project_id = :'project' "
                  "AND upstream_model = 'restart-retry-image'", project=project)
            set_paused(False)
            eventually(lambda: query(
                "SELECT count(*) FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id "
                "WHERE r.id IN (:'pending', :'aged', :'retry', :'alternate') AND r.guarded_dispatch_at = r.dispatched_at "
                "AND (r.connector_submit_started_at IS NULL OR r.connector_submit_started_at < r.dispatched_at) "
                "AND p.lease_until > clock_timestamp()", **ids,
            ) == "4", "all pre-submission claims", timeout=5)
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
        # Seed the persisted state of an approved alternative claimed after a
        # definitive rejection. Its current send marker is empty, but the
        # submitted primary left a billable boundary.
        query("UPDATE gateway_requests SET billable_dispatch_at = created_at, "
              "budget_reserved_usd_nanos = estimated_usd_nanos + 1, "
              "quote = jsonb_set(quote, '{input,fallback_offer_ids}', '[\"boundary_image\"]') "
              "WHERE id = :'alternate'", **ids)
        query("UPDATE gateway_provider_runs SET route_retries = jsonb_build_array(jsonb_build_object("
              "'kind', 'offer_fallback', 'at', clock_timestamp(), 'decision', "
              "jsonb_build_object('next_offer_id', 'boundary_image'))) WHERE request_id = :'alternate'", **ids)
        query("UPDATE gateway_provider_runs SET lease_until = clock_timestamp() - interval '1 second' "
              "WHERE request_id IN (:'pending', :'aged', :'sent', :'retry', :'alternate')", **ids)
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
        wait_for_status(port, alternate, auth, "queued", 8)
        assert query(
            "SELECT r.dispatched_at IS NULL AND r.connector_submit_started_at IS NULL "
            "AND r.billable_dispatch_at = r.created_at AND r.budget_reserved_usd_nanos = r.estimated_usd_nanos + 1 "
            "AND p.lease_until IS NULL AND p.request_payload IS NOT NULL AND jsonb_array_length(p.route_retries) = 1 "
            "FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = :'alternate'",
            **ids,
        ) == "t", "Recovery must keep the alternate payload, the primary billable boundary, and the fallback budget"
        query("UPDATE gateway_requests SET canceled_at = clock_timestamp() WHERE id = :'alternate'", **ids)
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
                "pending": 1, "aged": 0, "sent": 1, "retry": 2, "alternate": 0,
            }
        print("PASS expired leases recovered initial, retry, and fallback claims, expired an aged claim, "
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
    for lane in ("submission", "polling", "saturated polling", "queue expiry", "poll expiry"):
        with TemporaryDirectory(prefix="tokencraft-provider-lock-") as directory:
            rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                     verification=partial(verify_provider_lock_contention, lane=lane))
    for lane in ("result expiry", "retained content expiry", "retained metadata expiry", "chat stream cleanup"):
        with TemporaryDirectory(prefix="tokencraft-retention-lock-") as directory:
            rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                     verification=partial(verify_retention_contention, lane=lane))
    with TemporaryDirectory(prefix="tokencraft-maintenance-lock-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                 verification=verify_maintenance_isolation)
    with TemporaryDirectory(prefix="tokencraft-chat-lease-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                 verification=verify_chat_recovery)
    for repoint in (None, "admission", "switch", "send", "legacy"):
        with TemporaryDirectory(prefix="tokencraft-paid-chat-fallback-") as directory:
            rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                     verification=partial(verify_paid_chat_fallback, repoint=repoint))


if __name__ == "__main__":
    main()
