"""Exercise a published workflow contract with disposable gateway and delivery worker processes."""

import argparse
from base64 import b64decode, b64encode, urlsafe_b64encode
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing, contextmanager
from datetime import datetime, timedelta, timezone
from hashlib import sha256
import hmac
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
from queue import Queue
import re
from secrets import token_hex
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep, time
from urllib.parse import parse_qs, urlencode, urlsplit

from postgres_tools import hold_database_locks, postgres_bin


ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / ".github/fixtures/container"
MEDIA = ROOT / "plugins/tools/media"
MONITOR = ROOT / "deploy/monitoring"
HOST = "127.0.0.1"
MCP_FIXTURE_CLIENT = "workflow-smoke"
CALLER_TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
CALLER_SPAN_ID = "00f067aa0ba902b7"
CALLER_CONTEXT = {
    "traceparent": f"00-{CALLER_TRACE_ID}-{CALLER_SPAN_ID}-01",
    "tracestate": "fixture=private",
    "baggage": "customer=private",
}


def loopback_port():
    with socket.socket() as listener:
        listener.bind((HOST, 0))
        return listener.getsockname()[1]


def command(*args, cwd, env, stdin=None):
    result = subprocess.run(args, cwd=cwd, env=env, input=stdin, capture_output=True, text=True, timeout=30)
    if result.returncode:
        raise RuntimeError(f"{Path(args[0]).name} failed: {result.stderr.strip()}")
    return result.stdout.strip()


def call(port, path, expected, *, method="GET", body=None, headers=None,
         max_bytes=2 * 1024 * 1024, timeout=5):
    statuses = (expected,) if isinstance(expected, int) else expected
    fields = {"Origin": f"http://localhost:{port}", **(headers or {})}
    if body is not None and not isinstance(body, bytes):
        fields["Content-Type"] = "application/json"
        body = json.dumps(body).encode()
    connection = HTTPConnection(HOST, port, timeout=timeout)
    try:
        connection.request(method, path, body, fields)
        result = connection.getresponse()
        if result.status not in statuses:
            raise RuntimeError(f"{method} {path.split('?')[0]} returned {result.status}, expected {expected}")
        data = result.read(max_bytes + 1)
        if len(data) > max_bytes:
            raise RuntimeError("The fixture response exceeded the expected size")
        if result.headers.get_content_type() == "application/json":
            data = json.loads(data)
        return data, result.headers
    finally:
        connection.close()


def provider_traceparent(port, request_id, auth):
    document, _ = call(port, f"/v1/requests/{request_id}/trace/otlp", 200, headers=auth)
    root = document["resourceSpans"][0]["scopeSpans"][0]["spans"][0]
    assert root["traceId"] != CALLER_TRACE_ID
    assert root["links"] == [{"traceId": CALLER_TRACE_ID, "spanId": CALLER_SPAN_ID}]
    return f"00-{root['traceId']}-{root['spanId']}-01"


def assert_private_response(headers):
    assert headers.get_all("Cache-Control", []) == ["private, no-store"], headers


def verify_cache_policy(port, session, account, project):
    for path, status, headers in (
        ("/v1/auth/me", 200, session),
        ("/v1/auth/me", 401, None),
        ("/v1/auth/sessions", 200, session),
        ("/v1/accounts", 200, session),
        ("/v1/user/audit_logs", 200, session),
        (f"/v1/usage?account_id={account}&project_id={project}", 200, session),
        ("/v1/not-a-route", 404, session),
    ):
        _, response = call(port, path, status, headers=headers)
        assert_private_response(response)
    for path in ("/openapi.json", "/v1/schemas/primitives"):
        _, response = call(port, path, 200)
        assert response.get_all("Cache-Control", []) == ["public, max-age=300"], response
    print("PASS session, audit, usage and errors are non-storable while public schema documents retain their TTL")



@contextmanager
def backpressure_api(gateway, directory, settings):
    # API-only mode holds an admitted connector job without contacting a supplier.
    catalog = json.loads(Path(settings["TOKENCRAFT_CORE_CATALOG"]).read_bytes())
    image = next(offer for offer in catalog["offers"] if offer["id"] == "runtime_image")
    image.pop("mock_latency_ms")
    image.update(adapter="connector_queue", local_binding="backpressure", upstream_model="fixture-image")
    catalog_file = directory / "backpressure-catalog.json"
    catalog_file.write_text(json.dumps(catalog))
    bindings_file = directory / "backpressure-connectors.json"
    bindings_file.write_text(json.dumps({"version": 1, "bindings": [{
        "name": "backpressure", "revision": "fixture",
        "origin": f"http://{HOST}:{loopback_port()}/", "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_BACKPRESSURE",
    }]}))
    settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog_file),
                    TOKENCRAFT_CONNECTORS=str(bindings_file), TOKENCRAFT_CONNECTOR_TOKEN_BACKPRESSURE=token_hex(32))
    port = int(settings["API_GATEWAY_PORT"])
    with service("backpressure-api", [gateway], directory, settings, lambda: ready(port)):
        yield port


def verify_admission_backpressure(port):
    session, account, project = provision(port)
    policy = f"/v1/routing-policy?account_id={account}&project_id={project}"
    call(port, policy, 200, method="PUT", headers=session, body={
        "expected_revision": 0, "policy": {"active_request_limits": {"total": 1}},
    })
    principal, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}",
                        201, method="POST", headers=session, body={
        "name": "Active work limit fixture",
        "scopes": ["requests:submit", "requests:read", "requests:cancel", "usage:read"],
    })
    bearer = {"Authorization": "Bearer " + principal["token"]}
    image = {"model": "runtime_image", "task": "text_to_image", "prompt": "Synthetic queue fixture",
             "aspect_ratio": "4:3", "count": 1}
    quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=bearer, body={
        "model": image["model"], "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
    })

    def submit(path, body, key, status):
        return call(port, path, status, method="POST", body=body,
                    headers={**bearer, "Idempotency-Key": key})

    def cancel(receipt):
        canceled, _ = call(port, f"/v1/requests/{receipt['id']}/cancel", 200,
                           method="POST", headers=bearer, body={})
        assert canceled["status"] == "canceled"
        return canceled

    first_key, retry_key = token_hex(16), token_hex(16)
    first, _ = submit("/v1/image", image, first_key, 202)
    chat = {"model": "fixture-chat", "messages": [{"role": "user", "content": image["prompt"]}],
            "max_completion_tokens": 8}
    responses = {"model": "fixture-chat", "input": image["prompt"], "max_output_tokens": 8}
    quoted = {"quote_id": quote["id"], "input": quote["input"], "image_prompt": image["prompt"]}
    for path, body, key in (
        ("/v1/image", image, retry_key), ("/v1/requests", quoted, token_hex(16)),
        ("/v1/chat/completions", chat, token_hex(16)), ("/v1/responses", responses, token_hex(16)),
    ):
        denied, response = submit(path, body, key, 429)
        assert denied["error"]["code"] == "active_request_limit", (path, denied)
        assert response.get_all("Retry-After") == ["1"], (path, response)
        assert_private_response(response)

    assert submit("/v1/image", image, first_key, 200)[0] == first
    assert cancel(first) == cancel(first)
    second, _ = submit("/v1/image", image, retry_key, 202)
    assert first["id"] != second["id"] and submit("/v1/image", image, retry_key, 200)[0] == second
    history, _ = call(port, "/v1/requests", 200, headers=bearer)
    assert {row["id"] for row in history["requests"]} == {first["id"], second["id"]}
    cancel(second)
    print("PASS four admission styles return a non-storable 429 with Retry-After and rejected work can retry once capacity frees")


def ready(port):
    return call(port, "/ready", 200)[0]["ready"] is True


class StartupAddressInUse(RuntimeError):
    """The fixture process exited before readiness because its listener could not bind."""


@contextmanager
def service(name, args, directory, env, probe, *, shutdown=signal.SIGTERM):
    with (directory / f"{name}.log").open("w+") as log:
        child = subprocess.Popen(args, cwd=directory, env=env, stdin=subprocess.DEVNULL,
                                 stdout=log, stderr=subprocess.STDOUT)
        try:
            deadline = monotonic() + 30
            while child.poll() is None and monotonic() < deadline:
                try:
                    if probe():
                        break
                except (OSError, RuntimeError):
                    pass
                sleep(0.1)
            else:
                if child.poll() not in (None, 0):
                    log.seek(0)
                    if any(line.startswith("Error: Address already in use (os error ") for line in log):
                        raise StartupAddressInUse(f"{name} could not bind its listener")
                raise RuntimeError(f"{name} failed to become ready")
            yield child
        except Exception:
            log.seek(0)
            print(log.read()[-6000:], file=sys.stderr)
            raise
        finally:
            if child.poll() is None:
                child.send_signal(shutdown)
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()


@contextmanager
def setup_api(gateway, directory, settings):
    auth = {"Authorization": "Bearer " + settings["TOKENCRAFT_CAPACITY_TOKEN"]}

    def fixture_ready(port):
        if not ready(port):
            return False
        capacity, _ = call(port, "/internal/capacity", 200, headers=auth)
        return capacity["role"] == "api" and capacity["ready"] is True

    with ExitStack() as stack:
        for attempt in range(3):
            port = loopback_port()
            config = dict(settings, APP_BASE_URL=f"http://localhost:{port}", API_GATEWAY_PORT=str(port))
            try:
                stack.enter_context(service(f"setup-api-{port}", [gateway], directory, config, lambda: fixture_ready(port)))
            except StartupAddressInUse:
                if attempt == 2:
                    raise
                continue
            break
        yield port, config


def provision(port, *, origin=None, email=None, password=None):
    origin_header = {} if origin is None else {"Origin": origin}
    _, headers = call(port, "/v1/auth/signup", 201, method="POST", body={
        "email": email or f"workflow-smoke-{token_hex(8)}@example.test",
        "password": password or token_hex(24),
        "display_name": "Workflow contract fixture",
    }, headers=origin_header)
    session = {**origin_header, "Cookie": headers["Set-Cookie"].split(";", 1)[0]}
    accounts, _ = call(port, "/v1/accounts", 200, headers=session)
    account = accounts["accounts"][0]["account_id"]
    project, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST",
                      body={"name": "Workflow contract check"}, headers=session)
    return session, account, project["id"]


def wait_for_run(port, receipt, headers):
    deadline = monotonic() + 20
    while monotonic() < deadline:
        state, result_headers = call(port, receipt["status_url"], 200, headers=headers)
        if state["status"] == "succeeded":
            break
        if state["status"] in ("failed", "canceled", "expired"):
            raise RuntimeError(f"Workflow reached {state['status']}")
        sleep(0.2)
    else:
        raise RuntimeError("Workflow did not complete before the deadline")
    return state, result_headers


def verify_output(port, receipt, headers, digest, size):
    state, result_headers = wait_for_run(port, receipt, headers)
    output = state["outputs"]["fingerprint"]
    path, separator, query = receipt["status_url"].partition("?")
    assert output == {
        "type": "media", "kind": "metadata", "download_url": f"{path}/outputs/fingerprint{separator}{query}",
    }
    record, response = call(port, output["download_url"], 200, headers=headers)
    assert response.get_content_type() == "application/json"
    assert record == {"content_type": "image/png", "size_bytes": size, "sha256": digest}
    return state, result_headers


def verify_json_response(spec, operation, code, payload, headers, expected_headers=()):
    response = operation["responses"][str(code)]
    if "$ref" in response:
        response = spec["components"]["responses"][response["$ref"].rsplit("/", 1)[1]]
    schema = response["content"]["application/json"]["schema"]
    if "$ref" in schema:
        schema = spec["components"]["schemas"][schema["$ref"].rsplit("/", 1)[1]]
    assert set(schema["required"]) <= payload.keys()
    for field in expected_headers:
        assert field in response["headers"] and headers[field]


@contextmanager
def begin_upload(port, path, headers, size):
    # The interim response confirms the server started reading this upload.
    connection = HTTPConnection(HOST, port, timeout=5)
    try:
        connection.putrequest("POST", path)
        for name, value in headers.items():
            connection.putheader(name, value)
        connection.putheader("Content-Length", str(size))
        connection.putheader("Expect", "100-continue")
        connection.endheaders()
        with connection.sock.makefile("rb", buffering=0) as interim:
            assert interim.readline().split()[1:2] == [b"100"]
            assert interim.readline() == b"\r\n"
        yield connection
    finally:
        connection.close()


def verify_upload_capacity(port, path, spec, operation, auth, file_headers, png, receipt):
    headers = {**auth, **file_headers}
    with begin_upload(port, path, headers, len(png)) as first, begin_upload(port, path, headers, len(png)) as second:
        error, response = call(port, path, 503, method="POST", body=png, headers=headers)
        verify_json_response(spec, operation, 503, error, response, expected_headers=("Retry-After",))
        assert error["error"]["code"] == "service_unavailable" and int(response["Retry-After"]) > 0
        call(port, path, 401, method="POST", body=png, headers=file_headers)
        for connection in (first, second):
            connection.send(png)
            with connection.getresponse() as completed:
                assert completed.status == 201 and json.load(completed) == receipt
    retried, _ = call(port, path, 201, method="POST", body=png, headers=headers)
    assert retried == receipt
    print("PASS two authenticated upload slots, retry hint, and stable replay after capacity frees")


def verify_run_capacity(port, peer, path, spec, body, original, rotated):
    initial = {**original, "Idempotency-Key": token_hex(16)}
    first, _ = call(port, path, 202, method="POST", body=body, headers=initial)
    attempts = [{**auth, "Idempotency-Key": token_hex(16)} for auth in (original, rotated)]
    with ThreadPoolExecutor(max_workers=2) as threads:
        pending = [threads.submit(call, target, path, (202, 429), method="POST", body=body, headers=headers)
                   for target, headers in zip((port, peer), attempts)]
        responses = [future.result() for future in pending]
    (denied,) = [index for index, (payload, _) in enumerate(responses) if "error" in payload]
    error, response = responses[denied]
    verify_json_response(spec, spec["paths"][path]["post"], 429, error, response, expected_headers=("Retry-After",))
    assert error["error"]["code"] == "active_request_limit" and int(response["Retry-After"]) > 0
    assert responses[1 - denied][0]["id"] != first["id"]

    replay, _ = call(peer, path, 200, method="POST", body=body, headers={**initial, **rotated})
    assert replay == {**first, "replayed": True}
    call(peer, first["status_url"] + "/cancel", 204, method="POST", headers=rotated)
    retried, _ = call(port, path, 202, method="POST", body=body, headers=attempts[denied])
    assert retried["replayed"] is False
    print("PASS two active runs across API replicas and keys, receipt replay at capacity, and admission after cancellation")
    return first["id"]


def queue_count(report, kind):
    return sum(row["count"] for row in report["queues"] if row["kind"] == kind)


def verify_workflow_operations(port, session, auth, query, project, sibling_project):
    path = "/v1/operations/queues" + query
    in_project, _ = call(port, path + f"&project_id={project}", 200, headers=session)
    organization, _ = call(port, path, 200, headers=session)
    sibling, _ = call(port, path + f"&project_id={sibling_project}", 200, headers=session)
    call(port, path, 401, headers=auth)
    workflows = in_project["workflows"]
    assert workflows == organization["workflows"]
    assert workflows["queued"]["count"] == workflows["due_queued"] == 2
    assert workflows["queued"]["oldest_at"] <= in_project["observed_at"]
    assert workflows["running"] == workflows["reconciling"] == {"count": 0, "oldest_at": None}
    assert workflows["overdue"] == 0
    outcomes = workflows["outcomes"]
    assert outcomes["sampled"] == 3 and outcomes["sample_limit"] == 5000
    assert outcomes["succeeded"] == outcomes["timing_samples"] == 2 and outcomes["canceled"] == 1
    assert outcomes["failed"] == outcomes["expired"] == 0 and outcomes["p95_succeeded_ms"] >= 0
    assert sibling["workflows"]["outcomes"]["sampled"] == 0
    assert sibling["workflows"]["queued"] == {"count": 0, "oldest_at": None}
    assert queue_count(in_project, "webhook_pending") == queue_count(organization, "webhook_pending") == 1
    assert queue_count(sibling, "webhook_pending") == 0
    print("PASS scoped operations shows workflow pressure, bounded outcomes, and pending app deliveries")


class WebhookReceiver(BaseHTTPRequestHandler):
    def do_POST(self):
        event = {key.lower(): value for key, value in self.headers.items()}
        body = self.rfile.read(int(event["content-length"]))
        event_id = event["webhook-id"]
        first = event_id not in self.server.seen
        self.server.seen.add(event_id)
        self.server.received.put((event, body))
        self.send_response(503 if first else 204)
        self.end_headers()

    def log_message(self, *_):
        pass


@contextmanager
def webhook_receiver():
    with HTTPServer((HOST, 0), WebhookReceiver) as server:
        server.seen = set()
        server.received = Queue()
        listener = Thread(target=server.serve_forever)
        listener.start()
        try:
            yield server
        finally:
            server.shutdown()
            listener.join()


def verify_signed_delivery(
    port, listing, query, session, receiver, subscription, event_type, data, *, expected_payload=None,
):
    secret = b64decode(subscription["signing_secret"].removeprefix("whsec_"))
    original = None
    for _ in range(2):
        headers, raw = receiver.received.get(timeout=10)
        if expected_payload is not None:
            assert raw == expected_payload
        notice = json.loads(raw)
        event_id = headers["webhook-id"]
        timestamp = headers["webhook-timestamp"]
        signed = f"{event_id}.{timestamp}.".encode() + raw
        expected = "v1," + b64encode(hmac.digest(secret, signed, sha256)).decode()
        assert abs(time() - int(timestamp)) < 60 and hmac.compare_digest(expected, headers["webhook-signature"])
        assert notice["id"] == event_id and notice["type"] == event_type and notice["schema_version"] == 1
        assert notice["data"] == data
        assert original is None or original == (event_id, raw)
        original = (event_id, raw)
    detail_path = listing + f"/{event_id}" + query
    until = monotonic() + 5
    while monotonic() < until:
        detail, _ = call(port, detail_path, 200, headers=session)
        delivery = detail["delivery"]
        if delivery["state"] == "delivered":
            break
        sleep(0.1)
    else:
        raise RuntimeError("Signed webhook delivery was not recorded")
    assert delivery["event_type"] == event_type and delivery["subscription_id"] == subscription["id"]
    assert [attempt["http_status"] for attempt in detail["attempts"]] == [204, 503]
    return delivery


def verify_request_webhook(port, session, project_path, sibling_project, query, receiver, workflow_subscription):
    client = "native.customer-42"
    registration = {"name": "Native receipt fixture", "destination_id": "fixture", "client_ref": client}
    native, _ = call(port, project_path + "/webhooks" + query, 201, method="POST", headers=session, body=registration)
    principal, _ = call(port, project_path + "/service-principals" + query, 201, method="POST", headers=session,
                        body={"name": "Native webhook receipt", "scopes": ["requests:submit", "requests:read"]})
    auth = {"Authorization": "Bearer " + principal["token"]}
    native_path = project_path + "/webhooks/" + native["id"] + query
    visible, response = call(port, native_path, 200, headers=session)
    assert visible == {field: value for field, value in native.items() if field != "signing_secret"}
    assert_private_response(response)
    call(port, native_path, 401, headers=auth)
    _, hidden = call(port, f"/v1/projects/{sibling_project}/webhooks/{native['id']}" + query, 404, headers=session)
    assert_private_response(hidden)
    quote, _ = call(port, f"/v1/quotes/scoped?client_ref={client}", 200, method="POST", headers=auth,
                    body={"model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"}})
    body = {"quote_id": quote["id"], "input": quote["input"], "client_ref": client,
            "delivery": {"webhook_subscription_id": workflow_subscription["id"]}}
    invoke = {**auth, "Idempotency-Key": token_hex(16)}
    call(port, "/v1/requests", 404, method="POST", body=body, headers=invoke)
    body["delivery"]["webhook_subscription_id"] = native["id"]
    accepted, _ = call(port, "/v1/requests", 202, method="POST", body=body, headers=invoke)
    delivery = verify_signed_delivery(port, project_path + "/webhook-deliveries", query, session, receiver,
        native, "request.succeeded",
        {"request_id": accepted["id"], "project_id": project_path.rsplit("/", 1)[1],
         "status": "succeeded", "fetch_url": accepted["status_url"], "client_ref": client})
    assert delivery["request_id"] == accepted["id"] and "workflow_run_id" not in delivery
    print("PASS native request webhooks sign the client reference and cannot use an app-only subscription")


def verify_tool_rollout(gateway, directory, settings, registry, sibling_project, digest):
    candidate = directory / "candidate-tool-bindings.json"
    catalog = settings["TOKENCRAFT_CORE_CATALOG"]
    config = json.loads(registry.read_bytes())
    (binding,) = config["bindings"]
    projects = binding["projects"]

    def check(reason):
        env = dict(settings, TOKENCRAFT_WORKFLOW_TOOL_BINDINGS=str(candidate))
        result = subprocess.run([gateway, "catalog", "check-drain", "--catalog", catalog],
                                cwd=directory, env=env, capture_output=True, text=True, timeout=10)
        assert result.returncode == (1 if reason else 0), result.stderr
        report = json.loads(result.stdout)
        assert report["checked_workflow_tool_references"] == 2 and report["ready"] is (reason is None)
        blockers = [] if reason is None else [{
            "binding_sha256": digest, "operation": "delivery.fingerprint", "operation_revision": 1,
            "runs": 2, "reason": reason,
        }]
        assert report["workflow_tool_blockers"] == blockers

    candidate.write_text(json.dumps({"version": 1, "bindings": []}))
    check("tool_binding_unavailable")
    candidate.write_text(json.dumps(config))
    check(None)
    binding["drain_only"] = True
    candidate.write_text(json.dumps(config))
    check(None)
    binding["projects"] = [sibling_project]
    candidate.write_text(json.dumps(config))
    check("tool_scope_unavailable")
    binding["projects"] = projects
    candidate.write_text(json.dumps(config))
    settings["TOKENCRAFT_WORKFLOW_TOOL_BINDINGS"] = str(candidate)
    print("PASS rollout checks queued tool pins, accepts drain-only retention, and preserves project authorization")


def verify_worker_binding_scope(gateway, directory, settings, registry, port, session, account, project, sibling,
                                query_db):
    candidate = directory / "other-worker-bindings.json"
    config = json.loads(registry.read_bytes())
    config["bindings"][0]["projects"] = [sibling]
    candidate.write_text(json.dumps(config))

    scope = f"?account_id={account}&project_id={project}"
    graph, _ = call(port, "/v1/workflows/plan" + scope, 200, method="POST", headers=session,
                    body={"intent": "Check worker binding selection", "primitives": [{"kind": "image", "title": "Image"}]})
    assert graph["nodes"][0]["kind"] == "image"
    query = f"?account_id={account}"
    endpoint = f"/v1/projects/{project}/workflows"
    draft, _ = call(port, endpoint + query, 201, method="POST", headers=session, body=graph)

    for bindings in (None, candidate):
        worker_port = loopback_port()
        env = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        del env["TOKENCRAFT_DEMO_WEBHOOK_CONFIG"]
        if bindings is None:
            del env["TOKENCRAFT_WORKFLOW_TOOL_BINDINGS"]
        else:
            env["TOKENCRAFT_WORKFLOW_TOOL_BINDINGS"] = str(bindings)
        with service(f"other-worker-{worker_port}", [gateway], directory, env, lambda: ready(worker_port)):
            receipt, _ = call(port, f"{endpoint}/{draft['id']}/test-runs" + query, 202, method="POST",
                              headers={**session, "Idempotency-Key": token_hex(16)},
                              body={"revision": draft["revision"], "inputs": {"brief": "Synthetic image"}})
            wait_for_run(port, receipt, session)
            rows = query_db(
                "SELECT count(*) FROM workflow_runs WHERE project_id = :'project' AND lease = 0 "
                "AND status = 'queued' AND graph->'nodes'->0->>'kind' = 'tool'", project=project)
            assert rows == "2", f"Expected both pinned runs to stay unclaimed, found {rows}"
    print("PASS workers without the matching project binding leave tool runs for an eligible worker")


def verify_generation_rollout(gateway, directory, settings, step_cap):
    candidate = directory / "candidate-generation-catalog.json"
    config = json.loads(Path(settings["TOKENCRAFT_CORE_CATALOG"]).read_bytes())
    offers = config["offers"]
    offer_by_id = {entry["id"]: entry for entry in offers}
    offer = offer_by_id["runtime_image"]
    private = offer_by_id["a_private_image"]

    def check(blocked, **overrides):
        candidate.write_text(json.dumps(config))
        command = [gateway, "catalog", "check-drain", "--catalog", candidate]
        result = subprocess.run(command, cwd=directory, env=dict(settings, **overrides),
                                capture_output=True, text=True, timeout=10)
        assert result.returncode == int(blocked), (result.stdout, result.stderr)
        report = json.loads(result.stdout)
        assert report["ready"] is (not blocked) and report["checked_requests"] == 0
        assert report["checked_workflow_generation_references"] == 1, report
        expected = [{"model": offer["model"], "kind": "image", "first_frame": False,
                     "references": 1, "reason": "generation_route_unavailable"}] if blocked else []
        assert report["workflow_generation_blockers"] == expected, report
        return report["base_revision"]

    check(False)
    config["offers"] = [entry for entry in offers if entry["id"] != offer["id"]]
    check(True)
    config["offers"] = offers
    offer["pricing"]["aspect_ratios"] = ["1:1"]
    check(True)
    offer["pricing"]["aspect_ratios"] = ["4:3"]
    offer["pricing"]["usd_nanos_per_image"] = step_cap + 1
    check(True)
    offer["pricing"]["usd_nanos_per_image"] = step_cap
    offer["provider"] = "alternate_fixture"
    check(True)
    offer["provider"] = "self_hosted"
    config["connection_access"]["self_hosted"] = config["connection_access"][private["provider"]]
    check(True)
    del config["connection_access"]["self_hosted"]
    revision = check(False)

    feed = directory / "candidate-generation-rates.json"
    now = datetime.now(timezone.utc)
    feed.write_text(json.dumps({
        "base_revision": revision,
        "observed_at": (now - timedelta(minutes=1)).isoformat(),
        "valid_until": (now + timedelta(hours=1)).isoformat(),
        "rates": {offer["id"]: {"source_url": "https://example.invalid/fixture-image", "schedule": {
            "kind": "image", "usd_nanos_per_image": step_cap + 1,
        }}},
    }))
    check(True, TOKENCRAFT_DEMO_RATE_FEED=str(feed))
    print("PASS rollout checks queued generation models, fixed shapes, step caps, project policy, sharing and rates")


def verify_workflow_conditions(port, peer, session, account, project, query_db):
    query = f"?account_id={account}"
    project_path = f"/v1/projects/{project}"
    scope = query + f"&project_id={project}"
    capabilities, _ = call(port, "/v1/workflows/capabilities" + scope, 200, headers=session)
    assert capabilities["logic_steps"] is True
    cap = 5_000_000

    def branch(name, outcome):
        return {
            "id": name, "title": name.title(), "kind": "image", "model": "runtime_image",
            "max_usd_nanos": cap, "when": {"condition": "route", "outcome": outcome},
            "settings": {
                "prompt": {"source": "fixed", "value": f"Synthetic {name} image"},
                "aspect_ratio": {"source": "fixed", "value": "4:3"},
            },
        }

    graph = {
        "schema": 1, "title": "Branching image fixture", "max_usd_nanos": cap * 2,
        "inputs": {"premium": {"title": "Premium", "kind": "boolean", "default": False}},
        "nodes": [
            {"id": "selected", "title": "Select image", "kind": "select", "model": "",
             "max_usd_nanos": 0, "select_type": "image", "settings": {
                 "condition": {"source": "step", "step": "route"},
                 "on_true": {"source": "step", "step": "premium"},
                 "on_false": {"source": "step", "step": "standard"},
             }},
            branch("premium", True), branch("standard", False),
            {"id": "route", "title": "Choose image", "kind": "condition", "model": "",
             "max_usd_nanos": 0, "condition": "is_true",
             "settings": {"left": {"source": "request", "field": "premium"}}},
        ],
        "outputs": {"image": "selected", "premium": "route"},
    }
    draft, _ = call(port, project_path + "/workflows" + query, 201, method="POST", body=graph, headers=session)
    manage = project_path + f"/workflows/{draft['id']}"
    endpoint = project_path + f"/workflow-endpoints/{draft['id']}"
    save = {"revision": draft["revision"], "graph": graph}
    draft, _ = call(port, manage + query, 200, method="PUT", body=save, headers=session)
    replayed, headers = call(peer, manage + query, 200, method="PUT", body=save, headers=session)
    assert_private_response(headers)
    assert replayed == draft and draft["revision"] == save["revision"] + 1
    other = {**save, "graph": {**graph, "title": "An unrelated editor's change"}}
    call(peer, manage + query, 409, method="PUT", body=other, headers=session)
    draft_headers = {**session, "Idempotency-Key": token_hex(16)}
    call(port, manage + "/test-runs" + query, 400, method="POST", headers=draft_headers,
         body={"revision": draft["revision"], "inputs": {"premium": "false"}})
    trial, _ = call(port, manage + "/test-runs" + query, 202, method="POST", headers=draft_headers,
                    body={"revision": draft["revision"], "inputs": {}, "client_ref": "draft-studio"})
    trial_state, _ = wait_for_run(peer, trial, session)
    assert trial_state["outputs"]["premium"] == {"type": "boolean", "value": False}
    trace, _ = call(peer, trial["status_url"] + "&include_execution=true", 200, headers=session)
    nodes = {node["id"]: node for node in trace["execution"]["nodes"]}
    assert nodes["route"]["condition_result"] is False and nodes["selected"]["status"] == "succeeded"
    assert nodes["premium"]["status"] == "skipped" and nodes["premium"]["request"] is None
    child = nodes["standard"]["request"]
    activity = f"{project_path}/workflow-activity"
    parent, headers = call(peer, f"{activity}/parents/{child}" + query, 200, headers=session)
    assert_private_response(headers)
    assert parent == {"workflow_id": draft["id"], "run_id": trial["id"], "title": graph["title"]}
    children, _ = call(peer, f"{activity}/runs/{trial['id']}/children" + query, 200, headers=session)
    assert [request["id"] for request in children["requests"]] == [child]
    mixed, _ = call(peer, activity + query, 200, headers=session)
    assert trial["id"] in {item["id"] for item in mixed["entries"]}
    assert child not in {item["id"] for item in mixed["entries"]}
    workflow_only, _ = call(peer, activity + query + "&kind=workflows", 200, headers=session)
    assert all(item["kind"] == "workflow" for item in workflow_only["entries"])
    print("PASS client-attributed draft children link to their parent and appear only beneath the run in activity")
    intent = {"revision": draft["revision"], "active_version": None}
    published, _ = call(port, manage + "/versions" + query, 200, method="POST", headers=session, body=intent)
    recovered, headers = call(peer, manage + "/versions" + query, 200, method="POST", headers=session, body=intent)
    assert_private_response(headers)
    assert published == recovered and recovered["active_version"] == 1
    versions, _ = call(peer, manage + "/versions" + query, 200, headers=session)
    assert [(row["version"], row["draft_revision"]) for row in versions] == [(1, draft["revision"])]
    print("PASS identical draft save and publication retries confirmed one revision and one release")
    app, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session, body={
        "name": "Branching image app", "days": 1, "scopes": ["runs:submit", "runs:read", "outputs:read"],
    })
    auth = {"Authorization": "Bearer " + app["secret"]}
    spec, _ = call(port, endpoint + "/openapi.json", 200, headers=auth)
    contract = spec["paths"][endpoint + "/runs"]["post"]["requestBody"]["content"]["application/json"]
    assert contract["schema"]["properties"]["inputs"]["properties"]["premium"] == {"type": "boolean", "default": False}
    assert spec["x-workflow-output-types"] == {"image": "image", "premium": "boolean"}
    assert spec["paths"][endpoint + "/runs/{run_id}/outputs/{name}"]["parameters"][1]["schema"]["enum"] == ["image"]

    for outcome, active, inactive in [(True, "premium", "standard"), (False, "standard", "premium")]:
        invoke = {**auth, "Idempotency-Key": token_hex(16)}
        body = {"inputs": {"premium": outcome}}
        receipt, _ = call(port, endpoint + "/runs", 202, method="POST", body=body, headers=invoke)
        replay, _ = call(peer, endpoint + "/runs", 200, method="POST", body=body, headers=invoke)
        assert replay == {**receipt, "replayed": True}
        state, _ = wait_for_run(peer, receipt, auth)
        assert [step["node"] for step in state["steps"]] == [active]
        assert state["skipped_steps"] == [inactive]
        assert state["outputs"]["premium"] == {"type": "boolean", "value": outcome}
        assert query_db("SELECT count(*) FROM gateway_requests WHERE actor_id = :'run'", run=receipt["id"]) == "1"
        assert state["outputs"]["image"] == {"type": "fixture", "kind": "image"}
    print("PASS boolean forks admit only the chosen request and return its image fixture through Select")

    revised, _ = call(port, manage + query, 200, method="PUT", headers=session, body={
        "revision": draft["revision"], "graph": {**graph, "title": "Second branching draft"},
    })
    test, _ = call(port, manage + "/test-runs" + query, 202, method="POST",
                   headers={**session, "Idempotency-Key": token_hex(16)},
                   body={"revision": revised["revision"], "inputs": {}})
    wait_for_run(peer, test, session)
    retry = {"revision": revised["revision"], "active_version": 1}
    second, _ = call(port, manage + "/versions" + query, 200, method="POST", headers=session, body=retry)
    assert second["active_version"] == 2
    reverted, _ = call(peer, manage + "/activation" + query, 200, method="POST", headers=session,
                      body={"expected_version": 2, "version": 1, "paused": True})
    assert reverted["active_version"] == 1 and reverted["paused"]
    conflict, _ = call(port, manage + "/versions" + query, 409, method="POST", headers=session, body=retry)
    assert "activate it from release history" in conflict["error"]["message"]
    releases, _ = call(peer, manage + "/versions" + query, 200, headers=session)
    assert [row["version"] for row in releases] == [2, 1]
    current, _ = call(peer, manage + query, 200, headers=session)
    assert current == reverted
    print("PASS retrying an interrupted publication preserved a later rollback and pause")


def verify_project_catalog(port, session, account, project):
    private = "a_private_image"
    caps_path = "/v1/workflows/capabilities"
    account_query = f"?account_id={account}"
    owner_scope = account_query + f"&project_id={project}"
    sibling, _ = call(port, "/v1/projects" + account_query, 201, method="POST", headers=session,
                      body={"name": "Catalog scope fixture"})
    sibling_scope = account_query + f"&project_id={sibling['id']}"
    for query in ("", sibling_scope):
        caps, _ = call(port, caps_path + query, 200, headers=session)
        assert private not in {model["id"] for model in caps["models"]}
    caps, _ = call(port, caps_path + owner_scope, 200, headers=session)
    assert private in {model["id"] for model in caps["models"]}
    call(port, caps_path + account_query, 400, headers=session)

    call(port, "/v1/models" + owner_scope, 401)
    for target_scope, has_private in [(owner_scope, True), (sibling_scope, False)]:
        compatible, _ = call(port, "/v1/models" + target_scope, 200, headers=session)
        native, _ = call(port, "/v1/catalog/models/scoped" + target_scope, 200, headers=session)
        assert compatible["object"] == "list"
        visible = {model["id"] for model in compatible["data"]}
        assert visible == {model["id"] for model in native["models"]}
        assert (private in visible) == has_private
        assert all(model["object"] == "model" for model in compatible["data"])

    intent = {"intent": "Create a hero image", "primitives": [{"kind": "image", "title": "Generate image"}]}
    graph, _ = call(port, "/v1/workflows/plan" + owner_scope, 200, method="POST", headers=session, body=intent)
    sibling_graph, _ = call(port, "/v1/workflows/plan" + sibling_scope, 200, method="POST", headers=session, body=intent)
    assert graph["nodes"][0]["model"] == private and sibling_graph["nodes"][0]["model"] == "runtime_image"

    for target in (project, sibling["id"]):
        route = f"/v1/projects/{target}/workflows"
        draft, _ = call(port, route + account_query, 201, method="POST", headers=session, body=graph)
        manage = f"{route}/{draft['id']}"
        run, _ = call(port, manage + "/test-runs" + account_query, 202 if target == project else 400,
                      method="POST", headers={**session, "Idempotency-Key": token_hex(16)},
                      body={"revision": draft["revision"], "inputs": {"brief": "Synthetic image"}})
        if target == project:
            wait_for_run(port, run, session)
            call(port, manage + "/versions" + account_query, 200, method="POST", headers=session,
                 body={"revision": draft["revision"], "active_version": None})
        else:
            assert run["error"]["code"] == "bad_request"
    print("PASS workflow discovery, planning, testing, and publication enforce the scoped custom catalog")


def test_during_tool_pause(port, session, tool_path, tool_body, delivery, query_db):
    image_session, account, project = provision(port)
    query = f"?account_id={account}"
    graph, _ = call(port, "/v1/workflows/plan" + query + f"&project_id={project}", 200, method="POST",
                    headers=image_session, body={"intent": "Check parallel workflow claims",
                    "primitives": [{"kind": "image", "title": "Image"}]})
    assert graph["nodes"][0]["kind"] == "image"
    endpoint = f"/v1/projects/{project}/workflows"
    draft, _ = call(port, endpoint + query, 201, method="POST", headers=image_session, body=graph)

    def submit(path, body, authentication):
        receipt, _ = call(port, path, 202, method="POST", body=body,
                          headers={**authentication, "Idempotency-Key": token_hex(16)})
        return receipt

    def wait_for_claim(run, stalled):
        end = monotonic() + 8
        while monotonic() < end:
            own, other = query_db(
                "SELECT lease > 0, (SELECT lease = 1 AND status = 'queued' FROM workflow_runs WHERE id = :'stalled') "
                "FROM workflow_runs WHERE id = :'run'", run=run, stalled=stalled).split("|")
            if other != "t" and run != stalled:
                raise AssertionError("The tool worker timed out before claiming the independent run")
            if own == "t":
                return
            sleep(0.03)
        raise AssertionError("The worker did not claim the expected run")

    delivery.send_signal(signal.SIGSTOP)
    try:
        slow = submit(tool_path, tool_body, session)
        wait_for_claim(slow["id"], slow["id"])
        fast = submit(f"{endpoint}/{draft['id']}/test-runs" + query,
                      {"revision": draft["revision"], "inputs": {"brief": "Synthetic image"}}, image_session)
        wait_for_claim(fast["id"], slow["id"])
    finally:
        delivery.send_signal(signal.SIGCONT)
    wait_for_run(port, fast, image_session)
    print("PASS one workflow advances while the same worker is waiting for a media tool")
    return slow


def verify_workflow_credential_writes(port, peer, session, account, workflow, png, query_db, hold_rows, hold_run_reads):
    project, workflow_id = workflow
    base = f"/v1/projects/{project}"
    manage = f"{base}/workflows/{workflow_id}"
    endpoint = f"{base}/workflow-endpoints/{workflow_id}"
    query = f"?account_id={account}"
    scopes = ["runs:submit", "runs:read", "runs:cancel"]
    app, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session,
                  body={"name": "Credential contention fixture", "days": 1, "scopes": scopes})

    def rotate():
        return call(peer, f"{manage}/apps/{app['app_id']}/keys{query}", 201, method="POST", headers=session,
                    body={"days": 1})[0]

    def auth(key):
        return {"Authorization": "Bearer " + key["secret"]}

    def workflow_lock():
        return hold_rows("SELECT id FROM workflows WHERE id = :'id' FOR UPDATE", id=workflow_id)

    def admission_state():
        return query_db(
            "SELECT (SELECT count(*) FROM workflow_runs WHERE workflow_id = :'workflow'), "
            "(SELECT credit FROM gateway_submission_limits WHERE account_id = :'account'), "
            "(SELECT count(*) FROM workflow_uploads WHERE workflow_id = :'workflow'), "
            "(SELECT coalesce(sum(budget_reserved_usd_nanos), 0) FROM workflow_runs WHERE workflow_id = :'workflow')",
            workflow=workflow_id, account=account,
        )

    def blocked_write(path, key, body, headers, lock, marker, *, expires=False, method="POST"):
        before = admission_state()
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with lock:
                result = tasks.submit(call, port, path, 401, method=method, body=body,
                                      headers={**auth(key), **headers}, timeout=12)
                deadline = monotonic() + 5
                waiting = ("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                           "AND query LIKE '%' || :'marker' || '%'")
                while query_db(waiting, marker=marker) != "1":
                    if monotonic() >= deadline:
                        raise AssertionError(f"Workflow request did not wait on {marker}")
                    sleep(0.04)
                if expires:
                    query_db("UPDATE workflow_keys SET expires_at = clock_timestamp() WHERE id = :'key'",
                             key=key["key_id"])
                else:
                    call(peer, f"{manage}/keys/{key['key_id']}{query}", 204, method="DELETE",
                         headers=session, timeout=3)
            denied, denied_headers = result.result(timeout=10)
        assert denied["error"]["code"] == "unauthorized", denied
        assert_private_response(denied_headers)
        assert denied_headers["ETag"] is None
        assert admission_state() == before

    file_headers = {"Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(png).hexdigest()}
    uploads = endpoint + "/uploads"
    runs = endpoint + "/runs"
    workflow_query = "FROM workflows WHERE account_id = "
    blocked_write(uploads, app, png, file_headers, workflow_lock(), workflow_query, expires=True)
    key = rotate()
    uploaded, _ = call(port, uploads, 201, method="POST", body=png, headers={**auth(key), **file_headers})
    body = {"inputs": {"image": {"upload_id": uploaded["upload_id"]}}}
    original = {"Idempotency-Key": token_hex(16)}
    accepted, _ = call(port, runs, 202, method="POST", body=body, headers={**auth(key), **original})
    quota = hold_rows("SELECT credit FROM gateway_submission_limits WHERE account_id = :'id' FOR UPDATE", id=account)
    blocked_write(runs, key, body, {"Idempotency-Key": token_hex(16)}, quota, "gateway_consume_submission_credit")
    key = rotate()
    blocked_write(runs, key, body, original, workflow_lock(), workflow_query)
    key = rotate()
    replay, _ = call(peer, runs, 200, method="POST", body=body, headers={**auth(key), **original})
    assert replay == {**accepted, "replayed": True}
    _, initial = call(port, accepted["status_url"], 200, headers=auth(key))
    blocked_write(accepted["status_url"], key, None, {"If-None-Match": initial["ETag"]},
                  hold_run_reads(), "FROM workflow_runs WHERE account_id", method="GET")
    key = rotate()
    empty, _ = call(peer, accepted["status_url"], 304, headers={**auth(key), "If-None-Match": initial["ETag"]})
    assert empty == b""
    cancel = accepted["status_url"] + "/cancel"
    run_lock = hold_rows("SELECT id FROM workflow_runs WHERE id = :'id' FOR UPDATE", id=accepted["id"])
    blocked_write(cancel, key, None, {}, run_lock, "UPDATE workflow_runs SET status = 'canceled'")
    assert query_db("SELECT status FROM workflow_runs WHERE id = :'id'", id=accepted["id"]) == "queued"
    call(peer, cancel, 204, method="POST", headers=auth(rotate()))
    print("PASS revoked workflow keys denied waiting reads, runs and cancellations, and rotated keys recovered receipts")


def verify_browser_workflow_writes(port, peer, owner, account, project, workflow, png, query_db, hold_rows, hold_run_reads):
    query = f"?account_id={account}"
    base = f"/v1/projects/{project}"
    manage = f"{base}/workflows/{workflow}"
    uploads = f"{base}/workflow-endpoints/{workflow}/uploads{query}"
    trials = manage + "/test-runs" + query
    receipts = manage + "/test-runs/receipt" + query
    document, _ = call(port, manage + query, 200, headers=owner)
    revision, version = document["revision"], document["active_version"]

    def join(role):
        credentials = {"email": f"workflow-smoke-{token_hex(8)}@example.test", "password": token_hex(24)}
        session, _, _ = provision(port, **credentials)
        invitation, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                             body={"email": credentials["email"], "role": role})
        call(port, f"/v1/invitations/{invitation['invitation_id']}/accept", 200, method="POST", headers=session,
             body={"invitation": invitation["code"]})

        def login():
            _, response = call(peer, "/v1/auth/login", 200, method="POST", body=credentials)
            return {"Cookie": response["Set-Cookie"].split(";", 1)[0]}

        return session, login

    def state():
        return query_db("""
            SELECT (SELECT count(*) FROM workflows WHERE account_id = :'account' AND project_id = :'project'),
              (SELECT ROW(revision, paused, active_version) FROM workflows WHERE id = :'workflow'),
              (SELECT count(*) FROM workflow_versions WHERE workflow_id = :'workflow'),
              (SELECT count(*) FROM workflow_apps WHERE workflow_id = :'workflow'),
              (SELECT count(*) FROM workflow_keys WHERE workflow_id = :'workflow'),
              (SELECT count(revoked_at) FROM workflow_keys WHERE workflow_id = :'workflow'),
              (SELECT count(*) FROM workflow_uploads WHERE workflow_id = :'workflow'),
              (SELECT count(*) FROM workflow_runs WHERE workflow_id = :'workflow'),
              (SELECT count(*) FROM workflow_runs WHERE workflow_id = :'workflow' AND status = 'canceled'),
              (SELECT coalesce(sum(budget_reserved_usd_nanos), 0) FROM workflow_runs WHERE workflow_id = :'workflow'),
              (SELECT credit FROM gateway_submission_limits WHERE account_id = :'account')
        """, account=account, project=project, workflow=workflow)

    def workflow_lock():
        return hold_rows("SELECT id FROM workflows WHERE id = :'id' FOR UPDATE", id=workflow)

    def logout(session):
        call(peer, "/v1/auth/logout", 200, method="POST", headers=session)

    def wait_for_lock(marker):
        end = monotonic() + 5
        while query_db("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                       "AND query LIKE '%' || :'marker' || '%'", marker=marker) != "1":
            if monotonic() >= end:
                raise AssertionError(f"Browser workflow request did not wait on {marker}")
            sleep(0.04)

    def blocked(session, method, path, body, lock, marker, *, headers=None, change=None):
        before = state()
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with lock:
                result = tasks.submit(call, port, path, 403 if change else 401, method=method, body=body,
                                      headers={**session, **(headers or {})}, timeout=12)
                wait_for_lock(marker)
                if change:
                    change()
                else:
                    logout(session)
            denied, failure = result.result(timeout=10)
        assert_private_response(failure)
        assert denied["error"]["code"] == ("forbidden" if change else "unauthorized")
        assert state() == before

    member, login = join("member")
    identity, _ = call(port, "/v1/auth/me", 200, headers=member)
    grant_path = f"{base}/grants/{identity['user']['id']}{query}"

    def grant(role):
        call(peer, grant_path, 204, method="PUT", headers=owner, body={"role": role})

    grant("developer")
    file_headers = {"Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(png).hexdigest()}
    locked_workflow = "FROM workflows WHERE account_id = "
    blocked(member, "POST", uploads, png, workflow_lock(), locked_workflow, headers=file_headers,
            change=lambda: grant("billing_viewer"))
    grant("developer")
    media, _ = call(port, uploads, 201, method="POST", body=png, headers={**member, **file_headers})
    trial = {"revision": revision, "inputs": {"image": {"upload_id": media["upload_id"]}}}
    retry = {"Idempotency-Key": token_hex(16)}
    quota_query = "SELECT credit FROM gateway_submission_limits WHERE account_id = :'id' FOR UPDATE"
    quota_marker = "gateway_consume_submission_credit"
    blocked(member, "POST", trials, trial, hold_rows(quota_query, id=account), quota_marker, headers=retry)
    member = login()
    with ThreadPoolExecutor(max_workers=2) as tasks:
        with hold_rows(quota_query, id=account):
            admitted = tasks.submit(call, port, trials, 202, method="POST", body=trial,
                                    headers={**member, **retry}, timeout=12)
            wait_for_lock(quota_marker)
            recovered = tasks.submit(call, peer, receipts, 200, headers={**member, **retry}, timeout=12)
            wait_for_lock(locked_workflow)
        admitted, _ = admitted.result(timeout=10)
        recovered, response = recovered.result(timeout=10)
    assert recovered == {**admitted, "replayed": True}
    assert response["Location"] == admitted["status_url"]
    assert_private_response(response)
    snapshot = state()
    native_key = token_hex(16)
    native_receipt = f"/v1/requests/receipt?account_id={account}&project_id={project}"
    native_headers = {**member, "Idempotency-Key": native_key}
    trial_headers = {**member, **retry}
    lookups = ((native_receipt, native_headers), (receipts, trial_headers))

    def receipt_waiters():
        return int(query_db("""
            SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
              AND (query LIKE '%gateway_request_admission:%'
                   OR query LIKE '%FROM workflows WHERE account_id = %'
                   OR query LIKE '%FROM users WHERE id = $1 AND deleted_at IS NULL FOR%UPDATE%')
        """))

    native_lock = hold_rows(
        "SELECT pg_advisory_xact_lock(hashtextextended('gateway_request_admission:' || "
        "jsonb_build_array(:'account'::text, :'project'::text, :'actor'::text, :'digest'::text)::text, 0)) AS locked",
        account=account, project=project, actor=identity["user"]["id"], digest=sha256(native_key.encode()).hexdigest(),
    )
    with ThreadPoolExecutor(max_workers=10) as clients:
        with native_lock, workflow_lock():
            pending = [clients.submit(call, port, path, 503, headers=headers, timeout=4) for path, headers in lookups]
            end = monotonic() + 1.5
            while receipt_waiters() < 2 and monotonic() < end:
                sleep(0.03)
            assert receipt_waiters() == 2
            pending.extend(clients.submit(call, port, path, 503, headers=headers, timeout=4)
                           for path, headers in lookups * 4)
            peak = receipt_waiters()
            for _ in range(5):
                sleep(0.03)
                peak = max(peak, receipt_waiters())
            assert peak == 2, f"{peak} receipt reads waited on the held locks"
            call(port, "/v1/projects" + query, 200, headers=owner, timeout=2)
            for read in pending:
                busy, headers = read.result(timeout=4)
                assert busy["error"]["code"] == "receipt_recovery_busy"
                assert headers["Retry-After"] == "2"
                assert "TokenCraft-Receipt-Checked-At" not in headers and "Location" not in headers
                assert_private_response(headers)
    assert call(port, receipts, 200, headers=trial_headers)[0] == recovered
    _, missing_native = call(port, native_receipt, 404, headers=native_headers)
    assert datetime.fromisoformat(missing_native["TokenCraft-Receipt-Checked-At"]).utcoffset() is not None
    assert state() == snapshot
    print("PASS native and draft receipt reads shared two slots and preserved authoritative recovery")

    call(peer, receipts, 401, headers=retry)
    _, missing = call(peer, receipts, 404, headers={**owner, **retry})
    assert_private_response(missing)
    assert datetime.fromisoformat(missing["TokenCraft-Receipt-Checked-At"]).utcoffset() is not None
    assert state() == snapshot
    blocked(member, "GET", receipts, None, workflow_lock(), locked_workflow, headers=retry)
    member = login()
    print("PASS draft receipt lookup waited for admission, kept quota and budget unchanged, and enforced the current actor")
    blocked(member, "POST", trials, trial, workflow_lock(), locked_workflow, headers=retry)
    member = login()
    replay, _ = call(peer, trials, 200, method="POST", body=trial, headers={**member, **retry})
    assert replay == {**admitted, "replayed": True}
    run_path = admitted["status_url"].split("?", 1)[0]
    blocked(member, "GET", run_path + query + "&include_execution=true", None, hold_run_reads(), "FROM workflow_runs WHERE account_id")
    member = login()
    blocked(member, "GET", manage + "/runs" + query, None, hold_run_reads(), "created_at FROM workflow_runs",
            change=lambda: grant("billing_viewer"))
    grant("developer")
    call(peer, run_path + query + "&include_execution=true", 200, headers=member)
    call(peer, manage + "/runs" + query, 200, headers=member)
    print("PASS run status and history checked current browser authority after waiting for the database")
    activity = base + "/workflow-activity"
    blocked(member, "GET", activity + query, None, hold_run_reads(), "FROM workflow_runs w",
            change=lambda: grant("billing_viewer"))
    grant("developer")
    parent_path = activity + "/parents/req_00000000000000000000000001" + query
    blocked(member, "GET", parent_path, None, hold_run_reads(), "JOIN workflow_runs w")
    member = login()
    child_path = f"{activity}/runs/{admitted['id']}/children" + query
    blocked(member, "GET", child_path, None, hold_run_reads(), "SELECT w.status, (")
    member = login()
    print("PASS activity, parent links, and children rechecked project permissions and browser sessions after database waits")
    blocked(member, "GET", base + "/workflows" + query, None, hold_run_reads("workflows"), "FROM workflows",
            change=lambda: grant("billing_viewer"))
    grant("developer")
    blocked(member, "GET", manage + query, None, hold_run_reads("workflows"), "FROM workflows")
    member = login()
    blocked(member, "GET", manage + "/versions" + query, None, hold_run_reads("workflow_versions"), "FROM workflow_versions")
    member = login()
    print("PASS workflow library, draft, and release reads denied access revoked during a database wait")
    run_lock = hold_rows("SELECT id FROM workflow_runs WHERE id = :'id' FOR UPDATE", id=admitted["id"])
    blocked(member, "POST", run_path + "/cancel" + query, None, run_lock, "UPDATE workflow_runs SET status = 'canceled'")
    assert query_db("SELECT status FROM workflow_runs WHERE id = :'id'", id=admitted["id"]) == "queued"
    member = login()
    call(peer, run_path + "/cancel" + query, 204, method="POST", headers=member)
    save = {"revision": revision, "graph": document["draft"]}
    blocked(member, "PUT", manage + query, save, workflow_lock(), "UPDATE workflows SET draft",
            change=lambda: grant("billing_viewer"))
    print("PASS browser workflow uploads, draft tests, receipt replays, saves and cancellations require current authority")

    _, admin_login = join("admin")
    issue = {"name": "Browser authority fixture", "days": 1, "scopes": ["runs:read"]}
    credential, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=owner, body=issue)
    project_lock = hold_rows("SELECT id FROM gateway_projects WHERE id = :'id' FOR UPDATE", id=project)
    blocked(admin_login(), "POST", base + "/workflows" + query, document["draft"], project_lock, "INSERT INTO workflows")
    blocked(admin_login(), "POST", manage + "/versions" + query, {"revision": revision, "active_version": version},
            workflow_lock(), locked_workflow)
    blocked(admin_login(), "POST", manage + "/activation" + query,
            {"expected_version": version, "version": version, "paused": True}, workflow_lock(), locked_workflow)
    blocked(admin_login(), "POST", manage + "/apps" + query, issue, workflow_lock(), locked_workflow)
    app_lock = hold_rows("SELECT id FROM workflow_apps WHERE id = :'id' FOR UPDATE", id=credential["app_id"])
    blocked(admin_login(), "POST", manage + f"/apps/{credential['app_id']}/keys" + query,
            {"days": 1}, app_lock, "INSERT INTO workflow_keys")
    key_lock = hold_rows("SELECT id FROM workflow_keys WHERE id = :'id' FOR UPDATE", id=credential["key_id"])
    blocked(admin_login(), "DELETE", manage + f"/keys/{credential['key_id']}" + query,
            None, key_lock, "UPDATE workflow_keys SET revoked_at")
    print("PASS a revoked administrator session could not create, publish, activate or change workflow credentials")


def verify_workflow(port, peer, session, account, project, stop_worker, restart_worker, receiver, check_rollout,
                    submit_trial, query_db, hold_rows, hold_run_reads):
    project_path = f"/v1/projects/{project}"
    query = f"?account_id={account}"
    tools, _ = call(port, project_path + "/workflow-tools" + query + "&verify=fixture-delivery", 200, headers=session)
    (binding,) = tools
    assert binding["reachable"] and binding["manifest"]["plugin"] == "tokencraft-delivery"
    draft, _ = call(port, project_path + "/workflows" + query, 201, method="POST", headers=session, body={
        "schema": 1, "title": "Workflow contract fixture", "max_usd_nanos": 0,
        "inputs": {"image": {"title": "Source image", "kind": "image"}},
        "outputs": {"fingerprint": "fingerprint"},
        "nodes": [{
            "id": "fingerprint", "title": "Fingerprint image", "kind": "tool",
            "model": "delivery.fingerprint", "max_usd_nanos": 0,
            "settings": {"source": {"source": "request", "field": "image"}},
            "tool": {"binding_revision": binding["revision"], "revision": 1, "inputs": {"source": "media"},
                     "output": "metadata", "parameters": {}},
        }],
    })
    manage = project_path + f"/workflows/{draft['id']}"
    endpoint = project_path + f"/workflow-endpoints/{draft['id']}"
    png = (ROOT / "frontend/public/brand/tokencraft-mark.png").read_bytes()
    digest = sha256(png).hexdigest()
    file_headers = {"Content-Type": "image/png", "X-TokenCraft-Content-Sha256": digest}
    uploaded, _ = call(port, endpoint + "/uploads" + query, 201, method="POST",
                       body=png, headers={**session, **file_headers})
    trial = {"revision": draft["revision"], "inputs": {"image": {"upload_id": uploaded["upload_id"]}}}
    test_path = manage + "/test-runs" + query
    checked = submit_trial(test_path, trial)
    verify_output(port, checked, session, digest, len(png))
    released, _ = call(port, manage + "/versions" + query, 200, method="POST", headers=session,
                       body={"revision": draft["revision"], "active_version": None})
    assert released["active_version"] == 1
    app, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session, body={
        "name": "Contract fixture app", "days": 1,
        "scopes": ["runs:submit", "runs:read", "outputs:read", "runs:cancel"],
    })
    hooks = project_path + "/webhooks"
    listing = project_path + "/webhook-deliveries"
    registration = {"name": "Terminal workflow fixture", "destination_id": "fixture", "workflow_app_id": app["app_id"]}
    sibling_project, _ = call(port, "/v1/projects" + query, 201, method="POST", headers=session,
                              body={"name": "Webhook scope fixture"})
    call(port, f"/v1/projects/{sibling_project['id']}/webhooks" + query, 404, method="POST",
         headers=session, body=registration)
    subscription, _ = call(port, hooks + query, 201, method="POST", headers=session, body=registration)
    assert subscription["workflow_app_id"] == app["app_id"]
    call(port, hooks + query, 409, method="POST", headers=session, body=registration)
    auth = {"Authorization": "Bearer " + app["secret"]}
    spec, _ = call(port, endpoint + "/openapi.json", 200, headers=auth)
    paths = spec["paths"]
    uploads = paths[endpoint + "/uploads"]["post"]
    assert spec["openapi"] == "3.1.0" and spec["info"]["version"] == "1"
    assert list(spec["x-workflow-upload-inputs"].items()) == [("image", "image")]
    assert set(uploads["requestBody"]["content"]) == {"image/png", "image/jpeg", "image/webp", "image/gif"}
    assert uploads["x-workflow-required-scope"] == "runs:submit"
    paths_run = endpoint + "/runs/{run_id}"
    assert paths[paths_run + "/cancel"]["post"]["x-workflow-required-scope"] == "runs:cancel"
    output_operation = paths[paths_run + "/outputs/{name}"]["get"]
    assert output_operation["x-workflow-required-scope"] == "outputs:read"
    assert "Retry-After" in output_operation["responses"]["503"]["headers"]

    incomplete_image = png[:8]
    error, headers = call(port, endpoint + "/uploads", 400, method="POST", body=incomplete_image, headers={
        **auth, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(incomplete_image).hexdigest(),
    })
    assert error["error"]["code"] == "bad_request"
    assert_private_response(headers)
    uploaded, upload_headers = call(port, endpoint + "/uploads", 201, method="POST", body=png, headers={**auth, **file_headers})
    verify_json_response(spec, uploads, 201, uploaded, upload_headers)
    verify_upload_capacity(port, endpoint + "/uploads", spec, uploads, auth, file_headers, png, uploaded)
    body = {"inputs": {"image": {"upload_id": uploaded["upload_id"]}}}
    invoke = {**auth, "Idempotency-Key": token_hex(16)}
    receipt, accepted = call(port, endpoint + "/runs", 202, method="POST", body=body, headers=invoke)
    replay, repeated = call(port, endpoint + "/runs", 200, method="POST", body=body, headers=invoke)
    for code, payload, headers in ((202, receipt, accepted), (200, replay, repeated)):
        verify_json_response(spec, paths[endpoint + "/runs"]["post"], code, payload, headers,
                             expected_headers=("Location", "Retry-After"))
        assert payload["status_url"] == headers["Location"] == f"{endpoint}/runs/{payload['id']}"
        assert int(headers["Retry-After"]) > 0
    assert replay == {**receipt, "replayed": True} and receipt["replayed"] is False
    state, status_headers = verify_output(port, receipt, auth, digest, len(png))
    event = verify_signed_delivery(port, listing, query, session, receiver, subscription, "workflow.run.succeeded", {
        "run_id": receipt["id"], "workflow_id": draft["id"], "project_id": project,
        "workflow_version": 1, "status": "succeeded", "fetch_url": receipt["status_url"],
    })
    assert event["workflow_run_id"] == receipt["id"] and "request_id" not in event
    call(port, f"/v1/projects/{sibling_project['id']}/webhook-deliveries/{event['id']}" + query,
         404, headers=session)
    verify_request_webhook(port, session, project_path, sibling_project["id"], query, receiver, subscription)
    print("PASS app-scoped terminal webhook signature and retry retain the original metadata-only event")
    status_operation = paths[paths_run]["get"]
    verify_json_response(spec, status_operation, 200, state, status_headers, expected_headers=("ETag",))
    assert "304" in status_operation["responses"] and "ETag" in status_operation["responses"]["304"]["headers"]
    tag = status_headers["ETag"]
    empty, cached = call(port, receipt["status_url"], 304, headers={**auth, "If-None-Match": tag})
    assert empty == b"" and cached["ETag"] == tag
    assert_private_response(status_headers)
    assert_private_response(cached)
    error, rejected = call(port, receipt["status_url"] + "/cancel", 409, method="POST", headers=auth)
    verify_json_response(spec, paths[paths_run + "/cancel"]["post"], 409, error, rejected)
    assert error["error"]["code"] == "conflict"

    reader, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session, body={
        "name": "Separate read-only app", "days": 1, "scopes": ["runs:read"],
    })
    read_only = {"Authorization": "Bearer " + reader["secret"]}
    call(port, endpoint + "/openapi.json", 403, headers=read_only)
    call(port, endpoint + "/uploads", 403, method="POST", body=png, headers={**read_only, **file_headers})
    call(port, receipt["status_url"], 404, headers=read_only)

    rotated, _ = call(port, manage + f"/apps/{app['app_id']}/keys" + query, 201, method="POST",
                      headers=session, body={"days": 1})
    assert rotated["app_id"] == app["app_id"] and rotated["key_id"] != app["key_id"]
    replacement = {"Authorization": "Bearer " + rotated["secret"]}
    # Keep new runs queued while testing admission across independent API processes.
    stop_worker()
    canceled = verify_run_capacity(port, peer, endpoint + "/runs", spec, body, auth, replacement)
    events, _ = call(port, listing + query, 200, headers=session)
    workflow_events = [(event["event_type"], event["workflow_run_id"], event["state"])
                       for event in events["items"] if "workflow_run_id" in event]
    assert set(workflow_events) == {("workflow.run.succeeded", receipt["id"], "delivered"),
                                   ("workflow.run.canceled", canceled, "pending")}
    assert len(workflow_events) == 2
    print("PASS canceled run queued one durable event with the delivery worker stopped")
    verify_workflow_operations(port, session, auth, query, project, sibling_project["id"])
    verify_workflow_credential_writes(port, peer, session, account, (project, draft["id"]), png, query_db, hold_rows, hold_run_reads)
    verify_browser_workflow_writes(port, peer, session, account, project, draft["id"], png, query_db, hold_rows, hold_run_reads)
    check_rollout(sibling_project["id"], binding["revision"])

    sibling, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session, body={
        "name": "Independent submitting app", "days": 1, "scopes": ["runs:submit", "runs:read", "outputs:read"],
    })
    sibling_auth = {"Authorization": "Bearer " + sibling["secret"]}
    sibling_upload, _ = call(peer, endpoint + "/uploads", 201, method="POST",
                             body=png, headers={**sibling_auth, **file_headers})
    sibling_body = {"inputs": {"image": {"upload_id": sibling_upload["upload_id"]}}}
    sibling_run, _ = call(peer, endpoint + "/runs", 202, method="POST", body=sibling_body,
                          headers={**sibling_auth, "Idempotency-Key": token_hex(16)})
    # Two runs for the original app, one for the sibling, and seven draft tests fill the workflow.
    for _ in range(7):
        call(port, test_path, 202, method="POST", body=trial, headers={**session, "Idempotency-Key": token_hex(16)})
    full, full_headers = call(peer, endpoint + "/runs", 429, method="POST", body=sibling_body,
                              headers={**sibling_auth, "Idempotency-Key": token_hex(16)})
    assert full["error"]["code"] == "active_request_limit" and int(full_headers["Retry-After"]) > 0
    call(port, test_path, 429, method="POST", body=trial, headers={**session, "Idempotency-Key": token_hex(16)})
    print("PASS independent app capacity and the shared ten-run ceiling for published and draft runs")

    call(port, manage + f"/keys/{app['key_id']}" + query, 204, method="DELETE", headers=session)
    call(port, endpoint + "/uploads", 401, method="POST", body=png, headers={**auth, **file_headers})
    reused, _ = call(port, endpoint + "/uploads", 201, method="POST", body=png, headers={**replacement, **file_headers})
    assert reused == uploaded
    replay_after_rotation, _ = call(port, endpoint + "/runs", 200, method="POST", body=body,
                                   headers={**invoke, **replacement})
    assert replay_after_rotation == replay
    print("PASS application key rotation preserves upload ownership and run replay after revocation")

    pending = next(event for event in events["items"] if event.get("workflow_run_id") == canceled)
    call(port, hooks + f"/{subscription['id']}" + query, 204, method="DELETE", headers=session)
    restart_worker()
    delivery_path = listing + f"/{pending['id']}"
    until = monotonic() + 5
    while monotonic() < until:
        detail, _ = call(port, delivery_path + query, 200, headers=session)
        if detail["delivery"]["state"] == "dead":
            break
        sleep(0.1)
    else:
        raise RuntimeError("The restarted worker did not close the revoked delivery")
    assert detail["delivery"]["last_error"] == "subscription_revoked" and detail["attempts"] == []
    operations, _ = call(port, "/v1/operations/queues" + query + f"&project_id={project}", 200, headers=session)
    assert queue_count(operations, "webhook_dead") >= 1
    call(port, delivery_path + "/redrive" + query, 409, method="POST", headers=session)
    verify_output(peer, sibling_run, sibling_auth, digest, len(png))
    print("PASS restarted worker finished a pinned tool run with the drain-only binding")
    entries, _ = call(port, listing + query, 200, headers=session)
    assert all(item.get("workflow_run_id") != sibling_run["id"] for item in entries["items"])
    print("PASS restarted worker honors subscription revocation before delivering or redriving a queued event")
    print("PASS published workflow contract, upload, digest, replay, conditional polling, cancellation, and app isolation")
    return test_path, trial


def mcp_oauth_fixture(port, session, account, project, *, cancel=False, submit=False, usage=False):
    redirect = "http://127.0.0.1:9/callback"
    verifier = token_hex(32)
    challenge = urlsafe_b64encode(sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    oauth = "/mcp/oauth"
    client = {"client_id": MCP_FIXTURE_CLIENT}
    scopes_by_field = {"cancel": "requests:cancel", "submit": "requests:submit", "usage": "usage:read"}
    permissions = {name: "yes" for name, enabled in (("cancel", cancel), ("submit", submit), ("usage", usage)) if enabled}
    scopes = " ".join(["requests:read", *(scopes_by_field[name] for name in permissions)])
    authorization = oauth + "/authorize?" + urlencode({
        **client, "response_type": "code", "redirect_uri": redirect,
        "code_challenge_method": "S256", "code_challenge": challenge,
        "scope": scopes,
    })

    def form(path, fields, expected, headers=None):
        return call(port, oauth + path, expected, method="POST", body=urlencode(fields).encode(),
                    headers={**(headers or {}), "Content-Type": "application/x-www-form-urlencoded"})

    def issue_code():
        page, _ = call(port, authorization, 200, headers=session)
        encoded = re.search(rb'name=request value="([^"]+)"', page)[1].decode()
        _, response = form("/authorize", {"request": encoded, "project": f"{account}/{project}",
                                          "decision": "allow", **permissions}, 303, session)
        return parse_qs(urlsplit(response["Location"]).query)["code"][0]

    def exchange(code, expected):
        return form("/token", {**client, "grant_type": "authorization_code", "code": code,
                               "code_verifier": verifier, "redirect_uri": redirect}, expected)[0]

    return authorization, issue_code, exchange, form


def mcp_account_fixture(port, session, account, project):
    authorization, issue_code, exchange, form = mcp_oauth_fixture(port, session, account, project)
    tokens = exchange(issue_code(), 200)
    pending = issue_code()
    access = {"Authorization": f"Bearer {tokens['access_token']}"}

    def ping(expected):
        return call(port, "/mcp", expected, method="POST", headers=access,
                    body={"jsonrpc": "2.0", "id": 1, "method": "ping"})[0]

    assert ping(200)["result"] == {}

    def verify(enabled, other_project):
        page, _ = call(port, authorization, 200, headers=session)
        assert other_project.encode() in page
        assert (f"{account}/{project}".encode() in page) == enabled
        if enabled:
            assert ping(200)["result"] == {}
        else:
            assert ping(401)["error"] == "invalid_token"
        expected = 200 if enabled else 400
        code_result = exchange(pending, expected)
        refresh_result, _ = form("/token", {"client_id": MCP_FIXTURE_CLIENT, "grant_type": "refresh_token",
                                             "refresh_token": tokens["refresh_token"]}, expected)
        if enabled:
            assert all(result["scope"] == "requests:read" for result in (code_result, refresh_result))
        else:
            assert all(result["error"] == "invalid_grant" for result in (code_result, refresh_result))

    return verify


def verify_mcp_read_delivery(directory, psql, pg_env, port, session, account, project, request_id, attribution):
    _, issue_code, exchange, form = mcp_oauth_fixture(port, session, account, project, usage=True)
    original = exchange(issue_code(), 200)

    def rpc(tokens, method, expected, **fields):
        return call(port, "/mcp", expected, method="POST", timeout=8,
                    headers={"Authorization": "Bearer " + tokens["access_token"]},
                    body={"jsonrpc": "2.0", "id": 1, "method": method, **fields})

    def tool(tokens, name, expected, arguments=None):
        if arguments is None:
            arguments = {"get_usage": {"limit": 92}, "list_requests": {}}.get(name, {"request_id": request_id})
        return rpc(tokens, "tools/call", expected, params={"name": name, "arguments": arguments})

    listed, headers = rpc(original, "tools/list", 200)
    assert_private_response(headers)
    tools = {item["name"]: item["inputSchema"] for item in listed["result"]["tools"]}
    openapi, _ = call(port, "/openapi.json", 200)
    for name, route in (("list_requests", "/v1/requests"), ("get_usage", "/v1/usage")):
        schema = tools[name]
        assert schema["required"] == [] and schema["additionalProperties"] is False
        parameters = {item["name"]: item["schema"] for item in openapi["paths"][route]["get"]["parameters"]}
        assert schema["properties"].keys() == parameters.keys() - {"account_id", "project_id"}
        for field, advertised in schema["properties"].items():
            expected = parameters[field]
            if "$ref" in expected:
                expected = openapi["components"]["schemas"][expected["$ref"].rsplit("/", 1)[1]]
            assert "$ref" not in advertised and all(advertised[k] == v for k, v in expected.items())
        denied, headers = tool(original, name, 200, {"account_id": account, "project_id": project})
        assert denied["result"]["isError"] and "structuredContent" not in denied["result"]
        assert_private_response(headers)

    filtered, headers = tool(original, "list_requests", 200, {
        **attribution, "model": "fixture-partner", "status": "succeeded",
    })
    assert_private_response(headers)
    row, = filtered["result"]["structuredContent"]["requests"]
    assert row["request_id"] == request_id and all(row[key] == value for key, value in attribution.items())
    grouped, headers = tool(original, "get_usage", 200, {
        **attribution, "model": "fixture-partner", "group_by": "api_key", "limit": 1,
    })
    assert_private_response(headers)
    group, = grouped["result"]["structuredContent"]["groups"]
    assert group["key"] == attribution["api_key_ref"] and group["requests"] == 1
    print("PASS MCP history and Usage advertise HTTP filters and group and drill down by admitting credential")

    stored, headers = tool(original, "get_result", 200)
    assert_private_response(headers)
    result = stored["result"]["structuredContent"]
    assert result["request_id"] == request_id and result["result"]["text"] == "partner"
    history, headers = tool(original, "list_requests", 200)
    assert_private_response(headers)
    assert request_id in {row["request_id"] for row in history["result"]["structuredContent"]["requests"]}
    status, headers = tool(original, "get_request", 200)
    assert_private_response(headers)
    status = status["result"]["structuredContent"]
    assert status["request_id"] == request_id and all(status[key] == value for key, value in attribution.items())
    trace, headers = tool(original, "get_request_trace", 200)
    assert_private_response(headers)
    assert trace["result"]["structuredContent"]["evidence"]["request_id"] == request_id

    def read_waiters(table, prefix):
        return int(command(*psql, "-c", f"""
            SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
            WHERE l.relation = '{table}'::regclass AND NOT l.granted
              AND l.mode = 'AccessShareLock' AND a.query LIKE '{prefix}%';
        """, cwd=directory, env=pg_env))

    def wait_for_reads(table, prefix, minimum=1):
        until = monotonic() + 4
        while monotonic() < until:
            if read_waiters(table, prefix) >= minimum:
                return
            sleep(0.04)
        raise AssertionError(f"Expected {minimum} reads to wait on {table}")

    def change_token_during_read(tokens, path, fields, *, name="get_result"):
        table, prefix = {
            "get_result": ("gateway_provider_runs", "SELECT p.response_payload AS "),
            "get_request": ("gateway_requests", "WITH page AS MATERIALIZED"),
            "get_usage": ("gateway_usage_observations", "WITH scoped_requests AS"),
        }[name]
        with ThreadPoolExecutor(max_workers=1) as clients:
            with hold_database_locks((*psql, "-q"), directory, pg_env,
                                     f"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;"):
                pending = clients.submit(tool, tokens, name, 401)
                wait_for_reads(table, prefix)
                updated, _ = form(path, {"client_id": MCP_FIXTURE_CLIENT, **fields}, 200)
            denied, headers = pending.result(timeout=8)
        assert denied == {"error": "invalid_token"}
        assert_private_response(headers)
        assert 'error="invalid_token"' in headers["WWW-Authenticate"]
        return updated

    rotated = change_token_during_read(original, "/token", {
        "grant_type": "refresh_token", "refresh_token": original["refresh_token"],
    })
    assert tool(rotated, "get_result", 200)[0] == stored
    change_token_during_read(rotated, "/revoke", {"token": rotated["access_token"]})
    for name in ("list_requests", "get_request", "get_request_trace"):
        denied, headers = tool(rotated, name, 401)
        assert denied == {"error": "invalid_token"}
        assert_private_response(headers)
    print("PASS MCP request history, status, and traces require current OAuth access")

    active = exchange(issue_code(), 200)
    usage, headers = tool(active, "get_usage", 200)
    assert_private_response(headers)
    report = usage["result"]["structuredContent"]
    assert report["project_id"] == project and report["totals"]["requests"] > 0
    active = change_token_during_read(active, "/token", {
        "grant_type": "refresh_token", "refresh_token": active["refresh_token"],
    }, name="get_usage")
    after = tool(active, "get_usage", 200)[0]["result"]["structuredContent"]
    assert after["project_id"] == project and after["totals"] == report["totals"]
    print("PASS MCP Usage checks current OAuth access before returning report totals")

    usage_url = "/v1/usage?" + urlencode({"account_id": account, "project_id": project})
    with ThreadPoolExecutor(max_workers=4) as clients:
        with hold_database_locks((*psql, "-q"), directory, pg_env,
                                 "LOCK TABLE gateway_usage_observations IN ACCESS EXCLUSIVE MODE;"):
            reads = [clients.submit(call, port, usage_url, 200, headers=session, timeout=8) for _ in range(3)]
            delegated = clients.submit(tool, active, "get_usage", 200)
            wait_for_reads("gateway_usage_observations", "WITH scoped_requests AS", minimum=4)
            http_busy, busy_headers = call(port, usage_url, 503, headers=session, timeout=2)
            assert http_busy["error"]["code"] == "usage_capacity" and busy_headers["Retry-After"] == "2"
            assert_private_response(busy_headers)
            mcp_busy, mcp_headers = tool(active, "get_usage", 200)
            assert_private_response(mcp_headers)
            assert mcp_busy["result"]["isError"] and "structuredContent" not in mcp_busy["result"]
            assert mcp_busy["result"]["content"][0]["text"] == "usage reports are busy. Retry after 2 seconds."
        assert all(read.result(timeout=6)[0]["totals"] == report["totals"] for read in reads)
        assert delegated.result(timeout=6)[0]["result"]["structuredContent"]["totals"] == report["totals"]
    print("PASS MCP and HTTP Usage share one replica's report capacity and recover together")

    history_url = "/v1/requests?" + urlencode({"account_id": account, "project_id": project})
    with ThreadPoolExecutor(max_workers=2) as clients:
        with hold_database_locks((*psql, "-q"), directory, pg_env,
                                 "LOCK TABLE gateway_usage_observations IN ACCESS EXCLUSIVE MODE;"):
            read = clients.submit(call, port, history_url, 200, headers=session, timeout=8)
            delegated = clients.submit(tool, active, "list_requests", 200)
            wait_for_reads("gateway_usage_observations", "WITH page AS MATERIALIZED", minimum=2)
            http_busy, headers = call(port, history_url, 503, headers=session, timeout=2)
            assert http_busy["error"]["code"] == "request_history_capacity" and headers["Retry-After"] == "2"
            assert_private_response(headers)
            mcp_busy, headers = tool(active, "list_requests", 200)
            assert_private_response(headers)
            assert mcp_busy["result"]["isError"] and "structuredContent" not in mcp_busy["result"]
            assert mcp_busy["result"]["content"][0]["text"] == "request history is busy. Retry after 2 seconds."
        assert any(row["id"] == request_id for row in read.result(timeout=4)[0]["requests"])
        assert any(row["request_id"] == request_id for row in delegated.result(timeout=4)[0]["result"]["structuredContent"]["requests"])
    print("PASS MCP and HTTP request history share slots, report backpressure, and recover the same scoped request")

    active = change_token_during_read(active, "/token", {
        "grant_type": "refresh_token", "refresh_token": active["refresh_token"],
    }, name="get_request")
    status_url = f"/v1/requests/{request_id}?" + urlencode({"account_id": account, "project_id": project})
    with ThreadPoolExecutor(max_workers=4) as clients:
        with hold_database_locks((*psql, "-q"), directory, pg_env,
                                 "LOCK TABLE gateway_requests IN ACCESS EXCLUSIVE MODE;"):
            reads = [clients.submit(call, port, status_url, 200, headers=session, timeout=4) for _ in range(3)]
            delegated = clients.submit(tool, active, "get_request", 200)
            wait_for_reads("gateway_requests", "WITH page AS MATERIALIZED", minimum=4)
            busy, headers = tool(active, "get_request", 200)
            assert_private_response(headers)
            assert busy["result"]["isError"] and "structuredContent" not in busy["result"]
            assert busy["result"]["content"][0]["text"] == "Status reads are busy. Retry the same read in 2 seconds."
        assert all(read.result(timeout=4)[0]["id"] == request_id for read in reads)
        assert delegated.result(timeout=4)[0]["result"]["structuredContent"] == status
    print("PASS native and MCP status shared capacity, checked rotated OAuth access, and resumed the same read")

    result_url = f"/v1/requests/{request_id}/result?" + urlencode({"account_id": account, "project_id": project})
    result_prefix = "SELECT p.response_payload AS "
    expected, _ = call(port, result_url, 200, headers=session)
    with ThreadPoolExecutor(max_workers=8) as clients:
        with hold_database_locks((*psql, "-q"), directory, pg_env,
                                 "LOCK TABLE gateway_provider_runs IN ACCESS EXCLUSIVE MODE;"):
            http = clients.submit(call, port, result_url, 503, headers=session, timeout=5)
            delegated = clients.submit(tool, active, "get_result", 200)
            wait_for_reads("gateway_provider_runs", result_prefix, minimum=2)
            extras = [clients.submit(call, port, result_url, 503, headers=session, timeout=5) for _ in range(6)]
            for _ in range(5):
                sleep(0.04)
                observed = read_waiters("gateway_provider_runs", result_prefix)
                assert observed == 2, f"{observed} stored result reads waited on the held table"
            call(port, f"/v1/projects?account_id={account}", 200, headers=session, timeout=2)
            for pending in (http, *extras):
                busy, headers = pending.result(timeout=5)
                assert busy["error"]["code"] == "result_read_busy" and headers["Retry-After"] == "2"
                assert_private_response(headers)
            busy, headers = delegated.result(timeout=5)
            assert_private_response(headers)
            assert busy["result"]["isError"] and "structuredContent" not in busy["result"]
            assert busy["result"]["content"][0]["text"] == "Result reads are busy. Retry the same read in 2 seconds."
    assert call(port, result_url, 200, headers=session)[0] == expected
    assert tool(active, "get_result", 200)[0] == stored
    print("PASS native and MCP provider results shared two slots and recovered the same output")

    def wait_for_delivery_lock(marker):
        deadline = monotonic() + 1.5
        while monotonic() < deadline:
            if command(*psql, "-v", f"marker={marker}", "-f", delivery_wait, cwd=directory, env=pg_env) == "1":
                return
            sleep(0.04)
        raise AssertionError(f"Final result authorization did not wait on {marker}")

    delivery_wait = directory / "result-delivery-wait.sql"
    delivery_wait.write_text(
        "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE :'marker';\n",
        encoding="utf-8",
    )
    principal, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                        method="POST", headers=session, body={"name": "Result delivery fixture", "scopes": ["requests:read"]})
    credential = {"Authorization": f"Bearer {principal['token']}"}
    with ThreadPoolExecutor(max_workers=1) as clients:
        with hold_database_locks((*psql, "-q", "-v", f"key={principal['id']}"), directory, pg_env,
                                 "UPDATE gateway_project_keys SET revoked_at = clock_timestamp() WHERE id = :'key';",
                                 commit=True):
            pending = clients.submit(call, port, result_url, 401, headers=credential, timeout=5)
            wait_for_delivery_lock("SELECT k.expires_at%FOR SHARE OF k, p%")
        denied, headers = pending.result(timeout=5)
        assert denied["error"]["code"] == "unauthorized"
        assert_private_response(headers)

    expiry = directory / "mcp-result-expiry.sql"
    expiry.write_text("""
        UPDATE gateway_provider_runs SET result_expires_at = clock_timestamp() - interval '1 second'
        WHERE request_id = :'request';
        SELECT response_payload IS NOT NULL FROM gateway_provider_runs WHERE request_id = :'request';
    """, encoding="utf-8")
    sessions, _ = call(port, "/v1/auth/sessions", 200, headers=session)
    current, = [row["id"] for row in sessions["sessions"] if row["this_device"]]
    with ThreadPoolExecutor(max_workers=1) as clients:
        with hold_database_locks((*psql, "-q", "-v", f"session={current}"), directory, pg_env,
                                 "SELECT id FROM sessions WHERE id = :'session' FOR UPDATE\n\\gset"):
            pending = clients.submit(call, port, result_url, 404, headers=session, timeout=5)
            wait_for_delivery_lock("SELECT expires_at FROM sessions%FOR SHARE%")
            assert command(*psql, "-q", "-v", f"request={request_id}", "-f", expiry,
                           cwd=directory, env=pg_env) == "t"
        expired_http, headers = pending.result(timeout=5)
        assert expired_http["error"]["code"] == "not_found"
        assert_private_response(headers)
    expired, _ = tool(active, "get_result", 200)
    assert expired["result"]["isError"] and "structuredContent" not in expired["result"]
    status, _ = tool(active, "get_request", 200)
    assert status["result"]["structuredContent"]["status"] == "succeeded"
    print("PASS result delivery respected OAuth rotation, a revoked project key, and expiry during the final check")


def verify_credential_selection(port, owner, account, project, account_key):
    path = f"/v1/requests?account_id={account}&project_id={project}"
    principal, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                        method="POST", headers=owner, body={
                            "name": "Credential selection fixture", "scopes": ["requests:submit", "requests:read"],
                        })
    bearer = "Bearer " + principal["token"]
    cookie = owner["Cookie"]

    def check(fields, status):
        with closing(HTTPConnection(HOST, port, timeout=5)) as connection:
            connection.putrequest("GET", path)
            for name, value in fields:
                connection.putheader(name, value)
            connection.endheaders()
            with connection.getresponse() as response:
                assert response.status == status, (response.status, status)
                assert_private_response(response.headers)
                response.read()

    check([("Cookie", "fixture=1"), ("Cookie", cookie)], 200)
    check([("Authorization", bearer), ("Cookie", cookie)], 200)
    check([("X-API-Key", account_key), ("Cookie", cookie)], 404)
    for fields in (
        [("Cookie", cookie), ("Cookie", cookie)],
        [("Cookie", cookie), ("Authorization", "Bearer invalid-fixture")],
        [("Cookie", cookie), ("X-API-Key", "invalid-fixture")],
        [("Authorization", bearer), ("Authorization", bearer)],
        [("Authorization", bearer), ("X-API-Key", account_key)],
    ):
        check(fields, 401)

    mixed = {"Authorization": bearer, "X-API-Key": account_key}
    for endpoint, payload in (
        ("/v1/image", {"model": "runtime_image", "prompt": "Synthetic credential fixture"}),
        ("/v1/chat/completions", {"model": "fixture-partner",
                                 "messages": [{"role": "user", "content": "Synthetic credential fixture"}]}),
    ):
        _, denied = call(port, endpoint, 401, method="POST", headers=mixed, body=payload)
        assert_private_response(denied)
    print("PASS credential selection handled split cookies and rejected ambiguous or invalid explicit keys")
    return {"Authorization": bearer}


def verify_credential_capacity(port, owner, account_headers, project_headers, account, project, hold, query_db):
    session = ("/v1/auth/me", owner)
    account_key = ("/v1/requests", account_headers)
    project_key = (f"/v1/requests?account_id={account}&project_id={project}", project_headers)
    credential_types = [
        ("gateway_project_keys", "FROM gateway_project_keys k JOIN", project_key, (session, account_key)),
        ("sessions", "FROM sessions s", session, (project_key, account_key)),
        ("api_keys", "FROM api_keys\n", account_key, (session, project_key)),
    ]
    query = "?" + urlencode({"account_id": account})
    plan, _ = call(port, "/v1/workflows/plan" + query + "&project_id=" + project, 200, method="POST",
                   headers=owner, body={"intent": "Credential capacity fixture",
                                        "primitives": [{"kind": "image", "title": "Image"}]})
    draft, _ = call(port, f"/v1/projects/{project}/workflows{query}", 201,
                    method="POST", headers=owner, body=plan)
    browser_contract = f"/v1/projects/{project}/workflow-endpoints/{draft['id']}/openapi.json{query}"

    def wait_for(probe):
        deadline = monotonic() + 2.5
        while monotonic() < deadline:
            if probe():
                return
            sleep(0.05)
        raise AssertionError("Credential reads did not reach the expected capacity")

    def assert_busy(response):
        body, headers = response
        assert body["error"]["code"] == "database_busy", body
        assert headers["Retry-After"] == "2"
        assert_private_response(headers)

    def waiting(marker):
        return int(query_db("""
            SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
               AND query LIKE '%' || :'marker' || '%'
        """, marker=marker))

    for table, marker, blocked, healthy in credential_types:
        path, auth = blocked
        with ThreadPoolExecutor(max_workers=10) as requests:
            with hold(f"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;"):
                admitted = [requests.submit(call, port, path, 503, headers=auth) for _ in range(2)]
                wait_for(lambda: waiting(marker) == 2)
                excess = [requests.submit(call, port, path, 503, headers=auth) for _ in range(8)]
                wait_for(lambda: waiting(marker) == 10 or all(task.done() for task in excess))
                count = waiting(marker)
                assert count == 2, f"Expected two blocked {table} credential reads, observed {count}"
                for task in excess:
                    assert_busy(task.result())
                for other_path, other_auth in healthy:
                    call(port, other_path, 200, headers=other_auth)
                if table == "sessions":
                    assert_busy(call(port, browser_contract, 503, headers=owner))
                for task in admitted:
                    assert_busy(task.result(timeout=3))
        call(port, path, 200, headers=auth)
    print("PASS blocked project keys, browser sessions, and account keys preserve other credential types and recover after retry")
    secret = project_headers["Authorization"].split(" ", 1)[1]
    with ThreadPoolExecutor(max_workers=1) as requests:
        with hold("""
            LOCK TABLE gateway_project_keys IN ACCESS EXCLUSIVE MODE;
            UPDATE gateway_project_keys SET revoked_at = clock_timestamp() WHERE key_hash = :'hash';
        """, commit=True, hash=sha256(secret.encode()).hexdigest()):
            denied = requests.submit(call, port, project_key[0], 401, headers=project_headers)
            wait_for(lambda: waiting("FROM gateway_project_keys k JOIN") == 1)
        body, denied_headers = denied.result(timeout=5)
    assert body["error"]["code"] == "unauthorized"
    assert_private_response(denied_headers)
    print("PASS a credential lookup that waited on PostgreSQL denied the key revoked before release")


def verify_account_key_reads(port, psql, directory, pg_env, query_db):
    owner, account, sibling = provision(port)
    key_path = f"/v1/accounts/{account}/api_keys"
    issued, _ = call(port, key_path, 200, method="POST", headers=owner,
                     body={"title": "Account-key read fixture"})
    key_id = issued["api_key"]["id"]
    headers = {"Authorization": "Bearer " + issued["secret"]}
    read_path = "/v1/requests"
    default_query = "SELECT id FROM gateway_projects WHERE account_id = :'account' AND is_default"
    assert query_db(default_query, account=account) == ""
    call(port, read_path, 200, headers=headers)
    default = query_db(default_query, account=account)
    assert default and default != sibling

    stamp_query = "SELECT last_used_at FROM api_keys WHERE id = :'key'"

    def observed_stamp():
        until = monotonic() + 5
        while monotonic() < until:
            stamp = query_db(stamp_query, key=key_id)
            if stamp:
                return stamp
            call(port, read_path, 200, headers=headers)
            sleep(0.05)
        raise AssertionError("An active key did not record use on an available connection")

    observed_stamp()
    query_db("UPDATE api_keys SET last_used_at = NULL WHERE id = :'key'", key=key_id)
    with hold_database_locks((*psql, "-q", "-v", f"key={key_id}"), directory, pg_env, r"""
        LOCK TABLE gateway_projects IN SHARE MODE;
        SELECT 1 AS key_locked FROM api_keys WHERE id = :'key' FOR NO KEY UPDATE
        \gset
    """):
        for path in (read_path, read_path + f"?project_id={default}"):
            _, response_headers = call(port, path, 200, headers=headers, timeout=3)
            assert_private_response(response_headers)
        call(port, read_path + f"?project_id={sibling}", 404, headers=headers, timeout=3)
        assert query_db(stamp_query, key=key_id) == ""
        assert query_db("""
            SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
              AND query LIKE '%UPDATE api_keys k SET last_used_at%'
        """) == "0"

    # A later request can record use after the optional write was skipped.
    stamp = observed_stamp()
    call(port, read_path, 200, headers=headers)
    assert query_db(stamp_query, key=key_id) == stamp
    project_headers = verify_credential_selection(port, owner, account, sibling, issued["secret"])

    def hold(statement, *, commit=False, **bindings):
        args = [argument for key, value in bindings.items() for argument in ("-v", f"{key}={value}")]
        return hold_database_locks((*psql, "-q", *args), directory, pg_env, statement, commit=commit)

    verify_scope_capacity(port, owner, headers, project_headers, account, sibling, hold, query_db)
    verify_credential_capacity(
        port, owner, headers, project_headers, account, sibling, hold, query_db,
    )
    call(port, key_path + f"/{key_id}", 200, method="DELETE", headers=owner)
    _, denial = call(port, read_path, 401, headers=headers)
    assert_private_response(denial)
    print("PASS account-key reads used an existing default with provisioning locked, skipped a busy stamp, "
          "and preserved first-use provisioning and revocation")


def verify_scope_capacity(port, owner, account_headers, project_headers, account, project, hold, query_db):
    account_query = "?" + urlencode({"account_id": account})
    project_query = account_query + "&project_id=" + project
    native = ("/v1/requests" + project_query, owner)
    default = ("/v1/requests", account_headers)
    roster = (f"/v1/accounts/{account}/members", owner)
    organizations = ("/v1/accounts", owner)
    project_list = ("/v1/projects" + account_query, owner)

    def waiting(marker):
        return int(query_db("""
            SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
               AND query LIKE '%' || :'marker' || '%'
        """, marker=marker))

    def wait_for(probe, message):
        deadline = monotonic() + 2.5
        while monotonic() < deadline:
            if probe():
                return
            sleep(0.05)
        raise AssertionError(message)

    def assert_busy(response):
        body, headers = response
        assert body["error"]["code"] == "database_busy" and headers["Retry-After"] == "2"
        assert_private_response(headers)

    for table, marker, paths, additional in (
        ("gateway_projects", "FROM gateway_projects p LEFT JOIN", (native, default), project_list),
        ("account_members", "FROM account_members", (native, organizations), roster),
    ):
        def request(target, status):
            path, headers = target
            return call(port, path, status, headers=headers)

        with ThreadPoolExecutor(max_workers=10) as requests:
            with hold(f"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;"):
                first = [requests.submit(request, target, 503) for target in paths]
                wait_for(lambda: waiting(marker) == 2, "the first two scope lookups should wait")
                excess = [requests.submit(request, paths[i % 2], 503) for i in range(8)]
                wait_for(lambda: waiting(marker) == 10 or all(task.done() for task in excess),
                         "scope lookups should reach backpressure")
                count = waiting(marker)
                assert count == 2, f"Expected two blocked {table} scope reads, observed {count}"
                for task in excess:
                    assert_busy(task.result())
                assert_busy(request(additional, 503))
                request(("/v1/requests", project_headers), 200)
                request(("/v1/auth/me", owner), 200)
                for task in first:
                    assert_busy(task.result(timeout=3))
        for target in (*paths, additional):
            request(target, 200)
    print("PASS project and membership reads stayed within two slots and project keys and sessions remained available")

    def defaults_for(account):
        return query_db("SELECT count(*) FROM gateway_projects WHERE account_id = :'account' AND is_default",
                        account=account)

    def new_account_key():
        session, account, _ = provision(port)
        path = f"/v1/accounts/{account}/api_keys"
        key, _ = call(port, path, 200, method="POST", headers=session, body={"title": "First-use fixture"})
        assert defaults_for(account) == "0"
        return session, account, path + f"/{key['api_key']['id']}", {"Authorization": "Bearer " + key["secret"]}

    browser, browser_account, _ = provision(port)
    _, key_account, _, new_key = new_account_key()
    revoke_session, revoke_account, revoke_path, revoked_key = new_account_key()
    marker = "INSERT INTO gateway_projects (id, account_id, name, is_default)"
    first_use = f"/v1/projects?account_id={browser_account}"
    project_lock = "LOCK TABLE gateway_projects IN SHARE MODE;"
    with ThreadPoolExecutor(max_workers=2) as requests:
        with hold(project_lock):
            in_browser = requests.submit(call, port, first_use, 200, headers=browser)
            wait_for(lambda: waiting(marker) == 1, "the browser's first-use default should wait")
            assert_busy(call(port, first_use, 503, headers=browser))
            with_key = requests.submit(call, port, "/v1/requests", 200, headers=new_key)
            wait_for(lambda: waiting(marker) == 2, "two first-use defaults should wait")
            assert_busy(call(port, "/v1/requests", 503, headers=revoked_key))
            call(port, project_list[0], 200, headers=owner)
            call(port, "/v1/requests" + account_query, 200, headers=owner)
            assert waiting(marker) == 2
        for task in (in_browser, with_key):
            task.result(timeout=5)
    assert defaults_for(browser_account) == defaults_for(key_account) == "1"
    print("PASS existing defaults skipped writes while two first-use writes held the provisioning slots")

    with hold(project_lock):
        assert_busy(call(port, "/v1/requests", 503, headers=revoked_key))
    assert defaults_for(revoke_account) == "0"

    with ThreadPoolExecutor(max_workers=1) as requests:
        with hold(project_lock):
            pending = requests.submit(call, port, "/v1/requests", 401, headers=revoked_key)
            wait_for(lambda: waiting(marker) == 1, "a first-use key should wait before provisioning")
            call(port, revoke_path, 200, method="DELETE", headers=revoke_session)
        denied, headers = pending.result(timeout=5)
    assert denied["error"]["code"] == "unauthorized" and defaults_for(revoke_account) == "0"
    assert_private_response(headers)
    print("PASS revocation during first-use provisioning rolled back the default project")

    email = f"scope-fixture-{token_hex(8)}@example.test"
    guest, _, _ = provision(port, email=email, password=token_hex(24))
    invitation, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST",
                         headers=owner, body={"email": email, "role": "admin"})
    call(port, f"/v1/invitations/{invitation['invitation_id']}/accept", 200, method="POST",
         headers=guest, body={"invitation": invitation["code"]})
    identity, _ = call(port, "/v1/auth/me", 200, headers=guest)
    guest_user = identity["user"]["id"]

    quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=project_headers, body={
        "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
    })
    receipt, _ = call(port, "/v1/requests", 202, method="POST",
                      headers={**project_headers, "Idempotency-Key": token_hex(16)},
                      body={"input": quote["input"], "quote_id": quote["id"], "app_ref": "scope-fixture"})
    location = receipt["status_url"] + "/location"
    found, _ = call(port, location, 200, headers=guest)
    assert found["project_id"] == project
    with ThreadPoolExecutor(max_workers=1) as requests:
        with hold("""
            LOCK TABLE gateway_projects IN ACCESS EXCLUSIVE MODE;
            UPDATE account_members SET role = 'member' WHERE account_id = :'account' AND user_id = :'user';
        """, commit=True, account=account, user=guest_user):
            pending = requests.submit(call, port, location, 404, headers=guest)
            wait_for(lambda: waiting("FROM gateway_projects p LEFT JOIN") == 1, "the location's scope should wait")
        denied, headers = pending.result(timeout=5)
    assert denied["error"]["code"] == "not_found"
    assert_private_response(headers)
    assert call(port, location, 200, headers=owner)[0] == found
    print("PASS a waiting project lookup no longer used the role removed before release")

    def guest_accounts():
        body, _ = call(port, "/v1/accounts", 200, headers=guest)
        return {row["account_id"] for row in body["accounts"]}

    assert account in guest_accounts()
    with ThreadPoolExecutor(max_workers=1) as requests:
        with hold("""
            LOCK TABLE account_members IN ACCESS EXCLUSIVE MODE;
            DELETE FROM account_members WHERE account_id = :'account' AND user_id = :'user';
        """, commit=True, account=account, user=guest_user):
            pending = requests.submit(guest_accounts)
            wait_for(lambda: waiting("FROM account_members m") == 1, "the organization listing should wait")
        assert account not in pending.result(timeout=5)
    print("PASS a waiting organization list excluded the membership removed before release")


def verify_status_isolation(port, session, native, workflow, account, project, query_db, hold_status_tables):
    native_path = native["status_url"]
    model_path = native_path.replace("/v1/requests/", "/v1/model-requests/", 1)
    events_path = f"/v1/requests/{native['id']}/events?account_id={account}&project_id={project}"
    workflow_path = workflow["status_url"]
    execution_path = workflow_path + "&include_execution=true"
    initial, native_headers = call(port, native_path, 200, headers=session)
    run, workflow_headers = call(port, workflow_path, 200, headers=session)
    _, model_headers = call(port, model_path, 200, headers=session)
    native_validator = {**session, "If-None-Match": native_headers["ETag"]}
    model_validator = {**session, "If-None-Match": model_headers["ETag"]}
    run_validator = {**session, "If-None-Match": workflow_headers["ETag"]}

    def waiters():
        return int(query_db("""
            SELECT count(*) FROM pg_locks
            WHERE NOT granted AND mode = 'AccessShareLock'
              AND relation IN ('gateway_requests'::regclass, 'workflow_runs'::regclass)
        """))

    with ThreadPoolExecutor(max_workers=10) as tasks, hold_status_tables():
        reads = [(native_path, native_validator), (model_path, model_validator),
                 (workflow_path, run_validator), (execution_path, session)]
        waiting = [tasks.submit(call, port, url, 503, headers=headers, timeout=4) for url, headers in reads]
        until = monotonic() + 1.5
        while waiters() < 4 and monotonic() < until:
            sleep(0.04)
        assert waiters() == 4
        waiting += [tasks.submit(call, port, events_path, 503, headers=session, timeout=4) for _ in range(6)]
        for _ in range(5):
            sleep(0.04)
            observed = waiters()
            assert observed == 4, f"{observed} status and event reads waited on the held tables"
        call(port, f"/v1/projects?account_id={account}", 200, headers=session, timeout=2)
        for pending in waiting:
            error, headers = pending.result(timeout=4)
            assert error["error"]["code"] == "status_read_busy"
            assert headers.get_all("Retry-After") == ["2"] and "ETag" not in headers
            assert_private_response(headers)

    for url, headers in ((native_path, native_validator), (model_path, model_validator), (workflow_path, run_validator)):
        unchanged, response = call(port, url, 304, headers=headers)
        assert unchanged == b"" and response["ETag"] == headers["If-None-Match"]
        assert_private_response(response)
    assert call(port, native_path, 200, headers=session)[0] == initial
    assert call(port, workflow_path, 200, headers=session)[0] == run
    assert call(port, events_path, 200, headers=session)[0]["id"] == native["id"]
    execution, _ = call(port, execution_path, 200, headers=session)
    assert execution["id"] == workflow["id"] and execution["execution"]["nodes"]
    print("PASS native, model, event, and workflow polling shared four database slots and preserved validators")


def verify_cancellation_isolation(port, peer, session, native, workflow, other, spare, account,
                                  query_db, hold_rows):
    def cancel(replica, receipt, status, headers, *, run=False, model=False):
        target, _, scope = receipt["status_url"].partition("?")
        if model:
            target = target.replace("/v1/requests/", "/v1/model-requests/", 1)
        return call(replica, f"{target}/cancel?{scope}", status, method="POST",
                    body=None if run else {}, headers=headers, timeout=8)

    def waiters():
        return int(query_db("""
            SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
              AND (query LIKE 'UPDATE gateway_requests r SET canceled_at%'
                   OR query LIKE 'UPDATE workflow_runs SET status = ''canceled''%')
        """))

    with ThreadPoolExecutor(max_workers=8) as tasks:
        with hold_rows("SELECT id FROM gateway_requests WHERE id = :'id' FOR UPDATE", id=native["id"]), \
             hold_rows("SELECT id FROM workflow_runs WHERE id = :'id' FOR UPDATE", id=workflow["id"]):
            waiting = [tasks.submit(cancel, port, native, 503, session),
                       tasks.submit(cancel, port, workflow, 503, session, run=True)]
            until = monotonic() + 1.5
            while waiters() < 2 and monotonic() < until:
                sleep(0.04)
            assert waiters() == 2
            waiting += [tasks.submit(cancel, port, native, 503, session, model=True) for _ in range(6)]
            for _ in range(5):
                sleep(0.04)
                observed = waiters()
                assert observed == 2, f"{observed} cancellation transactions waited for one organization"
            assert cancel(port, spare, 200, other)[0]["status"] == "canceled"
            call(port, f"/v1/projects?account_id={account}", 200, headers=session, timeout=2)
            for pending in waiting:
                error, headers = pending.result(timeout=6)
                assert error["error"]["code"] == "cancellation_busy"
                assert headers.get_all("Retry-After") == ["2"]
                assert_private_response(headers)
            assert call(port, native["status_url"], 200, headers=session)[0]["status"] == "queued"
            assert call(port, workflow["status_url"], 200, headers=session)[0]["status"] == "queued"

    result, _ = cancel(peer, native, 200, session)
    assert result["status"] == "canceled" and cancel(port, native, 200, session)[0] == result
    assert cancel(peer, workflow, 204, session, run=True)[0] == b""
    assert cancel(port, workflow, 204, session, run=True)[0] == b""
    print("PASS mixed cancellation contention preserved another tenant's cancellation and recovered across replicas")


def verify_admission_isolation(port, peer, query_db, hold_budget, hold_status_tables, hold_rows):
    session, account, project = provision(port)
    other, other_account, other_project = provision(port)
    spare, spare_account, spare_project = provision(port)
    scope = f"?account_id={account}&project_id={project}"
    for owner, account_id in ((session, account), (other, other_account)):
        call(port, f"/v1/routing-policy?account_id={account_id}", 200, method="PUT", headers=owner, body={
            "expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": 20_000_000},
        })

    def submission(headers, account_id, project_id):
        quote, _ = call(port, f"/v1/quotes/scoped?account_id={account_id}&project_id={project_id}", 200,
                        method="POST", headers=headers, body={
            "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
        })
        return {"account_id": account_id, "project_id": project_id, "quote_id": quote["id"], "input": quote["input"]}

    body = submission(session, account, project)
    independent = submission(other, other_account, other_project)
    spare_body = submission(spare, spare_account, spare_project)
    workflow_base = f"/v1/projects/{project}/workflows"
    query = f"?account_id={account}"
    cap = 5_000_000
    workflow, _ = call(port, workflow_base + query, 201, method="POST", headers=session, body={
        "schema": 1, "title": "Admission isolation fixture", "max_usd_nanos": cap, "inputs": {},
        "nodes": [{"id": "generate", "title": "Generate", "kind": "image", "model": "runtime_image",
                   "max_usd_nanos": cap, "settings": {"prompt": {"source": "fixed", "value": "Synthetic image"},
                                                    "aspect_ratio": {"source": "fixed", "value": "4:3"}}}],
        "outputs": {"image": "generate"},
    })
    trial_path = f"{workflow_base}/{workflow['id']}/test-runs"
    trial = {"inputs": {}, "revision": workflow["revision"]}
    submit_path = "/v1/requests"
    native_headers = [{**session, "Idempotency-Key": token_hex(16)} for _ in range(2)]
    trial_headers = {**session, "Idempotency-Key": token_hex(16)}
    independent_headers = {**other, "Idempotency-Key": token_hex(16)}
    spare_headers = {**spare, "Idempotency-Key": token_hex(16)}

    def state():
        return query_db("""
            SELECT (SELECT count(*) FROM gateway_requests WHERE account_id = :'account'),
              (SELECT count(*) FROM workflow_runs WHERE account_id = :'account'),
              (SELECT credit FROM gateway_submission_limits WHERE account_id = :'account')
        """, account=account)

    def waiters():
        return int(query_db("SELECT count(*) FROM pg_stat_activity WHERE wait_event = 'advisory' "
                            "AND query LIKE '%gateway_monthly_budget:%'"))

    def submit(target, path, headers, payload, status, timeout=26):
        return call(target, path, status, method="POST", headers=headers, body=payload, timeout=timeout)

    def assert_busy(response):
        payload, headers = response
        assert payload["error"]["code"] == "database_busy", payload
        assert headers.get_all("Retry-After") == ["2"] and "Location" not in headers
        assert_private_response(headers)

    initial = state()
    with ThreadPoolExecutor(max_workers=7) as tasks, hold_budget(account):
        waiting = [tasks.submit(submit, port, submit_path, headers, body, 503) for headers in native_headers]
        waiting.append(tasks.submit(submit, port, trial_path + query, trial_headers, trial, 503))
        until = monotonic() + 3
        while waiters() < 3 and monotonic() < until:
            sleep(0.04)
        observed = waiters()
        assert observed == 3, (observed, [task.exception() for task in waiting if task.done()])

        extra = {**session, "Idempotency-Key": token_hex(16)}
        queued = tasks.submit(submit, port, submit_path, extra, body, 503, 3)
        for _ in range(5):
            sleep(0.04)
            count = waiters()
            assert count == 3, f"Observed {count} submission transactions waiting for one organization"
        assert_busy(queued.result(timeout=3))
        submit(port, submit_path, independent_headers, independent, 202, 2)
        with hold_budget(other_account):
            waiting.extend(
                tasks.submit(submit, port, submit_path, {**other, "Idempotency-Key": token_hex(16)}, independent, 503)
                for _ in range(3)
            )
            until = monotonic() + 3
            while waiters() < 6 and monotonic() < until:
                sleep(0.04)
            assert waiters() == 6
            assert_busy(submit(port, submit_path, spare_headers, spare_body, 503, 3))
            assert waiters() == 6
            call(port, "/v1/projects" + query, 200, headers=session, timeout=2)
            for pending in waiting:
                assert_busy(pending.result(timeout=24))
        assert state() == initial

    spare_request, _ = submit(port, submit_path, spare_headers, spare_body, 202)
    _, native_miss = call(peer, submit_path + "/receipt" + scope, 404, headers=native_headers[0])
    _, draft_miss = call(peer, trial_path + "/receipt" + query, 404, headers=trial_headers)
    for headers in (native_miss, draft_miss):
        assert "TokenCraft-Receipt-Checked-At" in headers
    accepted, _ = submit(port, submit_path, native_headers[0], body, 202)
    assert submit(peer, submit_path, native_headers[0], body, 200)[0] == accepted
    run, _ = submit(port, trial_path + query, trial_headers, trial, 202)
    assert submit(peer, trial_path + query, trial_headers, trial, 200)[0] == {**run, "replayed": True}
    assert state().split("|")[:2] == ["1", "1"]
    print("PASS request and draft admissions respected organization and replica capacity, "
          "preserved another tenant's admission, and recovered each retry exactly once")
    verify_status_isolation(port, session, accepted, run, account, project, query_db, hold_status_tables)
    verify_cancellation_isolation(port, peer, session, accepted, run, spare, spare_request, account, query_db, hold_rows)


def verify_admission_credentials(port, peer, psql, directory, pg_env, query_db, hold_budget):
    session, account, project = provision(port)
    scope = f"?account_id={account}"
    project_path = f"/v1/projects/{project}"
    call(port, "/v1/routing-policy" + scope, 200, method="PUT", headers=session, body={
        "expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": 20_000_000},
    })
    account_keys = f"/v1/accounts/{account}/api_keys"
    account_key, _ = call(port, account_keys, 200, method="POST", headers=session,
                          body={"title": "Admission credential fixture"})

    def issue_project_key():
        return call(port, project_path + "/service-principals" + scope, 201, method="POST", headers=session,
                    body={"name": "Admission credential fixture", "scopes": ["requests:submit", "requests:read"],
                          "client_ref": "fixture-client", "attach": False})[0]

    def prepare(secret):
        credential = {"Authorization": "Bearer " + secret, "Idempotency-Key": token_hex(16)}
        quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=credential, body={
            "model": "runtime_image",
            "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
        })
        return credential, {"quote_id": quote["id"], "input": quote["input"]}

    def submit(headers, body, status):
        return call(port, "/v1/requests", status, method="POST", headers=headers, body=body, timeout=12)

    def wait_for_lock(label):
        deadline = monotonic() + 5
        while monotonic() < deadline:
            if query_db("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                        "AND query LIKE '%' || :'label' || '%'", label=label) == "1":
                return
            sleep(0.04)
        raise AssertionError(f"Admission did not wait on {label}")

    def admission_state():
        return query_db(
            "SELECT (SELECT count(*) FROM gateway_requests WHERE account_id = :'account'), "
            "(SELECT coalesce(sum(budget_reserved_usd_nanos), 0) FROM gateway_requests WHERE account_id = :'account'), "
            "(SELECT credit FROM gateway_submission_limits WHERE account_id = :'account')", account=account,
        )

    query_db("INSERT INTO gateway_submission_limits (account_id) VALUES (:'account')", account=account)

    def hold_quota():
        return hold_database_locks(
            (*psql, "-q", "-v", f"account={account}"), directory, pg_env, r"""
                SELECT credit FROM gateway_submission_limits WHERE account_id = :'account' FOR UPDATE
                \gset
            """,
        )

    project_key = issue_project_key()
    principal_key = issue_project_key()
    expiring_key = issue_project_key()
    cases = (
        (account_key["secret"], f"{account_keys}/{account_key['api_key']['id']}", 200),
        (project_key["token"], f"{project_path}/keys/{project_key['id']}{scope}", 204),
        (principal_key["token"], f"{project_path}/service-principals/{principal_key['principal_id']}{scope}", 204),
        (expiring_key["token"], None, None),
    )
    initial = admission_state()
    with ThreadPoolExecutor(max_workers=1) as tasks:
        for secret, target, status in cases:
            headers, body = prepare(secret)
            with (hold_budget(account) if target else hold_quota()):
                pending = tasks.submit(submit, headers, body, 401)
                wait_for_lock("gateway_monthly_budget:" if target else "gateway_consume_submission_credit")
                if target:
                    call(peer, target, status, method="DELETE", headers=session, timeout=3)
                else:
                    query_db("UPDATE gateway_project_keys SET expires_at = clock_timestamp() WHERE id = :'key'",
                             key=expiring_key["id"])
            _, response_headers = pending.result(timeout=10)
            assert_private_response(response_headers)
            assert admission_state() == initial

        original_key = issue_project_key()
        headers, body = prepare(original_key["token"])
        original, _ = submit(headers, body, 202)
        before_replay = admission_state()
        actor = original_key["principal_id"]
        digest = sha256(headers["Idempotency-Key"].encode()).hexdigest()
        with hold_database_locks(
            (*psql, "-q", "-v", f"account={account}", "-v", f"project={project}",
             "-v", f"actor={actor}", "-v", f"digest={digest}"), directory, pg_env, r"""
                SELECT pg_advisory_xact_lock(hashtextextended('gateway_request_admission:' ||
                    jsonb_build_array(:'account'::text, :'project'::text, :'actor'::text, :'digest'::text)::text, 0))
                    AS locked
                \gset
            """,
        ):
            replay = tasks.submit(submit, headers, body, 401)
            wait_for_lock("gateway_request_admission:")
            call(peer, f"{project_path}/keys/{original_key['id']}{scope}", 204, method="DELETE", headers=session)
        _, denied = replay.result(timeout=10)
        assert_private_response(denied)

    rotated, _ = call(peer, f"{project_path}/service-principals/{actor}/keys{scope}", 201,
                      method="POST", headers=session, body={})
    replay, _ = submit({**headers, "Authorization": "Bearer " + rotated["token"]}, body, 200)
    assert replay == original
    assert admission_state() == before_replay
    print("PASS revoked and expired keys rolled back waiting admissions and a rotated key recovered its receipt")


def verify_cancellation_authority(port, peer, query_db, hold_rows):
    owner, account, named = provision(port)
    query = f"?account_id={account}"
    project_path = f"/v1/projects/{named}"
    named_query = f"{query}&project_id={named}"

    def enqueue(project=None):
        scope = named_query if project else query
        quote, _ = call(port, "/v1/quotes/scoped" + scope, 200, method="POST", headers=owner, body={
            "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
        })
        body = {"account_id": account, "project_id": project, "quote_id": quote["id"], "input": quote["input"]}
        response, _ = call(port, "/v1/requests", 202, method="POST", body=body,
                           headers={**owner, "Idempotency-Key": token_hex(16)})
        return response["id"]

    def rest(request, status, headers, scope="", *, model=False):
        base = "/v1/model-requests" if model else "/v1/requests"
        return call(port, f"{base}/{request}/cancel{scope}", status, method="POST", body={}, headers=headers)

    def changes_while_waiting(request, cancel, change):
        with ThreadPoolExecutor(max_workers=1) as clients:
            with hold_rows("SELECT id FROM gateway_requests WHERE id = :'id' FOR UPDATE", id=request):
                pending = clients.submit(cancel)
                until = monotonic() + 5
                while monotonic() < until:
                    if query_db("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                                "AND query LIKE 'UPDATE gateway_requests r SET canceled_at%'") == "1":
                        break
                    sleep(0.04)
                else:
                    raise AssertionError("Cancellation did not wait on its request row")
                updated = change()
            denied, headers = pending.result(timeout=10)
        assert_private_response(headers)
        assert query_db("SELECT canceled_at IS NULL FROM gateway_requests WHERE id = :'id'", id=request) == "t"
        return updated, denied, headers

    def bearer(token):
        return {"Authorization": f"Bearer {token}"}

    keys = f"/v1/accounts/{account}/api_keys"
    issued, _ = call(port, keys, 200, method="POST", headers=owner, body={"title": "Cancellation fixture"})
    request = enqueue()
    changes_while_waiting(request, lambda: rest(request, 401, bearer(issued["secret"])),
                          lambda: call(peer, f"{keys}/{issued['api_key']['id']}", 200,
                                       method="DELETE", headers=owner))
    assert rest(request, 200, owner, query)[0]["status"] == "canceled"

    def issue_project_key():
        return call(peer, project_path + "/service-principals" + query, 201, method="POST", headers=owner, body={
            "name": "Cancellation-only fixture", "scopes": ["requests:cancel"], "attach": False,
        })[0]

    key = issue_project_key()
    request = enqueue(named)
    changes_while_waiting(request, lambda: rest(request, 401, bearer(key["token"]), model=True),
                          lambda: call(peer, f"{project_path}/keys/{key['id']}{query}", 204,
                                       method="DELETE", headers=owner))
    replacement = bearer(issue_project_key()["token"])
    canceled, _ = rest(request, 200, replacement, model=True)
    assert canceled["status"] == "canceled"
    assert rest(request, 200, replacement, model=True)[0] == canceled

    member_email = f"workflow-smoke-{token_hex(8)}@example.test"
    member, _, _ = provision(port, email=member_email)
    invited, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                      body={"email": member_email, "role": "member"})
    call(port, f"/v1/invitations/{invited['invitation_id']}/accept", 200, method="POST", headers=member,
         body={"invitation": invited["code"]})
    identity, _ = call(port, "/v1/auth/me", 200, headers=member)

    def grant(role):
        return call(peer, f"{project_path}/grants/{identity['user']['id']}{query}", 204,
                    method="PUT", headers=owner, body={"role": role})

    grant("developer")
    request = enqueue(named)
    changes_while_waiting(request, lambda: rest(request, 403, member, named_query), lambda: grant("billing_viewer"))
    grant("developer")
    assert rest(request, 200, member, named_query)[0]["status"] == "canceled"
    request = enqueue(named)
    changes_while_waiting(request, lambda: rest(request, 401, member, named_query),
                          lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=member))
    assert rest(request, 200, owner, named_query)[0]["status"] == "canceled"

    _, issue_code, exchange, form = mcp_oauth_fixture(port, owner, account, named, cancel=True)
    tokens = exchange(issue_code(), 200)
    oauth_client = {"client_id": MCP_FIXTURE_CLIENT}

    def tool(request, tokens, expected):
        return call(port, "/mcp", expected, method="POST", headers=bearer(tokens["access_token"]),
                    body={"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                        "name": "cancel_request", "arguments": {"request_id": request},
                    }})

    request = enqueue(named)
    with hold_rows("SELECT id FROM gateway_requests WHERE id = :'id' FOR UPDATE", id=request):
        busy, headers = tool(request, tokens, 200)
        assert_private_response(headers)
        assert busy["result"]["isError"] and "structuredContent" not in busy["result"]
        assert busy["result"]["content"][0]["text"] == "Cancellation is busy. Retry the same cancellation in 2 seconds."
    assert query_db("SELECT canceled_at IS NULL FROM gateway_requests WHERE id = :'id'", id=request) == "t"
    (rotated, _), error, headers = changes_while_waiting(
        request, lambda: tool(request, tokens, 401),
        lambda: form("/token", {**oauth_client, "grant_type": "refresh_token",
                                "refresh_token": tokens["refresh_token"]}, 200),
    )
    assert error == {"error": "invalid_token"} and 'error="invalid_token"' in headers["WWW-Authenticate"]
    assert tool(request, rotated, 200)[0]["result"]["structuredContent"]["status"] == "canceled"
    request = enqueue(named)
    _, error, headers = changes_while_waiting(
        request, lambda: tool(request, rotated, 401),
        lambda: form("/revoke", {**oauth_client, "token": rotated["access_token"]}, 200),
    )
    assert error == {"error": "invalid_token"} and 'error="invalid_token"' in headers["WWW-Authenticate"]
    assert rest(request, 200, owner, named_query)[0]["status"] == "canceled"
    print("PASS pending inference cancellations followed current API keys, browser session and project role, and MCP access tokens")


def verify_member_submission_authority(port, peer, mcp_port, query_db, hold_rows, hold_budget, hold_policy_reads):
    def wait_for_lock(marker):
        deadline = monotonic() + 5
        while monotonic() < deadline:
            if query_db("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                        "AND query LIKE '%' || :'marker' || '%'", marker=marker) == "1":
                return
            sleep(0.04)
        raise AssertionError(f"Expected database wait on {marker}")

    def state(account):
        return query_db("""
            SELECT (SELECT count(*) FROM gateway_requests WHERE account_id = :'account'),
              (SELECT coalesce(sum(budget_reserved_usd_nanos), 0) FROM gateway_requests WHERE account_id = :'account'),
              (SELECT count(*) FROM gateway_provider_runs p JOIN gateway_requests r ON p.request_id = r.id
               WHERE r.account_id = :'account'),
              (SELECT credit FROM gateway_submission_limits WHERE account_id = :'account')
            """, account=account)

    def deny_during_wait(account, lock, marker, submit, change):
        before = state(account)
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with lock:
                result = tasks.submit(submit)
                wait_for_lock(marker)
                replacement = change()
            error, headers = result.result(timeout=10)
        assert_private_response(headers)
        assert state(account) == before
        return replacement, error, headers

    def hold_replay(account, project, actor, key):
        return hold_rows(
            "SELECT pg_advisory_xact_lock(hashtextextended('gateway_request_admission:' || "
            "jsonb_build_array(:'account'::text, :'project'::text, :'actor'::text, :'digest'::text)::text, 0)) AS locked",
            account=account, project=project, actor=actor, digest=sha256(key.encode()).hexdigest(),
        )

    owner, account, project = provision(port)
    email, password = f"workflow-smoke-{token_hex(8)}@example.test", token_hex(24)
    member, _, _ = provision(port, email=email, password=password)
    invited, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                      body={"email": email, "role": "member"})
    call(port, f"/v1/invitations/{invited['invitation_id']}/accept", 200, method="POST", headers=member,
         body={"invitation": invited["code"]})
    identity, _ = call(port, "/v1/auth/me", 200, headers=member)
    user = identity["user"]["id"]
    query = f"?account_id={account}&project_id={project}"

    def grant(role):
        call(peer, f"/v1/projects/{project}/grants/{user}?account_id={account}", 204,
             method="PUT", headers=owner, body={"role": role})

    grant("developer")
    call(port, f"/v1/routing-policy?account_id={account}", 200, method="PUT", headers=owner,
         body={"expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": 20_000_000}})

    def browser_submit(headers, key, expected):
        return call(port, "/v1/requests", expected, method="POST", body=body, timeout=12,
                    headers={**headers, "Idempotency-Key": key})

    quote, _ = call(port, "/v1/quotes/scoped" + query, 200, method="POST", headers=member, body={
        "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
    })
    body = {"account_id": account, "project_id": project, "quote_id": quote["id"], "input": quote["input"]}
    key = token_hex(16)
    _, denied, _ = deny_during_wait(account, hold_budget(account), "gateway_monthly_budget:",
                                    lambda: browser_submit(member, key, 403), lambda: grant("billing_viewer"))
    assert denied["error"]["code"] == "forbidden"
    grant("developer")
    with ThreadPoolExecutor(max_workers=2) as tasks:
        with hold_budget(account):
            admission = tasks.submit(browser_submit, member, key, 202)
            wait_for_lock("gateway_monthly_budget:")
            lookup = tasks.submit(call, peer, "/v1/requests/receipt" + query, 200,
                                  headers={**member, "Idempotency-Key": key}, timeout=4)
            wait_for_lock("gateway_request_admission:")
        accepted, _ = admission.result(timeout=10)
        receipt, headers = lookup.result(timeout=5)
    assert receipt == accepted and headers["Location"] == accepted["status_url"]
    assert_private_response(headers)
    print("PASS native receipt recovery observed an admission committed by another replica")
    _, denied, _ = deny_during_wait(
        account, hold_replay(account, project, user, key), "gateway_request_admission:",
        lambda: browser_submit(member, key, 401),
        lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=member),
    )
    assert denied["error"]["code"] == "unauthorized"
    _, login = call(peer, "/v1/auth/login", 200, method="POST", body={"email": email, "password": password})
    reauthenticated = {"Cookie": login["Set-Cookie"].split(";", 1)[0]}
    replay, _ = browser_submit(reauthenticated, key, 200)
    assert replay == accepted
    _, denied, headers = deny_during_wait(
        account, hold_replay(account, project, user, key), "gateway_request_admission:",
        lambda: call(peer, "/v1/requests/receipt" + query, 401, timeout=4,
                     headers={**reauthenticated, "Idempotency-Key": key}),
        lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=reauthenticated),
    )
    assert denied["error"]["code"] == "unauthorized" and "Location" not in headers
    call(peer, f"/v1/requests/{accepted['id']}/cancel" + query, 200, method="POST", headers=owner, body={})

    with ThreadPoolExecutor(max_workers=2) as tasks:
        with hold_budget(account):
            admission = tasks.submit(browser_submit, owner, token_hex(16), 202)
            wait_for_lock("gateway_monthly_budget:")
            business = tasks.submit(call, peer, f"/v1/accounts/{account}/business", 200,
                                    method="PUT", headers=owner, body={"business_name": "Admission lock fixture"})
            wait_for_lock("FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE")
        accepted, _ = admission.result(timeout=10)
        assert business.result(timeout=10)[0]["business_name"] == "Admission lock fixture"
    call(peer, f"/v1/requests/{accepted['id']}/cancel" + query, 200, method="POST", headers=owner, body={})
    print("PASS browser admissions followed current project permissions and session validity, and avoided account write lock inversion")

    owner, account, project = provision(mcp_port)
    identity, _ = call(mcp_port, "/v1/auth/me", 200, headers=owner)
    actor = f"mcp:{MCP_FIXTURE_CLIENT}:{identity['user']['id']}"
    _, issue, exchange, form = mcp_oauth_fixture(mcp_port, owner, account, project, submit=True, cancel=True)
    tokens = exchange(issue(), 200)

    def tool(tokens, name, args, expected=200):
        return call(mcp_port, "/mcp", expected, method="POST", timeout=12,
                    headers={"Authorization": f"Bearer {tokens['access_token']}"},
                    body={"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}})

    intent = {"model": "runtime_image", "prompt": "Synthetic MCP admission",
              "max_total_usd_nanos": 5_000_000, "media": {"kind": "image", "count": 1, "aspect_ratio": "4:3"}}

    def refresh(tokens):
        return form("/token", {"client_id": MCP_FIXTURE_CLIENT, "grant_type": "refresh_token",
                               "refresh_token": tokens["refresh_token"]}, 200)

    (current, _), denied, headers = deny_during_wait(
        account, hold_policy_reads(), "FROM gateway_routing_policies",
        lambda: tool(tokens, "quote_generation", intent, 401), lambda: refresh(tokens),
    )
    assert denied == {"error": "invalid_token"} and 'error="invalid_token"' in headers["WWW-Authenticate"]
    tokens = current
    quoted, _ = tool(tokens, "quote_generation", intent)
    quote_handle = quoted["result"]["structuredContent"]["quote_handle"]
    print("PASS MCP generation quotes require the current OAuth token after loading routing policy")
    key = token_hex(16)
    request = {"intent": intent, "quote_handle": quote_handle, "idempotency_key": key}
    query_db("INSERT INTO gateway_submission_limits (account_id) VALUES (:'account')", account=account)
    quota = hold_rows("SELECT credit FROM gateway_submission_limits WHERE account_id = :'id' FOR UPDATE", id=account)
    (rotated, _), denied, headers = deny_during_wait(
        account, quota, "gateway_consume_submission_credit", lambda: tool(tokens, "submit_generation", request, 401),
        lambda: refresh(tokens),
    )
    assert denied == {"error": "invalid_token"} and 'error="invalid_token"' in headers["WWW-Authenticate"]
    accepted, _ = tool(rotated, "submit_generation", request)
    receipt = accepted["result"]["structuredContent"]
    assert receipt["duplicate"] is False
    _, denied, headers = deny_during_wait(
        account, hold_replay(account, project, actor, key), "gateway_request_admission:",
        lambda: tool(rotated, "submit_generation", request, 401),
        lambda: form("/revoke", {"client_id": MCP_FIXTURE_CLIENT, "token": rotated["access_token"]}, 200),
    )
    assert denied == {"error": "invalid_token"} and 'error="invalid_token"' in headers["WWW-Authenticate"]
    current = exchange(issue(), 200)
    recovered, _ = tool(current, "submit_generation", request)
    assert recovered["result"]["structuredContent"] == {**receipt, "duplicate": True}
    canceled, _ = tool(current, "cancel_request", {"request_id": receipt["request_id"]})
    assert canceled["result"]["structuredContent"]["status"] == "canceled"
    print("PASS rotated and revoked MCP tokens could not admit work or replay receipts, and reconnection recovered the receipt")


def verify_policy_administration(port, peer, query_db, hold_rows, hold_policy_reads):
    owner, account, project = provision(port)
    login = {"email": f"routing-admin-{token_hex(8)}@example.test", "password": token_hex(24)}
    invite, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                     body={"email": login["email"], "role": "admin"})
    member, _ = call(port, "/v1/auth/signup", 201, method="POST", body={**login, "invitation": invite["code"]})
    account_query = "?" + urlencode({"account_id": account})
    project_query = "?" + urlencode({"account_id": account, "project_id": project})
    org_policy = "/v1/routing-policy" + account_query
    project_policy = "/v1/routing-policy" + project_query
    history = "/v1/routing-policy/history" + project_query
    sharing = "/v1/provider-access"
    compute = "/v1/compute-providers" + project_query
    budgets = f"/v1/projects/{project}/client-budgets"
    client = budgets + "/studio-fixture" + account_query
    connection = "self_hosted/openai_compatible_chat/fixture-chat"
    partner = "openrouter/openai_compatible_chat/fixture-partner"
    cap = {"expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": 25_000_000}}
    share = {"connection_id": connection, "expected_revision": 0,
             "change": {"kind": "share", "projects": [project]}}
    exclude = {"connection_id": partner, "expected_revision": 0, "change": {"kind": "exclude", "excluded": True}}
    fallback = {"expected_revision": 0, "binding": "fixture-chat", "order": ["standby", "primary"]}
    budget = {"expected_revision": 0, "limit_usd_nanos": 5_000_000}

    def login_admin():
        _, headers = call(peer, "/v1/auth/login", 200, method="POST", body=login)
        return {"Cookie": headers["Set-Cookie"].split(";", 1)[0]}

    def state():
        return query_db("""
            SELECT (SELECT count(*) FROM gateway_routing_policies WHERE account_id = :'id'),
                   (SELECT count(*) FROM gateway_client_budgets WHERE account_id = :'id'),
                   (SELECT count(*) FROM account_audit_logs WHERE account_id = :'id'
                      AND event IN ('gateway_routing_policy_changed', 'gateway_client_budget_changed'))
        """, id=account)

    def waiting(marker, expected=1):
        deadline = monotonic() + 5
        while monotonic() < deadline:
            count = query_db("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                             "AND query LIKE '%' || :'marker' || '%'", marker=marker)
            if int(count) == expected:
                return
            sleep(0.04)
        raise AssertionError(f"Expected {expected} policy requests to wait on {marker}")

    def denied(request, code):
        body, headers = request.result(timeout=8)
        assert body["error"]["code"] == code
        assert "revision" not in body and "budgets" not in body
        assert_private_response(headers)

    before = state()
    with ThreadPoolExecutor(max_workers=1) as tasks:
        for path, body in (
            (org_policy, cap),
            (sharing + account_query, share),
            (sharing + project_query, exclude),
            (sharing + project_query, {**exclude, "change": {"kind": "exclude", "excluded": False}}),
            (compute, fallback),
            (compute, {**fallback, "order": None}),
            (client, budget),
            (client, {**budget, "limit_usd_nanos": None}),
        ):
            acting = login_admin()
            with hold_rows("SELECT id FROM accounts WHERE id = :'id' FOR UPDATE", id=account):
                request = tasks.submit(call, port, path, 401, method="PUT", headers=acting, body=body, timeout=12)
                waiting("FROM accounts WHERE id = $1 FOR NO KEY UPDATE")
                call(peer, "/v1/auth/logout", 200, method="POST", headers=acting)
            denied(request, "unauthorized")
            assert state() == before

    def update(path, body, expected=200):
        return call(peer, path, expected, method="PUT", headers=owner, body=body)[0]

    assert update(sharing + account_query, share)["revision"] == 1
    assert update(sharing + project_query, exclude)["revision"] == 1
    assert update(compute, {**fallback, "expected_revision": 1}) == 2
    project_saved = update(project_policy, {**cap, "expected_revision": 2})
    assert project_saved["revision"] == 3
    assert project_saved["policy"]["excluded_connections"] == [partner]
    assert project_saved["policy"]["compute_order"] == {"fixture-chat": fallback["order"]}
    org_saved = update(org_policy, {**cap, "expected_revision": 1})
    assert org_saved["policy"]["connection_projects"] == {connection: [project]}
    update(compute, {**fallback, "expected_revision": 1}, 409)
    assert update(client, budget)["limit_usd_nanos"] == budget["limit_usd_nanos"]
    recorded = state()
    assert recorded == "5|1|6"
    assert update(compute, {**fallback, "expected_revision": 3}) == 3
    assert update(sharing + project_query, {**exclude, "expected_revision": 3})["revision"] == 3
    assert update(client, {**budget, "expected_revision": 1})["revision"] == 1
    assert state() == recorded
    print("PASS waiting routing, sharing, fallback, and client budget changes followed the current administrator")

    preview = {"layer": "project", "policy": {}, "input": {
        "model": "fixture-chat", "workload": {"kind": "text", "max_input_tokens": 256, "max_output_tokens": 32},
    }}
    paths = [
        ("GET", project_policy, None), ("GET", history, None), ("GET", compute, None),
        ("POST", "/v1/routing-policy/preview" + project_query, preview),
        ("GET", budgets + account_query, None), ("GET", client, None),
    ]
    for method, path, body in paths:
        call(port, path, 200, method=method, body=body, headers=owner)
    acting = login_admin()
    with ThreadPoolExecutor(max_workers=len(paths)) as tasks:
        with hold_policy_reads():
            reads = [tasks.submit(call, port, path, 404, method=method, body=body, headers=acting, timeout=12)
                     for method, path, body in paths]
            waiting("FROM gateway_routing_policies", 4)
            waiting("FROM gateway_client_budgets", 2)
            call(peer, f"/v1/accounts/{account}/members/{member['user']['id']}", 200, method="DELETE", headers=owner)
        for read in reads:
            denied(read, "not_found")
    assert state() == recorded
    print("PASS private routing history, previews, compute inventory, and budget reports rechecked a removed administrator")


def verify_admission_pause(port, peer, stop_worker, start_worker, operator, query_db, hold_budget, suspend_account):
    owner_email = f"workflow-smoke-{token_hex(8)}@example.test"
    session, account, project = provision(port, email=owner_email)
    scope = f"?account_id={account}"
    project_path = f"/v1/projects/{project}"
    cap = 5_000_000
    draft, _ = call(port, project_path + "/workflows" + scope, 201, method="POST", headers=session, body={
        "schema": 1, "title": "Cell admission pause", "max_usd_nanos": cap, "inputs": {},
        "nodes": [{"id": "generate", "title": "Generate", "kind": "image", "model": "runtime_image",
                   "max_usd_nanos": cap, "settings": {"prompt": {"source": "fixed", "value": "Synthetic image"},
                                                    "aspect_ratio": {"source": "fixed", "value": "4:3"}}}],
        "outputs": {"image": "generate"},
    })
    management = project_path + f"/workflows/{draft['id']}"
    trial_path = management + "/test-runs" + scope
    trial_body = {"inputs": {}, "revision": draft["revision"]}
    start_worker()
    trial, _ = call(port, trial_path, 202, method="POST", body=trial_body,
                    headers={**session, "Idempotency-Key": token_hex(16)})
    wait_for_run(port, trial, session)
    stop_worker()

    call(port, management + "/versions" + scope, 200, method="POST", headers=session,
         body={"revision": draft["revision"], "active_version": None})
    app, _ = call(port, management + "/apps" + scope, 201, method="POST", headers=session,
                  body={"name": "Pause fixture", "days": 1, "scopes": ["runs:submit", "runs:read"]})
    runs = project_path + f"/workflow-endpoints/{draft['id']}/runs"
    run_body = {"inputs": {}}
    app_key = {"Authorization": f"Bearer {app['secret']}", "Idempotency-Key": token_hex(16)}
    accepted_run, _ = call(port, runs, 202, method="POST", body=run_body, headers=app_key)

    policy = "/v1/routing-policy" + scope
    call(port, policy, 200, method="PUT", headers=session, body={
        "expected_revision": 0, "policy": {"monthly_estimated_budget_usd_nanos": 20_000_000},
    })
    principal, _ = call(port, project_path + "/service-principals" + scope, 201, method="POST", headers=session,
                        body={"name": "Pause fixture", "scopes": ["requests:submit", "requests:read", "usage:read"]})
    auth = {"Authorization": f"Bearer {principal['token']}"}
    quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=auth, body={
        "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
    })
    body = {"quote_id": quote["id"], "input": quote["input"], "app_ref": "pause-fixture"}
    original_key = {**auth, "Idempotency-Key": token_hex(16)}
    blocked_key = {**auth, "Idempotency-Key": token_hex(16)}

    def submit(target, key, status):
        return call(target, "/v1/requests", status, method="POST", body=body, headers=key, timeout=15)

    def expect_pause(response):
        payload, headers = response
        assert payload["error"]["code"] == "admissions_paused", payload
        assert headers.get_all("Retry-After") == ["5"], headers
        assert_private_response(headers)

    def wait(count_query, expected, *, timeout=6, **values):
        until = monotonic() + timeout
        while monotonic() < until:
            if query_db(count_query, **values) == str(expected):
                return
            sleep(0.04)
        raise AssertionError(f"Expected {expected} blocked transactions for {count_query}")

    waiting_table = ("SELECT count(*) FROM pg_locks WHERE relation = 'public.gateway_admission_control'::regclass "
                     "AND NOT granted AND mode = ")
    with ThreadPoolExecutor(max_workers=4) as tasks:
        with hold_budget(account):
            admitting = tasks.submit(submit, port, original_key, 202)
            wait("SELECT count(*) FROM pg_stat_activity WHERE wait_event = 'advisory' "
                 "AND query LIKE '%gateway_monthly_budget:%'", 1)
            pausing = tasks.submit(operator, "pause")
            wait(waiting_table + "'AccessExclusiveLock'", 1)
            retrying = tasks.submit(submit, peer, original_key, 200)
            rejecting = tasks.submit(submit, peer, blocked_key, 503)
            wait(waiting_table + "'AccessShareLock'", 1)
            wait("SELECT count(*) FROM pg_stat_activity WHERE wait_event = 'advisory' "
                 "AND query LIKE '%gateway_request_admission:%'", 1)
        accepted, _ = admitting.result(timeout=10)
        assert pausing.result(timeout=10) == "admissions: paused"
        assert retrying.result(timeout=10)[0] == accepted
        expect_pause(rejecting.result(timeout=10))

    assert operator("status") == "admissions: paused"
    assert operator("pause") == "admissions: paused"
    usage, _ = call(peer, "/v1/usage?app_ref=pause-fixture", 200, headers=auth)
    assert usage["totals"]["requests"] == 1
    call(peer, accepted["status_url"], 200, headers=auth)
    assert ready(port) and ready(peer)

    replay, _ = call(peer, runs, 200, method="POST", body=run_body, headers=app_key)
    assert replay == {**accepted_run, "replayed": True}
    rejected = call(peer, runs, 503, method="POST", body=run_body,
                    headers={**app_key, "Idempotency-Key": token_hex(16)})
    expect_pause(rejected)
    spec, _ = call(peer, runs.removesuffix("/runs") + "/openapi.json", 200, headers=app_key)
    verify_json_response(spec, spec["paths"][runs]["post"], 503, *rejected)
    expect_pause(call(port, trial_path, 503, method="POST", body=trial_body,
                      headers={**session, "Idempotency-Key": token_hex(16)}))
    expect_pause(call(peer, "/v1/chat/completions", 503, method="POST",
                      body={"model": "fixture-partner", "messages": [{"role": "user", "content": "Synthetic"}]},
                      headers={**auth, "Idempotency-Key": token_hex(16)}))

    start_worker()
    finished, _ = wait_for_run(peer, accepted_run, app_key)
    assert finished["steps"][0]["request"]
    wait("SELECT count(*) FROM gateway_requests WHERE app_ref = 'pause-fixture' AND succeeded_at IS NOT NULL", 1)
    assert call(peer, accepted["status_url"], 200, headers=auth)[0]["status"] == "succeeded"

    assert operator("resume") == "admissions: open"
    print("PASS cell pause fenced new admissions across replicas, recovered receipts behind the fence, "
          "and let admitted workflows create children", flush=True)

    account_keys = f"/v1/accounts/{account}/api_keys"
    legacy_key, _ = call(port, account_keys, 200, method="POST", headers=session,
                         body={"title": "Organization status fixture"})
    account_auth = {"Authorization": f"Bearer {legacy_key['secret']}"}
    session_history = f"/v1/requests{scope}&project_id={project}"
    projects = "/v1/projects" + scope
    call(port, "/v1/requests", 200, headers=account_auth)
    call(port, session_history, 200, headers=session)
    call(port, projects, 200, headers=session)

    invitee_email = f"workflow-smoke-{token_hex(8)}@example.test"
    invitee, other_account, other_project = provision(port, email=invitee_email)
    invite, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=session,
                     body={"email": invitee_email, "role": "member"})
    control, _ = call(port, f"/v1/accounts/{other_account}/invitations", 200, method="POST", headers=invitee,
                      body={"email": owner_email, "role": "admin"})
    call(port, f"/v1/invitations/{control['invitation_id']}/accept", 200, method="POST", headers=session,
         body={"invitation": control["code"]})
    invite_code = f"/v1/invitations/{invite['code']}"
    invite_token = "/v1/invitations/" + parse_qs(urlsplit(invite["join_url"]).query)["token"][0]
    accept_invite = f"/v1/invitations/{invite['invitation_id']}/accept"
    call(port, invite_code, 200)
    call(port, invite_token, 200)
    call(port, accept_invite, 404, method="POST", headers=invitee)
    call(port, accept_invite, 403, method="POST", headers=session, body={"invitation": invite["code"]})
    verify_mcp = mcp_account_fixture(port, session, account, project)

    stop_worker()
    queued, _ = submit(port, blocked_key, 202)
    assert queued["id"] != accepted["id"]
    next_app_key = {**app_key, "Idempotency-Key": token_hex(16)}
    queued_run, _ = call(port, runs, 202, method="POST", headers=next_app_key, body=run_body)

    counts = (
        "SELECT (SELECT count(*) FROM gateway_requests WHERE account_id = :'account'), "
        "(SELECT count(*) FROM workflow_runs WHERE account_id = :'account')"
    )
    before = query_db(counts, account=account)
    attempts = (
        ("/v1/requests", body, auth),
        ("/v1/image", {
            "model": "runtime_image", "task": "text_to_image",
            "prompt": "Synthetic image", "aspect_ratio": "4:3",
        }, auth),
        ("/v1/chat/completions", {
            "model": "fixture-partner", "messages": [{"role": "user", "content": "Synthetic"}],
        }, auth),
        (trial_path, trial_body, session),
        (runs, run_body, app_key),
    )
    with ThreadPoolExecutor(max_workers=len(attempts)) as tasks:
        with suspend_account(account):
            pending = [
                tasks.submit(call, port if i % 2 == 0 else peer, path, 404, method="POST",
                             body=payload, headers={**credential, "Idempotency-Key": token_hex(16)}, timeout=15)
                for i, (path, payload, credential) in enumerate(attempts)
            ]
            wait("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                 "AND query LIKE '%FROM accounts WHERE id = $1%FOR SHARE%'", len(pending))
        for request in pending:
            error, headers = request.result(timeout=10)
            assert error["error"]["code"] == "not_found", error
            assert_private_response(headers)
    assert query_db(counts, account=account) == before
    print("PASS five submissions waiting behind organization suspension created no request or workflow rows")

    def change_account_state(status, deleted=False):
        query_db("UPDATE accounts SET status = :'status', "
                 "deleted_at = CASE WHEN :'deleted'::boolean THEN clock_timestamp() END WHERE id = :'account'",
                 status=status, deleted=str(deleted).lower(), account=account)

    for status, deleted in (("closed", False), ("active", True), ("suspended", False)):
        change_account_state(status, deleted)
        for path, expected, credential in (
            ("/v1/requests", 401, account_auth),
            (queued["status_url"], 401, auth),
            (queued_run["status_url"], 401, app_key),
            (session_history, 404, session),
            (projects, 404, session),
            (account_keys, 404, session),
        ):
            _, denied = call(peer, path, expected, headers=credential)
            assert_private_response(denied)
        assert_private_response(submit(peer, blocked_key, 401)[1])
        assert_private_response(call(peer, runs, 401, method="POST", headers=next_app_key, body=run_body)[1])
        assert_private_response(call(peer, projects, 404, method="POST", headers=session,
                                     body={"name": "Unavailable project"})[1])
        call(peer, "/v1/auth/me", 200, headers=session)
        call(peer, f"/v1/projects?account_id={other_account}", 200, headers=session)
        call(peer, invite_code, 404)
        call(peer, invite_token, 404)
        call(peer, accept_invite, 404, method="POST", headers=invitee, body={"invitation": invite["code"]})
        verify_mcp(False, f"{other_account}/{other_project}")

    start_worker()
    wait("SELECT count(*) FROM gateway_requests WHERE id = :'id' AND succeeded_at IS NOT NULL",
         1, timeout=20, id=queued["id"])
    wait("SELECT count(*) FROM workflow_runs WHERE id = :'id' AND status = 'succeeded'",
         1, timeout=20, id=queued_run["id"])
    change_account_state("active")
    assert call(peer, queued["status_url"], 200, headers=auth)[0]["status"] == "succeeded"
    assert call(peer, queued_run["status_url"], 200, headers=app_key)[0]["status"] == "succeeded"
    call(peer, "/v1/requests", 200, headers=account_auth)
    call(peer, session_history, 200, headers=session)
    call(peer, accept_invite, 200, method="POST", headers=invitee, body={"invitation": invite["code"]})
    verify_mcp(True, f"{other_account}/{other_project}")
    print("PASS organization status gates scoped sessions, API keys, invitations and MCP "
          "while admitted requests and workflows complete", flush=True)


def verify_budget_reservations(port, peer, stop_worker, start_worker, query_db, hold_budget, receiver, check_rollout,
                               hold_worker_slots, hold_rows):
    session, account, project = provision(port)
    query = f"?account_id={account}"
    base = f"/v1/projects/{project}"
    estimate, run_cap = 1_250_000, 3_000_000
    empty = {"inputs": {}}
    draft, _ = call(port, base + "/workflows" + query, 201, method="POST", headers=session, body={
        "schema": 1, "title": "Paid workflow fixture", "max_usd_nanos": 8_000_000, "inputs": {},
        "nodes": [{"id": "generate", "title": "Generate", "kind": "image", "model": "runtime_image",
                   "max_usd_nanos": run_cap, "settings": {
                       "prompt": {"source": "fixed", "value": "A synthetic paid image"},
                       "aspect_ratio": {"source": "fixed", "value": "4:3"},
                   }}],
        "outputs": {"image": "generate"},
    })
    manage = base + f"/workflows/{draft['id']}"
    runs = base + f"/workflow-endpoints/{draft['id']}/runs"
    trial, _ = call(port, manage + "/test-runs" + query, 202, method="POST", body={**empty, "revision": draft["revision"]},
                    headers={**session, "Idempotency-Key": token_hex(16)})
    wait_for_run(port, trial, session)
    call(port, manage + "/versions" + query, 200, method="POST", headers=session,
         body={"revision": draft["revision"], "active_version": None})
    app, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session,
                  body={"name": "Paid workflow app", "days": 1, "scopes": ["runs:submit", "runs:read", "runs:cancel"]})
    auth = {"Authorization": "Bearer " + app["secret"]}
    project_policy = "/v1/routing-policy" + query + f"&project_id={project}"
    organization_policy = "/v1/routing-policy" + query
    client_budget = base + f"/client-budgets/{app['app_id']}" + query

    def set_caps(revision, total_limit, app_limit):
        policy = {"expected_revision": revision, "policy": {"monthly_estimated_budget_usd_nanos": total_limit}}
        for path in (organization_policy, project_policy):
            candidate = policy
            if path == project_policy:
                candidate = {**policy, "policy": {**policy["policy"], "allowed_providers": ["self_hosted"]}}
            call(port, path, 200, method="PUT", headers=session, body=candidate)
        call(port, client_budget, 200, method="PUT", headers=session,
             body={"expected_revision": revision, "limit_usd_nanos": app_limit})

    def assert_on_hold(total, application):
        for path in (organization_policy, project_policy):
            report, _ = call(peer, path, 200, headers=session)
            assert report["monthly_budget"]["reserved_usd_nanos"] == str(total)
        report, _ = call(peer, client_budget, 200, headers=session)
        assert report["reserved_usd_nanos"] == str(application)

    set_caps(0, estimate + run_cap, run_cap)
    assert_on_hold(estimate, 0)
    spec, _ = call(port, runs.removesuffix("/runs") + "/openapi.json", 200, headers=auth)
    stop_worker()
    attempts = [{**auth, "Idempotency-Key": token_hex(16)} for _ in range(2)]
    with ThreadPoolExecutor(max_workers=2) as threads:
        pending = [threads.submit(call, target, runs, (202, 409), method="POST", body=empty, headers=headers)
                   for target, headers in zip((port, peer), attempts)]
        outcomes = [future.result() for future in pending]
    (denied,) = [index for index, (payload, _) in enumerate(outcomes) if "error" in payload]
    error, response = outcomes[denied]
    verify_json_response(spec, spec["paths"][runs]["post"], 409, error, response)
    assert error["error"]["code"] == "monthly_budget_exceeded"
    receipt, _ = outcomes[1 - denied]
    assert_on_hold(estimate + run_cap, run_cap)
    check_rollout(run_cap)
    replay, _ = call(peer, runs, 200, method="POST", body=empty, headers=attempts[1 - denied])
    assert replay == {**receipt, "replayed": True}

    standalone, _ = call(port, base + "/service-principals" + query, 201, method="POST", headers=session,
                         body={"name": "Shared budget check", "scopes": ["requests:submit"]})
    direct = {"Authorization": "Bearer " + standalone["token"]}
    quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=direct,
                    body={"model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"}})
    blocked, _ = call(peer, "/v1/requests", 409, method="POST", body={"quote_id": quote["id"], "input": quote["input"]},
                      headers={**direct, "Idempotency-Key": token_hex(16)})
    assert blocked["error"]["code"] == "monthly_budget_exceeded"
    call(peer, receipt["status_url"] + "/cancel", 204, method="POST", headers=auth)
    assert_on_hold(estimate, 0)

    accepted, _ = call(peer, runs, 202, method="POST", body=empty, headers=attempts[denied])
    start_worker()
    finished, _ = wait_for_run(peer, accepted, auth)
    assert len(finished["steps"]) == 1
    assert_on_hold(estimate * 2, estimate)
    print("PASS shared workflow budget across replicas and native requests, receipt replay, cancellation, and child transfer")

    set_caps(1, 7_000_000, 7_000_000)
    stop_worker()
    crossing, _ = call(port, runs, 202, method="POST", body=empty, headers={**auth, "Idempotency-Key": token_hex(16)})
    assert_on_hold(estimate * 2 + run_cap, estimate + run_cap)
    run_id = crossing["id"]
    query_db("UPDATE workflow_runs SET budget_month_start = budget_month_start - interval '1 month' WHERE id = :'run'",
             run=run_id)
    assert_on_hold(estimate * 2, estimate)
    start_worker()
    crossover, _ = wait_for_run(port, crossing, auth)
    (step,) = crossover["steps"]
    pinned = query_db(
        "SELECT (r.workflow_budget_month_start = w.budget_month_start)::text || '|' || w.budget_remaining_usd_nanos "
        "FROM gateway_requests r CROSS JOIN workflow_runs w WHERE w.id = :'run' AND r.id = :'child'",
        run=run_id, child=step["request"],
    )
    assert pinned == f"true|{run_cap - estimate}"
    assert_on_hold(estimate * 2, estimate)
    print("PASS newly admitted child keeps the original UTC month and releases unused hold after completion")

    subscription, _ = call(port, base + "/webhooks" + query, 201, method="POST", headers=session, body={
        "name": "Expired workflow fixture", "destination_id": "fixture", "workflow_app_id": app["app_id"],
    })
    listing = base + "/webhook-deliveries"

    def wait_for_db(statement, message, **values):
        until = monotonic() + 10
        while monotonic() < until:
            if query_db(statement, **values) == "t":
                return
            sleep(0.1)
        raise RuntimeError(message)

    def enqueue():
        admitted, _ = call(port, runs, 202, method="POST", body=empty,
                           headers={**auth, "Idempotency-Key": token_hex(16)})
        return admitted

    def expect_expired(admitted):
        run = admitted["id"]
        wait_for_db("SELECT status = 'expired' FROM workflow_runs WHERE id = :'run'",
                    "The worker did not expire the due run", run=run)
        status, headers = call(peer, admitted["status_url"], 200, headers=auth)
        assert status["status"] == "expired" and status["error"] == "run_deadline_exceeded"
        assert status.get("outputs") is None
        call(port, admitted["status_url"], 304, headers={**auth, "If-None-Match": headers["ETag"]})
        no_child = query_db("SELECT NOT EXISTS (SELECT 1 FROM gateway_requests WHERE actor_id = :'run')", run=run)
        assert no_child == "t"
        assert_on_hold(estimate * 2, estimate)
        delivery = verify_signed_delivery(port, listing, query, session, receiver, subscription, "workflow.run.expired", {
            "run_id": run, "workflow_id": draft["id"], "project_id": project, "workflow_version": 1,
            "status": "expired", "fetch_url": admitted["status_url"],
        })
        assert delivery["workflow_run_id"] == run

    stop_worker()
    unreadable = enqueue()
    query_db("UPDATE workflow_runs SET content = decode('00','hex'), deadline = now() - interval '1 second', "
             "next_at = now() - interval '1 second' WHERE id = :'run'", run=unreadable["id"])
    assert_on_hold(estimate * 2 + run_cap, estimate + run_cap)
    operations, _ = call(port, "/v1/operations/queues" + query + f"&project_id={project}", 200, headers=session)
    assert operations["workflows"]["queued"]["count"] == operations["workflows"]["overdue"] == 1
    assert operations["workflows"]["due_queued"] == 0
    start_worker()
    expect_expired(unreadable)
    preserved = query_db("SELECT encode(content, 'hex') FROM workflow_runs WHERE id = :'run'", run=unreadable["id"])
    assert preserved == "00"
    print("PASS unreadable checkpoint still expires, releases budget, and produces one signed terminal event")

    stop_worker()
    overdue = enqueue()
    query_db("UPDATE workflow_runs SET next_at = now() + interval '1 hour' WHERE id = :'run'", run=overdue["id"])
    assert_on_hold(estimate * 2 + run_cap, estimate + run_cap)
    with hold_worker_slots() as (first, second):
        query_db("UPDATE workflow_runs SET deadline = now() - interval '1 second', "
                 "next_at = now() - interval '1 second' WHERE id = :'run'", run=overdue["id"])
        wait_for_db(
            "SELECT status = 'expired' AND (SELECT count(*) FROM workflow_runs "
            "WHERE id IN (:'first', :'second') AND status = 'queued' AND lease = 1) = 2 "
            "FROM workflow_runs WHERE id = :'run'",
            "The deadline did not release the run while both worker slots were occupied",
            run=overdue["id"], first=first, second=second,
        )
        assert_on_hold(estimate * 2, estimate)
        assert query_db("SELECT count(*) FROM gateway_webhook_deliveries WHERE workflow_run_id = :'run'",
                        run=overdue["id"]) == "1"
    expect_expired(overdue)
    print("PASS deadline expiration releases the budget and records one signed event with both worker slots occupied")

    stop_worker()
    delayed = enqueue()
    with hold_budget(account):
        query_db("UPDATE workflow_runs SET deadline = clock_timestamp() + interval '5 seconds' WHERE id = :'run'",
                 run=delayed["id"])
        start_worker()
        wait_for_db("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event = 'advisory' "
                    "AND query LIKE '%gateway_monthly_budget:%')",
                    "Child admission did not reach the held budget lock")
        wait_for_db("SELECT next_at = deadline AND clock_timestamp() >= deadline FROM workflow_runs WHERE id = :'run'",
                    "The lease did not end at the run deadline", run=delayed["id"])
    expect_expired(delayed)
    print("PASS a child blocked on budget cannot commit after its lease reaches the run deadline")

    def set_credits(credits):
        # Freeze refill while checking exact costs. A debit must still use the real SQL function.
        query_db("UPDATE gateway_submission_limits SET requests_per_minute = 60, credit = :'balance', "
                 "refilled_at = clock_timestamp() + interval '1 hour' WHERE account_id = :'account'",
                 balance=credits * 60_000_000, account=account)

    stop_worker()
    set_credits(1)
    quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=direct,
                    body={"model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"}})
    direct_receipt, _ = call(port, "/v1/requests", 202, method="POST",
                             body={"quote_id": quote["id"], "input": quote["input"]},
                             headers={**direct, "Idempotency-Key": token_hex(16)})
    draft_denied, draft_headers = call(peer, manage + "/test-runs" + query, 429, method="POST",
                                      body={**empty, "revision": draft["revision"]},
                                      headers={**session, "Idempotency-Key": token_hex(16)})
    assert draft_denied["error"]["code"] == "submission_rate_limit" and int(draft_headers["Retry-After"]) == 1
    assert_on_hold(estimate * 3, estimate)

    set_caps(2, 10_000_000, 10_000_000)
    set_credits(1)
    attempts = [{**auth, "Idempotency-Key": token_hex(16)} for _ in range(2)]
    with ThreadPoolExecutor(max_workers=2) as threads:
        pending = [threads.submit(call, target, runs, (202, 429), method="POST", body=empty, headers=headers)
                   for target, headers in zip((port, peer), attempts)]
        outcomes = [future.result() for future in pending]
    (denied,) = [index for index, (payload, _) in enumerate(outcomes) if "error" in payload]
    error, response = outcomes[denied]
    verify_json_response(spec, spec["paths"][runs]["post"], 429, error, response, expected_headers=("Retry-After",))
    assert error["error"]["code"] == "submission_rate_limit" and int(response["Retry-After"]) == 1
    receipt, _ = outcomes[1 - denied]
    replay, _ = call(port, runs, 200, method="POST", body=empty, headers=attempts[1 - denied])
    assert replay == {**receipt, "replayed": True}
    assert_on_hold(estimate * 3 + run_cap, estimate + run_cap)

    start_worker()
    wait_for_db("SELECT status = 'queued' AND revision > 1 AND next_at > now() FROM workflow_runs WHERE id = :'run'",
                "The workflow worker did not defer its generation step at the quota", run=receipt["id"])
    assert query_db("SELECT NOT EXISTS (SELECT 1 FROM gateway_requests WHERE actor_id = :'run')",
                    run=receipt["id"]) == "t"
    set_credits(1)
    finished, _ = wait_for_run(peer, receipt, auth)
    assert len(finished["steps"]) == 1
    assert query_db("SELECT credit FROM gateway_submission_limits WHERE account_id = :'account'",
                    account=account) == "0"
    assert_on_hold(estimate * 4, estimate * 2)
    print("PASS shared submission quota for native requests, draft tests, concurrent published runs, replay, and deferred generation")

    status = receipt["status_url"]
    console = status + query + "&include_execution=true"
    child = finished["steps"][0]["request"]

    def before_retirement():
        view, headers = call(port, console, 200, headers=session)
        assert any("no-store" in value for value in headers.get_all("Cache-Control", [])), headers
        assert not view["execution"]["evidence_expired"]
        (node,) = view["execution"]["nodes"]
        assert node["status"] == "succeeded" and node["request"] == child
        return node

    original_step = before_retirement()
    app_view, _ = call(port, status + "?include_execution=true", 200, headers=auth)
    assert "execution" not in app_view
    sibling, _ = call(port, "/v1/projects" + query, 201, method="POST", headers=session,
                      body={"name": "Another history scope"})
    call(port, console.replace(f"/projects/{project}/", f"/projects/{sibling['id']}/"), 404, headers=session)

    # Reproduce the state left by the retention worker without waiting for its minute-long sweep.
    query_db("UPDATE workflow_runs SET content = NULL WHERE id = :'run'", run=receipt["id"])
    retained, _ = call(peer, console, 200, headers=session)
    assert retained["execution"]["evidence_expired"] and "outputs" not in retained and not retained["steps"]
    (step,) = retained["execution"]["nodes"]
    assert step == original_step and step["title"] == "Generate"
    assert step["request_status"] == "succeeded" and step["provider"] == "self_hosted"
    assert step["admitted_at"] and step["finished_at"]
    print("PASS the session-only execution timeline retains its scoped request trace after run content expires")

    parents = base + "/workflow-activity/parents/"
    parent, _ = call(port, parents + child + query, 200, headers=session)
    assert parent == {"workflow_id": draft["id"], "run_id": receipt["id"], "title": "Paid workflow fixture"}
    direct_parent, _ = call(port, parents + direct_receipt["id"] + query, 200, headers=session)
    assert direct_parent is None
    sibling_parents = f"/v1/projects/{sibling['id']}/workflow-activity/parents/"
    sibling_parent, _ = call(port, sibling_parents + child + query, 200, headers=session)
    assert sibling_parent is None
    call(port, parents + child + query, 401, headers=auth)
    print("PASS a retained request finds its parent only through the matching project session")

    def expect_success_event(admitted, reference=None):
        data = {
            "run_id": admitted["id"], "workflow_id": draft["id"], "project_id": project, "workflow_version": 1,
            "status": "succeeded", "fetch_url": admitted["status_url"],
        }
        if reference is not None:
            data["client_ref"] = reference
        delivery = verify_signed_delivery(port, listing, query, session, receiver, subscription,
                                          "workflow.run.succeeded", data)
        assert delivery["workflow_run_id"] == admitted["id"]

    expect_success_event(receipt)

    client_field = spec["paths"][runs]["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]
    assert client_field["client_ref"]["type"] == "string"
    references = ("studio-alpha", "studio-beta")

    def client_limit(reference, revision, limit):
        path = base + f"/client-budgets/{reference}" + query
        call(port, path, 200, method="PUT", headers=session,
             body={"expected_revision": revision, "limit_usd_nanos": limit})

    def budget_for(reference):
        view, _ = call(peer, base + f"/client-budgets/{reference}" + query, 200, headers=session)
        return int(view["reserved_usd_nanos"])

    # Disable shared org and project caps so the concurrent requests use their client and app locks.
    set_caps(3, None, estimate * 2 + run_cap + 100_000)
    for reference in references:
        client_limit(reference, 0, run_cap)
    set_credits(20)
    stop_worker()
    bodies = [{**empty, "client_ref": reference} for reference in references]
    attempts = [{**auth, "Idempotency-Key": token_hex(16)} for _ in references]
    with ThreadPoolExecutor(max_workers=2) as threads:
        pending = [threads.submit(call, target, runs, (202, 409), method="POST", body=body, headers=headers)
                   for target, body, headers in zip((port, peer), bodies, attempts)]
        results = [future.result()[0] for future in pending]
    (winner,) = [index for index, result in enumerate(results) if "status_url" in result]
    loser = 1 - winner
    assert results[loser]["error"]["code"] == "monthly_budget_exceeded"
    assert budget_for(app["app_id"]) == estimate * 2 + run_cap
    assert budget_for(references[winner]) == run_cap and budget_for(references[loser]) == 0
    replay, _ = call(peer, runs, 200, method="POST", body=bodies[winner], headers=attempts[winner])
    assert replay == {**results[winner], "replayed": True}
    changed, _ = call(peer, runs, 409, method="POST", body=bodies[loser], headers=attempts[winner])
    assert changed["error"]["code"] == "conflict"
    call(peer, runs, 400, method="POST", body={**empty, "client_ref": "customer with spaces"}, headers=attempts[winner])

    start_worker()
    first, _ = wait_for_run(port, results[winner], auth)
    expect_success_event(results[winner], references[winner])
    assert budget_for(app["app_id"]) == estimate * 3
    assert budget_for(references[winner]) == estimate
    set_caps(4, None, 20_000_000)
    client_limit(references[loser], 1, run_cap - 1)
    denied, _ = call(peer, runs, 409, method="POST", body=bodies[loser], headers=attempts[loser])
    assert denied["error"]["code"] == "monthly_budget_exceeded"
    client_limit(references[loser], 2, run_cap)
    accepted, _ = call(peer, runs, 202, method="POST", body=bodies[loser], headers=attempts[loser])
    second, _ = wait_for_run(port, accepted, auth)
    expect_success_event(accepted, references[loser])
    assert budget_for(app["app_id"]) == estimate * 4

    requests = [first, second]
    clients = [references[winner], references[loser]]
    for item, reference in zip(requests, clients):
        assert item["client_ref"] == reference and budget_for(reference) == estimate
        child = item["steps"][0]["request"]
        filters = query + f"&project_id={project}&client_ref={reference}"
        history, _ = call(port, "/v1/requests" + filters, 200, headers=session)
        assert [entry["id"] for entry in history["requests"]] == [child]
        usage, _ = call(peer, "/v1/usage" + filters, 200, headers=session)
        assert usage["totals"]["requests"] == 1 and usage["totals"]["estimated_usd_nanos"] == str(estimate)
        parent, _ = call(port, parents + child + query, 200, headers=session)
        assert parent["run_id"] == item["id"]
        timeline, _ = call(peer, runs + f"/{item['id']}" + query + "&include_execution=true", 200, headers=session)
        assert timeline["execution"]["nodes"][0]["request"] == child

    bound, _ = call(port, base + "/service-principals" + query, 201, method="POST", headers=session,
                    body={"name": "One workflow customer", "scopes": ["requests:read", "usage:read"],
                          "client_ref": clients[0]})
    credential = {"Authorization": "Bearer " + bound["token"]}
    history, _ = call(peer, "/v1/requests", 200, headers=credential)
    assert [entry["id"] for entry in history["requests"]] == [requests[0]["steps"][0]["request"]]
    usage, _ = call(peer, "/v1/usage", 200, headers=credential)
    assert usage["client_ref"] == clients[0] and usage["totals"]["requests"] == 1
    call(peer, f"/v1/usage?client_ref={clients[1]}", 404, headers=credential)
    print("PASS shared workflow key attributes customers in signed webhook retries, traces, and usage under app and client budgets")

    stop_worker()
    reference = "cancel-fixture"
    pending = []
    for target in (port, peer):
        receipt, _ = call(target, runs, 202, method="POST", body={**empty, "client_ref": reference},
                          headers={**auth, "Idempotency-Key": token_hex(16)})
        pending.append(receipt)
    target, neighbor = pending
    fixture_keys = {"run": target["id"], "neighbor": neighbor["id"]}
    initial = query_db("SELECT encode(content, 'hex') FROM workflow_runs WHERE id = :'run'", **fixture_keys)
    query_db("""
        CREATE FUNCTION delay_workflow_fixture_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.actor_id IN (TG_ARGV[0], TG_ARGV[1]) THEN
                NEW.dispatch_after := clock_timestamp() + interval '10 minutes';
            END IF;
            RETURN NEW;
        END;
        $$;
        CREATE TRIGGER delay_workflow_fixture_dispatch BEFORE INSERT ON gateway_requests
            FOR EACH ROW EXECUTE FUNCTION delay_workflow_fixture_dispatch(:'run', :'neighbor')
        """, **fixture_keys)
    start_worker()
    try:
        wait_for_db("SELECT count(*) = 2 FROM gateway_requests WHERE actor_id IN (:'run', :'neighbor')",
                    "Workflow workers did not admit both children", **fixture_keys)
    finally:
        stop_worker()
        query_db("DROP TRIGGER delay_workflow_fixture_dispatch ON gateway_requests; "
                 "DROP FUNCTION delay_workflow_fixture_dispatch()")
    # Reproduce the durable child admission and pre-checkpoint state left by a worker crash.
    query_db("UPDATE workflow_runs SET content = decode(:'content', 'hex') WHERE id = :'run'",
             content=initial, run=target["id"])
    snapshot, _ = call(port, target["status_url"], 200, headers=auth)
    assert snapshot["steps"] == []
    assert budget_for(reference) == run_cap * 2
    cancel = target["status_url"] + "/cancel"
    original_run = query_db("SELECT ROW(status, lease, revision) FROM workflow_runs WHERE id = :'run'", **fixture_keys)
    with hold_rows("SELECT id FROM gateway_requests WHERE actor_id = :'run' FOR UPDATE", **fixture_keys):
        busy, headers = call(port, cancel, 503, method="POST", headers=auth, timeout=8)
        assert busy["error"]["code"] == "cancellation_busy"
        assert headers.get_all("Retry-After") == ["2"]
        assert_private_response(headers)
        assert query_db("SELECT ROW(status, lease, revision) FROM workflow_runs WHERE id = :'run'", **fixture_keys) == original_run
        assert query_db("SELECT canceled_at IS NULL FROM gateway_requests WHERE actor_id = :'run'", **fixture_keys) == "t"
        assert query_db("SELECT count(*) FROM gateway_webhook_deliveries WHERE workflow_run_id = :'run'", **fixture_keys) == "0"
        assert budget_for(reference) == run_cap * 2
    print("PASS child cleanup timeout rolled back the workflow cancellation, budget release, and webhook")
    with ThreadPoolExecutor(max_workers=2) as threads:
        with hold_rows("SELECT id FROM workflow_runs WHERE id = :'id' FOR UPDATE", id=target["id"]):
            attempts = [threads.submit(call, replica, cancel, 204, method="POST", headers=auth)
                        for replica in (port, peer)]
            wait_for_db(
                "SELECT count(*) = 2 FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                "AND query LIKE '%UPDATE workflow_runs SET status = ''canceled''%'",
                "Both cancellation attempts did not reach the run lock",
            )
        for retry in attempts:
            assert retry.result(timeout=10)[0] == b""
    stored, _ = call(peer, target["status_url"], 200, headers=auth)
    assert stored["status"] == "canceled"
    assert query_db("SELECT count(*) FROM gateway_webhook_deliveries WHERE workflow_run_id = :'run'",
                    run=target["id"]) == "1"
    assert query_db("SELECT (canceled_at IS NOT NULL AND dispatched_at IS NULL) FROM gateway_requests "
                    "WHERE actor_id = :'run'", run=target["id"]) == "t"
    assert query_db("SELECT (canceled_at IS NULL AND dispatched_at IS NULL) FROM gateway_requests "
                    "WHERE actor_id = :'neighbor'", neighbor=neighbor["id"]) == "t"
    assert budget_for(reference) == run_cap

    # Record an already-authorized paid dispatch on the synthetic sibling request.
    query_db("UPDATE gateway_requests SET billable_dispatch_at = clock_timestamp() WHERE actor_id = :'neighbor'",
             neighbor=neighbor["id"])
    call(peer, neighbor["status_url"] + "/cancel", 204, method="POST", headers=auth)
    assert query_db("SELECT (canceled_at IS NULL AND billable_dispatch_at IS NOT NULL) FROM gateway_requests "
                    "WHERE actor_id = :'neighbor'", neighbor=neighbor["id"]) == "t"
    assert budget_for(reference) == estimate
    start_worker()
    print("PASS concurrent cancellation retries stopped an uncheckpointed child once, released unused budget, "
          "and preserved another run's child and a paid dispatch")


class ComputeFixture(BaseHTTPRequestHandler):
    def json_reply(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass

    def do_GET(self):
        if self.path != "/v1/models":
            return self.json_reply(404, {})
        models = [] if self.server.throttled else [{"id": self.server.model}]
        self.json_reply(200, {"data": models})

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            return self.json_reply(404, {})
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if payload["model"] != self.server.model or payload["stream"]:
            return self.json_reply(400, {"error": {"message": "unexpected fixture request"}})
        self.server.requests += 1
        self.server.trace_headers.append((self.headers.get("traceparent"),
                                          self.headers.get("tracestate"), self.headers.get("baggage")))
        if self.server.throttled:
            return self.json_reply(429, {"error": {"message": "fixture capacity busy"}})
        if self.server.rejects:
            return self.json_reply(400, {"error": {"message": "private fixture supplier error"}})
        self.json_reply(200, {
            "id": "completion-" + self.server.label,
            "model": self.server.model,
            "choices": [{"message": {"content": self.server.label}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 1},
        })


@contextmanager
def compute_profile(directory):
    catalog = json.loads((FIXTURES / "runtime-catalog.json").read_bytes())
    bindings = []
    probes = []
    servers = {}
    location = {"cloud": "local", "region": "workstation"}
    with ExitStack() as stack:
        for supplier, group, upstream, replicas in (
            ("self_hosted", "fixture-chat", "local-chat", ("primary", "standby")),
            ("openrouter", "fixture-partner", "partner-chat", ("partner",)),
        ):
            offer = {
                "id": group, "provider": supplier, "model": group, "adapter": "openai_compatible_chat",
                "local_binding": group, "upstream_model": upstream,
                "pricing": {"kind": "text", "usd_nanos_per_1000_input_tokens": 0,
                            "usd_nanos_per_1000_output_tokens": 0},
            }
            if supplier == "openrouter":
                offer["capabilities"] = [{
                    "kind": "chat", "features": ["text_output", "tool_calls"], "output": {"formats": ["json"]},
                }]
            catalog["offers"].append(offer)
            targets = []
            for index, label in enumerate(replicas):
                server = stack.enter_context(HTTPServer((HOST, 0), ComputeFixture))
                server.label = label
                server.model = upstream
                server.throttled = label == "primary"
                server.rejects = False
                server.requests = 0
                server.trace_headers = []
                thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
                thread.start()
                stack.callback(thread.join, 2)
                stack.callback(server.shutdown)
                servers[label] = server
                targets.append({
                    "id": label, "location": location, "zone": "test", "priority": index,
                    "endpoint": f"http://{HOST}:{server.server_port}/v1/chat/completions",
                    "retry_on_rate_limit": server.throttled,
                })
                probes.append({"provider": supplier, "stack": group, "target": label, "id": "fixture-" + label})
            bindings.append({"name": group, "allowed_locations": [location], "targets": targets})
        catalog_path = directory / "operations-catalog.json"
        bindings_path = directory / "operations-bindings.json"
        catalog_path.write_text(json.dumps(catalog))
        bindings_path.write_text(json.dumps({"version": 1, "cell": "fixture", "bindings": bindings}))
        yield {"catalog": str(catalog_path), "bindings": str(bindings_path), "probes": probes}, servers


def verify_pending_publication_sample(directory, psql, pg_env, account, project):
    script = directory / "monitor-old-publication.sql"
    script.write_text("""
        BEGIN;
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest, model, offer_id, provider,
            quote, adapter, estimated_usd_nanos, created_at, dispatched_at
        ) VALUES (
            'req_77777777777777777777777777', :'account', :'project', 'ops-fixture', repeat('7', 64), repeat('8', 64),
            'publication_fixture', 'publication_fixture', 'publication_fixture',
            '{"input":{"workload":{"kind":"image"}}}', 'connector_queue', 0,
            now() - interval '30 minutes', now() - interval '16 minutes'
        );
        INSERT INTO gateway_provider_runs (
            request_id, binding_digest, upstream_model, upstream_handle, accepted_at, result_observed_at,
            queue_state, poll_after, poll_deadline
        ) VALUES (
            'req_77777777777777777777777777', repeat('9', 64), 'fixture-model', 'fixture-handle',
            now() - interval '12 minutes', now() - interval '5 minutes', 'completed',
            now() + interval '1 minute', now() + interval '3 minutes'
        );
        SET LOCAL ROLE tokencraft_monitor_smoke;
        SELECT jsonb_build_object(
            'scoped', tokencraft_monitor.sample(
                '["publication_fixture"]', '[]', '{"local":[],"connector":[]}', 0, :'account', :'project'),
            'sibling', tokencraft_monitor.sample(
                '["publication_fixture"]', '[]', '{"local":[],"connector":[]}', 0, :'account', 'gprj_publication_sibling')
        );
        ROLLBACK;
    """, encoding="utf-8")
    evidence = json.loads(command(*psql, "-q", "-v", "ON_ERROR_STOP=1", "-v", f"account={account}",
                                  "-v", f"project={project}", "-f", script, cwd=directory, env=pg_env))
    scoped = evidence["scoped"]
    assert "publication_fixture" not in scoped["provider"]
    assert scoped["publication_pending_capped"] is False
    assert scoped["publication"] == [{
        "provider": "publication_fixture", "workload": "image", "observed": 0, "published": 0,
        "unconfirmed": 0, "p95_seconds": None, "pending": 1, "oldest_pending_seconds": 300,
    }]
    assert evidence["sibling"]["publication"] == []
    print("PASS Operations sampled a pending publication after its admission aged out of the traffic cohort")


def verify_fallback_rejection_sample(directory, psql, pg_env, account, project):
    script = directory / "monitor-fallback-rejection.sql"
    script.write_text("""
        BEGIN;
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest, model, offer_id, provider,
            quote, adapter, estimated_usd_nanos, created_at, dispatched_at, succeeded_at
        ) VALUES (
            'req_88888888888888888888888888', :'account', :'project', 'ops-fixture', repeat('8', 64), repeat('9', 64),
            'route_fixture', 'previous_offer', 'alternate_fixture',
            '{"input":{"workload":{"kind":"image"}}}', 'connector_queue', 0,
            now() - interval '5 minutes', now() - interval '4 minutes', now() - interval '1 minute'
        );
        INSERT INTO gateway_provider_runs (
            request_id, binding_digest, upstream_model, upstream_handle, accepted_at, result_observed_at,
            queue_state, route_retries
        ) VALUES (
            'req_88888888888888888888888888', repeat('8', 64), 'fixture-model', 'fixture-handle',
            now() - interval '3 minutes', now() - interval '1 minute', 'completed',
            '[
              {"decision":{"offer_id":"previous_offer","next_offer_id":"previous_offer","delay_ms":1000}},
              {"kind":"offer_fallback","decision":{
                "offer_id":"previous_offer","next_offer_id":"alternate_offer",
                "previous_provider":"previous_fixture","next_provider":"alternate_fixture","reason":"connector_rejected"
              }}
            ]'
        );
        SET LOCAL ROLE tokencraft_monitor_smoke;
        SELECT jsonb_build_object(
            'scoped', tokencraft_monitor.sample(
                '["previous_fixture","alternate_fixture"]', '[]', '{"local":[],"connector":[]}', 0, :'account', :'project'),
            'unmonitored_alternate', tokencraft_monitor.sample(
                '["previous_fixture"]', '[]', '{"local":[],"connector":[]}', 0, :'account', :'project'),
            'sibling', tokencraft_monitor.sample(
                '["previous_fixture","alternate_fixture"]', '[]', '{"local":[],"connector":[]}', 0,
                :'account', 'gprj_fallback_sibling')
        );
        ROLLBACK;
    """, encoding="utf-8")
    evidence = json.loads(command(*psql, "-q", "-v", "ON_ERROR_STOP=1", "-v", f"account={account}",
                                  "-v", f"project={project}", "-f", script, cwd=directory, env=pg_env))
    scoped = evidence["scoped"]
    assert "previous_fixture" not in scoped["provider"]
    assert scoped["provider"]["alternate_fixture"]["succeeded"] == 1
    assert scoped["provider"]["alternate_fixture"]["failed"] == 0
    assert scoped["provider_fallback_rejections"] == {"previous_fixture": 1}
    assert evidence["unmonitored_alternate"]["provider"] == {}
    assert evidence["unmonitored_alternate"]["provider_fallback_rejections"] == {"previous_fixture": 1}
    assert evidence["sibling"]["provider_fallback_rejections"] == {}
    print("PASS Operations attributed approved fallback rejection to the previous provider without changing final outcomes")


def verify_dispatch_evidence_sample(directory, psql, pg_env, account, project):
    script = directory / "monitor-dispatch-evidence.sql"
    script.write_text(r"""
        BEGIN;
        SELECT EXISTS (
            SELECT 1 FROM pg_attribute WHERE attrelid = 'public.gateway_requests'::regclass
              AND attname = 'provider_submit_started_at' AND NOT attisdropped
        ) AS with_authorization \gset
        WITH specimens (number, adapter, guarded, connector_offset, billable_offset) AS (
            VALUES ('1', 'openai_compatible_chat', true, NULL::integer, NULL::integer),
                   ('2', 'connector_queue', true, 5, NULL),
                   ('3', 'openai_compatible_chat', true, NULL, 6),
                   ('4', 'openai_compatible_chat', false, NULL, NULL),
                   ('5', 'openai_compatible_chat', true, NULL, NULL),
                   ('6', 'connector_queue', true, -1, -1),
                   ('7', 'openai_compatible_chat', true, NULL, NULL),
                   ('8', 'mock', false, NULL, NULL)
        )
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest, model, offer_id, provider,
            quote, adapter, mock_latency_ms, estimated_usd_nanos, created_at, dispatched_at, guarded_dispatch_at,
            connector_submit_started_at, billable_dispatch_at, canceled_at
        )
        SELECT 'req_' || repeat(number, 26), :'account', :'project', 'ops-send-fixture', repeat(number, 64),
               repeat('0', 64), 'dispatch_fixture', 'dispatch_fixture', 'dispatch_fixture',
               '{"input":{"workload":{"kind":"image"}}}', adapter, CASE WHEN adapter = 'mock' THEN 100 END, 0,
               now() - interval '60 seconds', now() - interval '40 seconds',
               CASE WHEN guarded THEN now() - interval '40 seconds' END,
               now() + (connector_offset - 40) * interval '1 second',
               now() + (billable_offset - 40) * interval '1 second',
               CASE WHEN number = '1' THEN now() - interval '20 seconds' END
        FROM specimens;
        INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, upstream_handle)
        VALUES ('req_55555555555555555555555555', repeat('a', 64), 'fixture-model', 'private-dispatch-handle');
        INSERT INTO gateway_provider_attempts (
            account_id, request_id, attempt_number, provider_handle, submitted_at, complete_after
        ) VALUES (
            :'account', 'req_88888888888888888888888888', 1, 'private-mock-handle',
            now() - interval '31 seconds', now() + interval '1 minute'
        );
        \if :with_authorization
            UPDATE gateway_requests SET provider_submit_started_at = now() - interval '29 seconds'
            WHERE id = 'req_77777777777777777777777777';
        \endif
        SET LOCAL ROLE tokencraft_monitor_smoke;
        SELECT jsonb_build_object(
            'authorized_column', :'with_authorization'::boolean,
            'requests', (SELECT jsonb_agg(tokencraft_monitor.inspect_request(
                'req_' || repeat(n::text, 26), :'account', :'project') ORDER BY n) FROM generate_series(1, 8) n),
            'sibling', tokencraft_monitor.inspect_request(
                'req_77777777777777777777777777', :'account', 'gprj_dispatch_sibling'),
            'provider', tokencraft_monitor.sample(
                '["dispatch_fixture"]', '[]', '{"local":[],"connector":[]}', 0,
                :'account', :'project')#>'{provider,dispatch_fixture}',
            'private_projection', NOT has_table_privilege('tokencraft_monitor.request_send_evidence', 'SELECT')
        );
        ROLLBACK;
    """, encoding="utf-8")
    evidence = json.loads(command(*psql, "-q", "-v", "ON_ERROR_STOP=1", "-v", f"account={account}",
                                  "-v", f"project={project}", "-f", script, cwd=directory, env=pg_env))
    assert evidence["sibling"] is None and evidence["private_projection"]
    assert "private-dispatch-handle" not in json.dumps(evidence) and "private-mock-handle" not in json.dumps(evidence)
    assert evidence["requests"][0]["status"] == "canceled"
    expected_offsets = [None, 5, 6, 0, 0, None, 11 if evidence["authorized_column"] else None, 9]
    for record, expected in zip(evidence["requests"], expected_offsets, strict=True):
        claimed, dispatched = (record["timing"][key] for key in ("claimed_at", "dispatched_at"))
        assert claimed is not None
        actual = None if dispatched is None else round(dispatched - claimed)
        assert actual == expected, (record["request_id"], actual, expected)
    assert evidence["provider"]["claimed"] == 8
    assert evidence["provider"]["dispatched"] == sum(offset is not None for offset in expected_offsets)
    print("PASS Operations separated claim, authorized send, and compatible legacy dispatch evidence")


def verify_operations(directory, env, psql, pg_env, api_port, worker_port, account, project, capacity_token,
                      session, profile, servers, stop_worker, operator, test_path, trial):
    probe = {"Authorization": "Bearer " + capacity_token}
    instances = set()
    for port, role in ((api_port, "api"), (worker_port, "worker")):
        _, denied = call(port, "/internal/capacity", 401)
        assert_private_response(denied)
        signals, headers = call(port, "/internal/capacity", 200, headers=probe)
        assert_private_response(headers)
        instance = signals["instance_id"]
        assert signals["role"] == role and len(bytes.fromhex(instance)) == 16
        assert call(port, "/internal/capacity", 200, headers=probe)[0]["instance_id"] == instance
        instances.add(instance)
    assert len(instances) == 2

    project_path = f"/v1/projects/{project}/service-principals?account_id={account}"
    principal, _ = call(api_port, project_path, 201, method="POST", headers=session, body={
        "name": "Operations compute smoke", "scopes": ["requests:submit", "requests:read", "requests:cancel"],
    })
    bearer = {"Authorization": "Bearer " + principal["token"]}
    send_evidence = directory / "chat-send-evidence.sql"
    send_evidence.write_text("""
        SELECT provider_submit_started_at = :'started' AND billable_dispatch_at IS NULL
            AND connector_submit_started_at IS NULL FROM gateway_requests WHERE id = :'request';
    """, encoding="utf-8")
    chat_ids = {}
    client_ref = "operations-smoke"
    for model, expected in (("fixture-chat", "standby"), ("fixture-partner", "partner")):
        result, headers = call(api_port, "/v1/chat/completions", 200, method="POST",
                               headers={**bearer, **CALLER_CONTEXT, "X-TokenCraft-Client-Ref": client_ref}, body={
            "model": model, "messages": [{"role": "user", "content": "Synthetic operations fixture"}],
            "max_tokens": 8,
        })
        assert result["choices"][0]["message"]["content"] == expected
        request_id = headers["TokenCraft-Request-Id"]
        chat_ids[expected] = request_id
        request, _ = call(api_port, f"/v1/requests/{request_id}", 200, headers=bearer)
        started, = [event["at"] for event in request["events"] if event["kind"] == "provider_submit_started"]
        assert command(*psql, "-v", f"request={request_id}", "-v", f"started={started}",
                       "-f", send_evidence, cwd=directory, env=pg_env) == "t"
        parent = provider_traceparent(api_port, request_id, bearer)
        observed = ("primary", "standby") if expected == "standby" else ("partner",)
        for label in observed:
            assert servers[label].trace_headers == [(parent, None, None)]
    assert {name: server.requests for name, server in servers.items()} == {"primary": 1, "standby": 1, "partner": 1}
    warnings, _ = call(api_port, f"/v1/requests?diagnostic=warnings&status=succeeded&trace_id={CALLER_TRACE_ID}",
                       200, headers=bearer)
    warned_ids = {request["id"] for request in warnings["requests"]}
    assert chat_ids["standby"] in warned_ids and chat_ids["partner"] not in warned_ids
    print("PASS configured chat targets retain the scoped OTLP parent across compute failover")

    password = token_hex(32)
    role = directory / "operations-role.sql"
    role.write_text("\\getenv monitor_password TOKENCRAFT_OPERATIONS_FIXTURE_PASSWORD\n"
                    "CREATE ROLE tokencraft_monitor_smoke LOGIN PASSWORD :'monitor_password';\n")
    command(*psql, "-v", "monitor_role=tokencraft_monitor_smoke", "-f", role,
            "-f", MONITOR / "install.sql", cwd=directory,
            env=dict(pg_env, TOKENCRAFT_OPERATIONS_FIXTURE_PASSWORD=password))
    service_file = directory / "monitor-libpq.conf"
    service_file.write_text(f"[monitor_fixture]\nhost={HOST}\nport={pg_env['PGPORT']}\ndbname=postgres\n"
                            "user=tokencraft_monitor_smoke\nsslmode=disable\n")
    monitor_env = dict(env, PGSERVICEFILE=str(service_file), PGPASSWORD=password,
                       TOKENCRAFT_MONITOR_PASSWORD=token_hex(32), TOKENCRAFT_CAPACITY_TOKEN=capacity_token,
                       PATH=f"{Path(psql[0]).parent}{os.pathsep}{env['PATH']}")
    rights = command(*psql, "-c", """
        SELECT NOT has_table_privilege('tokencraft_monitor_smoke', 'public.gateway_requests', 'SELECT')
           AND NOT has_any_column_privilege('tokencraft_monitor_smoke', 'public.gateway_provider_runs', 'SELECT')
           AND NOT has_table_privilege('tokencraft_monitor_smoke', 'public.gateway_admission_control', 'SELECT,UPDATE')
           AND NOT has_function_privilege('tokencraft_monitor_smoke', 'tokencraft_monitor.maintenance()', 'EXECUTE')
           AND has_function_privilege('tokencraft_monitor_smoke',
               'tokencraft_monitor.inspect_request(text,text,text)', 'EXECUTE')
           AND NOT has_function_privilege('tokencraft_runtime',
               'tokencraft_monitor.inspect_request(text,text,text)', 'EXECUTE')
           AND has_function_privilege('tokencraft_monitor_smoke',
               'tokencraft_monitor.sample(jsonb,jsonb,jsonb,integer,text,text)', 'EXECUTE')
    """, cwd=directory, env=pg_env)
    assert rights == "t"
    verify_pending_publication_sample(directory, psql, pg_env, account, project)
    verify_fallback_rejection_sample(directory, psql, pg_env, account, project)
    verify_dispatch_evidence_sample(directory, psql, pg_env, account, project)
    config = directory / "monitor.json"
    config.write_text(json.dumps({
        "version": 1, "interval_seconds": 15,
        "cells": [{"id": "fixture", "providers": ["self_hosted", "openrouter"], "pg_service": "monitor_fixture",
                   "compute_profile": profile,
                   "scopes": [{"id": "workflow-project", "account": account, "project": project},
                              {"id": "other-project", "account": account, "project": "gprj_other"}]}],
        "targets": [
            {"id": identifier, "cell": "fixture", "kind": kind,
             "url": f"http://{HOST}:{port}/internal/capacity", "token_env": "TOKENCRAFT_CAPACITY_TOKEN"}
            for identifier, kind, port in (("fixture-api", "gateway", api_port), ("fixture-worker", "worker", worker_port))
        ],
    }))
    port = loopback_port()
    credentials = b64encode(("operator:" + monitor_env["TOKENCRAFT_MONITOR_PASSWORD"]).encode()).decode()
    auth = {"Authorization": "Basic " + credentials}
    with service("operations", [sys.executable, "-B", MONITOR / "monitor.py", "--config", config,
                 "--state-dir", directory / "monitor-state", "--port", str(port)], directory, monitor_env,
                 lambda: call(port, "/healthz", 200, headers=auth)[0]["collector_fresh"]):
        call(port, "/", 401)
        assert b"TokenCraft Operations" in call(port, "/", 200, headers=auth)[0]
        exported, _ = call(port, "/metrics", 200, headers=auth)
        assert b'tokencraft_monitor_usage_reports_capacity{cell="fixture",target="fixture-api",kind="gateway"} 4' in exported
        assert b'tokencraft_monitor_usage_reports_capacity{cell="fixture",target="fixture-worker"' not in exported
        assert b'tokencraft_monitor_request_history_capacity{cell="fixture",target="fixture-api",kind="gateway"} 2' in exported
        assert b'tokencraft_monitor_request_history_capacity{cell="fixture",target="fixture-worker"' not in exported
        assert b"tokencraft_monitor_workflow_outcome_succeeded" in exported
        assert b'tokencraft_monitor_compute_rate_limited{cell="fixture",target="fixture-primary"} 1' in exported
        overview, _ = call(port, "/api/overview", 200, headers=auth)
        snapshot = overview["snapshot"]
        worker = snapshot["targets"]["fixture-worker"]
        assert worker["status"] == "up" and worker["signals"]["checks"]["migrations"] == "ready"
        assert snapshot["targets"]["fixture-primary"]["status"] == "degraded"
        assert snapshot["targets"]["fixture-primary"]["signals"]["missing_models"] == 1
        assert all(snapshot["targets"]["fixture-" + name]["status"] == "up" for name in ("standby", "partner"))
        cell = snapshot["cells"]["fixture"]
        assert cell["sample"]["maintenance"] == {"paused": False, "drain": None}
        assert b'tokencraft_monitor_admissions_paused{cell="fixture"} 0' in exported
        scopes = cell["scopes"]
        measured = scopes["workflow-project"]["sample"]
        assert measured["compute"]["fixture-primary"]["rate_limited"] == 1
        assert measured["compute"]["fixture-primary"]["response_started"] == 0
        for name in ("standby", "partner"):
            target = measured["compute"]["fixture-" + name]
            assert target["attempted"] == target["response_started"] == 1 and target["p95_response_headers_seconds"] >= 0
        assert measured["provider"]["openrouter"]["succeeded"] == 1
        assert scopes["workflow-project"]["sample"]["workflow_outcomes"]["succeeded"] > 0
        assert scopes["other-project"]["sample"]["workflow_outcomes"]["sampled"] == 0
        assert account not in json.dumps(snapshot) and project not in json.dumps(snapshot)
        points, _ = call(port, "/api/history?metric=workflow_p95&id=fixture&scope=workflow-project",
                         200, headers=auth)
        assert any(point["value"] is not None for point in points["points"])
        servers["partner"].rejects = True
        try:
            _, failed_headers = call(api_port, "/v1/chat/completions", 502, method="POST",
                                     headers={**bearer, **CALLER_CONTEXT}, body={
                "model": "fixture-partner",
                "messages": [{"role": "user", "content": "private fixture operator investigation prompt"}],
                "max_tokens": 8,
            })
        finally:
            servers["partner"].rejects = False
        failed_id = failed_headers["TokenCraft-Request-Id"]
        lookup = "/api/requests/" + failed_id + "?cell=fixture&scope="
        call(port, lookup + "workflow-project", 401)
        diagnostic, headers = call(port, lookup + "workflow-project", 200, headers=auth)
        assert_private_response(headers)
        assert diagnostic["request_id"] == failed_id and diagnostic["status"] == "failed"
        assert diagnostic["admitted_offer_id"] == "fixture-partner"
        assert diagnostic["error_code"] == "provider_rejected_request"
        assert diagnostic["timing"]["completed_at"] >= diagnostic["timing"]["admitted_at"]
        assert diagnostic["compute_attempts"][0]["http_status"] == "400"
        encoded = json.dumps(diagnostic)
        assert not any(private in encoded for private in (
            "private fixture", "partner-chat", CALLER_TRACE_ID, account, project,
        ))
        unseen, _ = call(port, lookup + "other-project", 404, headers=auth)
        missing, _ = call(port, "/api/requests/req_" + "0" * 26 + "?cell=fixture&scope=other-project", 404, headers=auth)
        assert unseen == missing == {"error": "request_not_found"}
        same_cell, _ = call(port, lookup.removesuffix("&scope="), 200, headers=auth)
        assert same_cell == diagnostic
        trace_lookup = "/api/requests/" + failed_id + "/otlp?cell=fixture&scope="
        call(port, trace_lookup + "other-project", 404, headers=auth)
        telemetry, trace_headers = call(port, trace_lookup + "workflow-project", 200, headers=auth)
        assert_private_response(trace_headers)
        (span,) = telemetry["resourceSpans"][0]["scopeSpans"][0]["spans"]
        assert span["traceId"] == diagnostic["trace_id"] and span["parentSpanId"] == diagnostic["admission_span_id"]
        assert span["spanId"] != span["parentSpanId"] and span["status"] == {"code": 2}
        assert span["events"][-1]["name"] == "tokencraft.completed_at"
        assert int(span["endTimeUnixNano"]) >= int(span["startTimeUnixNano"])
        assert "private fixture" not in json.dumps(telemetry) and CALLER_TRACE_ID not in json.dumps(telemetry)
        investigation_report, _ = call(port, "/api/investigations?cell=fixture&scope=workflow-project",
                                       200, headers=auth)
        assert [(entry["request_id"], entry["outcome"]) for entry in investigation_report["investigations"]] == [
            (failed_id, 200), (failed_id, 200),
        ]
        print("PASS private request investigation and OpenTelemetry export normalized a failed upstream and honored scoped redaction",
              flush=True)

        prompt = "private fixture required-tool investigation prompt"
        error, forced_headers = call(api_port, "/v1/chat/completions", 502, method="POST", headers={
            **bearer, **CALLER_CONTEXT, "Idempotency-Key": "operations-required-tool",
        }, body={
            "model": "fixture-partner",
            "messages": [{"role": "user", "content": prompt}],
            "tools": [{"type": "function", "function": {
                "name": "fixture_lookup", "parameters": {"type": "object", "properties": {}},
            }}],
            "tool_choice": "required", "max_tokens": 8,
        })
        code = "provider_required_tool_missing"
        assert error["error"]["code"] == "provider_failed" and code not in json.dumps(error)
        forced_id = forced_headers["TokenCraft-Request-Id"]
        path = "/api/requests/" + forced_id
        scope = "?cell=fixture&scope=workflow-project"
        tool_failure, headers = call(port, path + scope, 200, headers=auth)
        assert_private_response(headers)
        assert (tool_failure["request_id"], tool_failure["status"], tool_failure["error_code"]) == (forced_id, "failed", code)
        assert tool_failure["compute_attempts"][0]["http_status"] == "200"
        trace, headers = call(port, path + "/otlp" + scope, 200, headers=auth)
        assert_private_response(headers)
        (tool_span,) = trace["resourceSpans"][0]["scopeSpans"][0]["spans"]
        assert {"key": "tokencraft.error_code", "value": {"stringValue": code}} in tool_span["attributes"]
        assert tool_span["status"] == {"code": 2}
        assert not any(private in json.dumps([tool_failure, trace]) for private in (
            prompt, "partner-chat", "completion-partner", CALLER_TRACE_ID, account, project,
        ))

        # Exercise the diagnostic redaction boundary with an unrecognized stored detail.
        unknown = "private fixture opaque error"
        script = directory / "operations-unknown-error.sql"
        script.write_text("UPDATE gateway_provider_runs SET error_code = :'detail' WHERE request_id = :'request';\n")
        command(*psql, "-v", f"detail={unknown}", "-v", f"request={forced_id}", "-f", script,
                cwd=directory, env=pg_env)
        unknown_failure, _ = call(port, path + scope, 200, headers=auth)
        unknown_trace, _ = call(port, path + "/otlp" + scope, 200, headers=auth)
        assert unknown_failure["error_code"] == "unclassified"
        (unknown_span,) = unknown_trace["resourceSpans"][0]["scopeSpans"][0]["spans"]
        assert {"key": "tokencraft.error_code", "value": {"stringValue": "unclassified"}} in unknown_span["attributes"]
        assert unknown not in json.dumps([unknown_failure, unknown_trace])
        print("PASS private Operations distinguishes missing required tools and redacts unknown failures", flush=True)

        stop_worker()
        call(api_port, test_path, 202, method="POST", body=trial,
             headers={**session, "Idempotency-Key": token_hex(16)})
        subscription, _ = call(api_port, f"/v1/projects/{project}/webhooks?account_id={account}", 201,
                               method="POST", headers=session,
                               body={"name": "Cell drain fixture", "destination_id": "fixture"})
        verify_operations_pause(port, api_port, auth, bearer, subscription["id"], operator)
    print("PASS private Operations console, scoped PostgreSQL history, model availability, and compute fallback across providers")
    verify_mcp_read_delivery(directory, psql, pg_env, api_port, session, account, project, chat_ids["partner"], {
        "client_ref": client_ref, "api_key_ref": principal["principal_id"], "credential_id": principal["id"],
    })


def verify_operations_pause(port, api_port, monitor_auth, request_auth, subscription, operator):
    quote, _ = call(api_port, "/v1/quotes/scoped", 200, method="POST", headers=request_auth, body={
        "model": "a_private_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
    })
    assert quote["selected_offer_id"] == "a_private_image"
    contract = {"quote_id": quote["id"], "input": quote["input"]}
    receipt, _ = call(api_port, "/v1/requests", 202, method="POST", body=contract,
                      headers={**request_auth, "Idempotency-Key": token_hex(16)})
    assert call(api_port, receipt["status_url"], 200, headers=request_auth)[0]["status"] == "queued"
    canceled, _ = call(api_port, "/v1/requests", 202, method="POST",
                       body={**contract, "delivery": {"webhook_subscription_id": subscription}},
                       headers={**request_auth, "Idempotency-Key": token_hex(16)})
    result, _ = call(api_port, canceled["status_url"] + "/cancel", 200,
                     method="POST", body={}, headers=request_auth)
    assert result["status"] == "canceled"

    def observe(paused):
        deadline = monotonic() + 22
        while monotonic() < deadline:
            overview, _ = call(port, "/api/overview", 200, headers=monitor_auth)
            observation = overview["snapshot"]
            cell = observation["cells"]["fixture"]
            maintenance = cell.get("sample", {}).get("maintenance")
            if maintenance is not None and maintenance["paused"] is paused:
                assert not overview["stale"] and overview["fresh_for_seconds"] > 0
                assert observation["targets"]["fixture-api"]["status"] == "up"
                return cell
            sleep(0.25)
        raise AssertionError(f"Collector did not observe paused={paused}")

    assert operator("pause") == "admissions: paused"
    try:
        cell = observe(True)
        sample = cell["sample"]
        drain = sample["maintenance"]["drain"]
        assert drain["unresolved_requests"] >= 1
        assert drain["active_workflows"] >= 1
        assert drain["pending_webhooks"] >= 1
        assert all(row["provider"] != "fixture_private" for row in sample["request_queues"])
        assert cell["scopes"]["workflow-project"]["sample"]["maintenance"] is None
        exported, _ = call(port, "/metrics", 200, headers=monitor_auth)
        assert b'tokencraft_monitor_admissions_paused{cell="fixture"} 1' in exported
        for kind, count in drain.items():
            assert f'tokencraft_monitor_drain_backlog{{cell="fixture",kind="{kind}"}} {count}'.encode() in exported
    finally:
        assert operator("resume") == "admissions: open"
    cell = observe(False)
    assert cell["sample"]["maintenance"]["drain"] is None
    exported, _ = call(port, "/metrics", 200, headers=monitor_auth)
    assert b'tokencraft_monitor_admissions_paused{cell="fixture"} 0' in exported
    assert b'tokencraft_monitor_drain_backlog{' not in exported
    print("PASS Operations observed pause and resume, counted work outside the provider filter, "
          "and kept the API healthy", flush=True)


def rehearse(gateway, admin, directory, *, verification=None, with_owner=False):
    env = {"PATH": os.environ["PATH"], "LANG": "C", "RUST_LOG": "warn"}
    pg = postgres_bin()
    data = directory / "pg"
    password, runtime_password = token_hex(24), token_hex(24)
    command(pg / "initdb", "-D", data, "--no-locale", "--encoding=UTF8", "--wal-segsize=1",
            "--auth=scram-sha-256", "--username=tokencraft", "--pwfile=/dev/stdin",
            cwd=directory, env=env, stdin=password + "\n")
    db_port = loopback_port()
    pg_env = dict(env, PGHOST=HOST, PGPORT=str(db_port), PGUSER="tokencraft", PGPASSWORD=password)

    def db_ready():
        return subprocess.run([pg / "pg_isready", "-q", "-t", "1", "-d", "postgres"],
                              env=pg_env, timeout=3, check=False).returncode == 0

    with ExitStack() as stack:
        stack.enter_context(service("postgres", [pg / "postgres", "-D", data, "-h", HOST, "-p", str(db_port),
            "-c", "unix_socket_directories="], directory, env, db_ready, shutdown=signal.SIGINT))
        owner = dict(env, FOUNDATION_ENV="development",
                     DATABASE_URL=f"postgresql://tokencraft:{password}@{HOST}:{db_port}/postgres")
        psql = (pg / "psql", "-XAtw", "-d", "postgres", "-v", "ON_ERROR_STOP=1")
        def schema_status(settings, state, *, ready=False):
            result = subprocess.run([admin, "schema-status"], cwd=directory, env=settings,
                                    capture_output=True, text=True, timeout=15)
            assert result.returncode == (0 if ready else 1), result.stderr
            lines = dict(line.split(": ", 1) for line in result.stdout.strip().splitlines())
            assert lines["schema status"] == state, lines
            return lines

        empty = schema_status(owner, "empty")
        assert empty["pending migrations"].split(",")[-1] == empty["binary schema"]
        command(*psql, "-c", "CREATE TABLE public.existing_fixture (id integer)", cwd=directory, env=pg_env)
        assert "pending migrations" not in schema_status(owner, "unmanaged")
        rejected = subprocess.run([admin, "initialize-demo"], cwd=directory, env=owner,
                                  capture_output=True, text=True, timeout=15)
        assert rejected.returncode != 0 and "requires an empty public schema" in rejected.stderr
        ledger = command(*psql, "-c", "SELECT to_regclass('public._sqlx_migrations') IS NULL",
                         cwd=directory, env=pg_env)
        assert ledger == "t"
        command(*psql, "-c", "DROP TABLE public.existing_fixture", cwd=directory, env=pg_env)
        assert command(admin, "initialize-demo", cwd=directory, env=owner) == "initialized empty demo schema"
        command(pg / "psql", "-Xqw", "-d", "postgres", "-v", "runtime_role=tokencraft_runtime",
                "-f", FIXTURES / "create-runtime-role.sql", "-f", ROOT / "deploy/postgres/grant-runtime.sql",
                cwd=directory, env=dict(pg_env, TOKENCRAFT_RUNTIME_APP_PASSWORD=runtime_password))
        capacity_token = token_hex(32)
        profile, compute = stack.enter_context(compute_profile(directory))
        settings = dict(env, FOUNDATION_ENV="development", TOKENCRAFT_PROCESS_ROLE="api",
            DATABASE_URL=f"postgresql://tokencraft_runtime:{runtime_password}@{HOST}:{db_port}/postgres",
            COOKIE_DOMAIN="localhost", COOKIE_SECURE="false", SESSION_SECRET=token_hex(32),
            TOKENCRAFT_CAPACITY_TOKEN=capacity_token,
            TOKENCRAFT_CORE_CATALOG=profile["catalog"], TOKENCRAFT_LOCAL_CHAT_BINDINGS=profile["bindings"],
            TOKENCRAFT_DEMO_PAYLOAD_KEY=token_hex(32),
            TOKENCRAFT_WORKFLOW_KEY=token_hex(32))
        compatible = command(admin, "initialize-demo", cwd=directory, env=settings)
        assert compatible == "existing demo schema is compatible"
        current = schema_status(settings, "current", ready=True)
        assert current["database schema"] == current["binary schema"] == empty["binary schema"]
        assert "pending migrations" not in current
        print("PASS startup initializes an empty schema and schema status verifies the ledger with the runtime login")
        with setup_api(gateway, directory, settings) as (api_port, settings):
            session, account, project = provision(api_port)
            verify_cache_policy(api_port, session, account, project)
            contract, _ = call(api_port, "/openapi.json", 200)
            for path in ("/v1/setup/status", "/v1/operations/queues", "/v1/operations/artifact-publication"):
                assert path not in contract["paths"]
                call(api_port, f"{path}?account_id={account}", 404, headers=session)

        if verification is not None:
            verification(gateway, directory, settings, session, account, project,
                         **({"owner": owner} if with_owner else {}))
            return

        with backpressure_api(gateway, directory, settings) as port:
            verify_admission_backpressure(port)
        settings["TOKENCRAFT_ENABLE_LEGACY_OPERATIONS"] = "true"
        settings["TOKENCRAFT_MCP_ORIGIN"] = f"http://localhost:{api_port}"
        settings["TOKENCRAFT_MCP_CLIENTS"] = json.dumps([{
            "client_id": MCP_FIXTURE_CLIENT, "name": "Workflow fixture",
            "redirect_uris": ["http://127.0.0.1:9/callback"],
        }])
        scoped_catalog = directory / "scoped-catalog.json"
        catalog = json.loads(Path(profile["catalog"]).read_bytes())
        catalog["offers"].append({
            **catalog["offers"][0], "id": "a_private_image", "model": "a_private_image", "provider": "fixture_private",
        })
        catalog["connection_access"] = {"fixture_private": {"account": account, "projects": [project]}}
        scoped_catalog.write_text(json.dumps(catalog))
        profile["catalog"] = str(scoped_catalog)
        settings["TOKENCRAFT_CORE_CATALOG"] = str(scoped_catalog)
        media_port, token = loopback_port(), token_hex(32)
        delivery = stack.enter_context(service("delivery", [sys.executable, "-B", MEDIA / "server.py", "--pack", "delivery",
            "--host", HOST, "--port", str(media_port), "--state", directory / "delivery"], directory,
            dict(env, TOKENCRAFT_MEDIA_SERVICE_TOKEN=token), lambda: ready(media_port)))
        registry = directory / "bindings.json"
        registry.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "fixture-delivery", "revision": "v1", "origin": f"http://{HOST}:{media_port}/",
            "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_FIXTURE_DELIVERY", "manifest": str(MEDIA / "delivery.manifest.json"),
            "account": account, "projects": [project],
        }]}))
        settings.update(TOKENCRAFT_WORKFLOW_TOOL_BINDINGS=str(registry), TOKENCRAFT_CONNECTOR_TOKEN_FIXTURE_DELIVERY=token)
        receiver = stack.enter_context(webhook_receiver())
        webhooks = directory / "webhooks.json"
        webhooks.write_text(json.dumps({"destinations": {"fixture": f"http://{HOST}:{receiver.server_port}/events"}}))
        settings.update(TOKENCRAFT_DEMO_WEBHOOK_CONFIG=str(webhooks), TOKENCRAFT_DEMO_WEBHOOK_KEY=token_hex(32))
        stack.enter_context(service("api", [gateway], directory, settings, lambda: ready(api_port)))
        peer_port = loopback_port()
        stack.enter_context(service("peer-api", [gateway], directory,
            dict(settings, API_GATEWAY_PORT=str(peer_port), APP_BASE_URL=f"http://localhost:{peer_port}"),
            lambda: ready(peer_port)))
        with ExitStack() as workers:
            def query_db(statement, **values):
                args = [argument for key, value in values.items() for argument in ("-v", f"{key}={value}")]
                # psql substitutes variables in a script, rather than in a single -c argument.
                script = directory / "assert-budget.sql"
                script.write_text(statement + ";\n")
                return command(*psql, *args, "-f", script, cwd=directory, env=pg_env)

            def hold_rows(statement, **values):
                args = [argument for key, value in values.items() for argument in ("-v", f"{key}={value}")]
                return hold_database_locks((*psql, "-q", *args), directory, pg_env, statement + "\n\\gset")

            def hold_policy_reads():
                return hold_database_locks(
                    (*psql, "-q"), directory, pg_env,
                    "LOCK TABLE gateway_routing_policies, gateway_client_budgets IN ACCESS EXCLUSIVE MODE;",
                )

            def hold_run_reads(table="workflow_runs"):
                assert table in {"workflow_runs", "workflows", "workflow_versions"}
                return hold_database_locks(
                    (*psql, "-q"), directory, pg_env, f"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;",
                )

            @contextmanager
            def hold_budget(account):
                with subprocess.Popen([*psql, "-q", "-v", f"account={account}"], cwd=directory, env=pg_env,
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as owner:
                    try:
                        owner.stdin.write("SET statement_timeout = '5s';\nBEGIN;\n"
                                          "SELECT 'held' FROM pg_advisory_xact_lock("
                                          "hashtextextended('gateway_monthly_budget:' || :'account', 0));\n")
                        owner.stdin.flush()
                        assert owner.stdout.readline().strip() == "held"
                        yield
                    finally:
                        owner.stdin.close()
                        owner.wait(timeout=5)

            worker_port = None

            def start_worker():
                nonlocal worker_port
                worker_port = loopback_port()
                workers.enter_context(service(f"worker-{worker_port}", [gateway], directory,
                    dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port)),
                    lambda: ready(worker_port)))

            def operator(action):
                return command(admin, "admissions", action, cwd=directory, env=owner)

            def suspend_account(account):
                return hold_database_locks(
                    (*psql, "-q", "-v", f"account={account}"), directory, pg_env,
                    "UPDATE accounts SET status = 'suspended' WHERE id = :'account';",
                    commit=True,
                )

            assert command(admin, "admissions", "status", cwd=directory, env=settings) == "admissions: open"
            denied = subprocess.run([admin, "admissions", "pause"], cwd=directory, env=settings,
                                    capture_output=True, text=True, timeout=10)
            assert denied.returncode and "permission denied for table gateway_admission_control" in denied.stderr
            verify_policy_administration(api_port, peer_port, query_db, hold_rows, hold_policy_reads)
            verify_account_key_reads(api_port, psql, directory, pg_env, query_db)
            def hold_status_tables():
                return hold_database_locks(
                    (*psql, "-q"), directory, pg_env,
                    "LOCK TABLE gateway_requests, workflow_runs IN ACCESS EXCLUSIVE MODE;",
                )

            verify_admission_isolation(api_port, peer_port, query_db, hold_budget, hold_status_tables, hold_rows)
            verify_admission_credentials(api_port, peer_port, psql, directory, pg_env, query_db, hold_budget)
            verify_cancellation_authority(api_port, peer_port, query_db, hold_rows)
            mcp_port = loopback_port()
            mcp_origin = f"http://localhost:{mcp_port}"
            mcp_settings = dict(settings, API_GATEWAY_PORT=str(mcp_port), APP_BASE_URL=mcp_origin,
                                TOKENCRAFT_MCP_ORIGIN=mcp_origin)
            with backpressure_api(gateway, directory, mcp_settings) as port:
                verify_member_submission_authority(api_port, peer_port, port, query_db, hold_rows,
                                                   hold_budget, hold_policy_reads)
            verify_admission_pause(api_port, peer_port, workers.close, start_worker, operator, query_db, hold_budget,
                                   suspend_account)

            def check_rollout(sibling_project, digest):
                verify_tool_rollout(gateway, directory, settings, registry, sibling_project, digest)
                verify_worker_binding_scope(gateway, directory, settings, registry, api_port, session, account,
                                            project, sibling_project, query_db)

            def submit_trial(path, body):
                return test_during_tool_pause(api_port, session, path, body, delivery, query_db)

            test_path, trial = verify_workflow(
                api_port, peer_port, session, account, project, workers.close, start_worker, receiver,
                check_rollout, submit_trial, query_db, hold_rows, hold_run_reads)
            verify_project_catalog(api_port, session, account, project)
            verify_workflow_conditions(api_port, peer_port, session, account, project, query_db)

            def check_generation(step_cap):
                verify_generation_rollout(gateway, directory, settings, step_cap)

            @contextmanager
            def hold_worker_slots():
                delivery.send_signal(signal.SIGSTOP)
                try:
                    receipts = []
                    for _ in range(2):
                        receipt, _ = call(api_port, test_path, 202, method="POST", body=trial,
                                          headers={**session, "Idempotency-Key": token_hex(16)})
                        receipts.append(receipt)
                    start_worker()
                    first, second = (receipt["id"] for receipt in receipts)
                    until = monotonic() + 5
                    while monotonic() < until:
                        if query_db("SELECT count(*) FROM workflow_runs WHERE id IN (:'first', :'second') "
                                    "AND status = 'queued' AND lease = 1", first=first, second=second) == "2":
                            break
                        sleep(0.05)
                    else:
                        raise AssertionError("Both tool calls failed to occupy worker slots")
                    yield first, second
                finally:
                    delivery.send_signal(signal.SIGCONT)
                for receipt in receipts:
                    wait_for_run(api_port, receipt, session)

            verify_budget_reservations(api_port, peer_port, workers.close, start_worker, query_db, hold_budget, receiver,
                                       check_generation, hold_worker_slots, hold_rows)
            verify_operations(directory, env, psql, pg_env, api_port, worker_port, account, project, capacity_token,
                              session, profile, compute, workers.close, operator, test_path, trial)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path, help="compiled api-gateway binary")
    parser.add_argument("admin", type=Path, help="compiled admin-cli binary from the same checkout")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-workflow-") as temp:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(temp))


if __name__ == "__main__":
    main()
