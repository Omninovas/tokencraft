"""Verify signed delivery under receiver stalls and terminal backlog on disposable services."""

import argparse
from base64 import b64decode, b64encode
from contextlib import ExitStack
from datetime import datetime
from hashlib import sha256
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
from queue import Empty, Queue
from secrets import token_hex
from select import select
import subprocess
from tempfile import TemporaryDirectory
from threading import Event, Lock
from time import monotonic, sleep, time
from urllib.parse import urlsplit

from postgres_tools import postgres_bin
from smoke_cell_faults import eventually, serve
from smoke_workflow_contract import HOST, call, command, loopback_port, provision, ready, rehearse, service


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        fields = {key.lower(): value for key, value in self.headers.items()}
        raw = self.rfile.read(int(fields["content-length"]))
        with self.server.lock:
            event_id = fields["webhook-id"]
            first = event_id not in self.server.seen
            self.server.seen.add(event_id)
            self.server.received_at[event_id] = monotonic()
            self.server.received.put((self.path, fields, raw))
        if first and self.server.slow:
            self.server.release.wait(8)
            self.send_response(self.server.error_status)
            if self.server.retry_after is not None:
                self.send_header("Retry-After", self.server.retry_after)
        else:
            self.send_response(204)
        self.end_headers()


class Receiver(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, *, slow=False):
        super().__init__((HOST, 0), Handler)
        self.slow = slow
        self.error_status = 503
        self.retry_after = "1"
        self.release = Event()
        self.lock = Lock()
        self.seen = set()
        self.received_at = {}
        self.received = Queue()

    def url(self, path):
        return f"http://{HOST}:{self.server_port}{path}"


def verify_event(sample, subscription, project, request):
    _, headers, raw = sample
    event_id = headers["webhook-id"]
    timestamp = headers["webhook-timestamp"]
    secret = b64decode(subscription["signing_secret"].removeprefix("whsec_"))
    signature = hmac.digest(secret, f"{event_id}.{timestamp}.".encode() + raw, sha256)
    assert hmac.compare_digest(headers["webhook-signature"], "v1," + b64encode(signature).decode())
    assert abs(time() - int(timestamp)) < 60
    event = json.loads(raw)
    assert event["id"] == event_id and event["type"] == "request.canceled"
    assert event["data"] == {"project_id": project, "request_id": request, "status": "canceled",
                             "fetch_url": f"/v1/requests/{request}"}
    return event_id, raw


def verify(gateway, directory, settings, session, account, project, case):
    api = int(settings["API_GATEWAY_PORT"])
    worker_port = loopback_port()
    with ExitStack() as stack:
        slow = stack.enter_context(serve(Receiver(slow=True)))
        fast = stack.enter_context(serve(Receiver()))
        config = directory / "webhook-routes.json"
        config.write_text(json.dumps({"destinations": {
            "slow_a": slow.url("/a"), "slow_b": slow.url("/b"), "same_url": slow.url("/a"),
            "fast": fast.url("/events"),
        }}))
        settings = dict(settings, TOKENCRAFT_DEMO_WEBHOOK_CONFIG=str(config), TOKENCRAFT_DEMO_WEBHOOK_KEY=token_hex(32))
        stack.enter_context(service("webhook-api", [gateway], directory, settings, lambda: ready(api)))
        healthy_session, healthy_account, healthy_project = provision(api)

        def subscription(owner, org, project_id, destination):
            base = f"/v1/projects/{project_id}"
            query = f"?account_id={org}"
            row, _ = call(api, base + "/webhooks" + query, 201, method="POST", headers=owner,
                          body={"name": destination, "destination_id": destination})
            principal, _ = call(api, base + "/service-principals" + query, 201, method="POST", headers=owner,
                                body={"name": destination, "scopes": ["requests:submit", "requests:cancel"]})
            return row, {"Authorization": "Bearer " + principal["token"]}

        def enqueue(target):
            row, auth = target
            quote, _ = call(api, "/v1/quotes/scoped", 200, method="POST", headers=auth, body={
                "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
            })
            receipt, _ = call(api, "/v1/requests", 202, method="POST",
                              headers={**auth, "Idempotency-Key": token_hex(16)}, body={
                                  "quote_id": quote["id"], "input": quote["input"],
                                  "delivery": {"webhook_subscription_id": row["id"]},
                              })
            canceled, _ = call(api, receipt["status_url"] + "/cancel", 200, method="POST", headers=auth, body={})
            assert canceled["status"] == "canceled"
            return receipt["id"]

        healthy = subscription(healthy_session, healthy_account, healthy_project, "fast")
        destinations = {path: subscription(session, account, project, "slow_" + path[1:])
                        for path in ("/a", "/b")}
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        db = urlsplit(settings["DATABASE_URL"])
        sql_env = dict(PATH=settings["PATH"], PGHOST=db.hostname, PGPORT=str(db.port),
                       PGUSER=db.username, PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"))
        psql = [postgres_bin() / "psql", "-XAtqw", "-v", "ON_ERROR_STOP=1"]

        def trace_schedule(owner, org, project_id, request):
            trace, _ = call(api, f"/v1/requests/{request}/trace?account_id={org}&project_id={project_id}",
                            200, headers=owner)
            event = next(step for step in trace["evidence"]["steps"] if step["id"] == "webhook")
            return {field["label"]: field["value"] for field in event["attributes"]}

        if case == "idle":
            log = directory / "webhook-idle-worker.log"

            def claims():
                return log.read_text().count("WITH RECURSIVE due_head AS MATERIALIZED (")

            traced = dict(worker, RUST_LOG="warn,sqlx::query=debug")
            with service("webhook-idle-worker", [gateway], directory, traced, lambda: ready(worker_port)):
                eventually(lambda: claims() > 0, "the idle webhook claimant to poll", timeout=5)
                sleep(2)
                start = claims()
                sleep(3.2)
                empty_polls = claims() - start
                print(f"Observed {empty_polls} webhook claim polls in a 3.2-second idle window")
                assert 2 <= empty_polls <= 5, "idle claim cadence did not settle near one poll per second"

                request = enqueue(healthy)
                verify_event(fast.received.get(timeout=2), healthy[0], healthy_project, request)
            print("PASS idle worker reduced database polls and promptly delivered new signed work")

        if case == "registry":
            slow.slow = False
            old_registry = directory / "older-webhook-routes.json"
            old_registry.write_text(json.dumps({"destinations": {
                "slow_a": slow.url("/outdated"), "same_url": slow.url("/a"), "fast": fast.url("/events"),
            }}))
            stale = dict(worker, TOKENCRAFT_DEMO_WEBHOOK_CONFIG=str(old_registry))
            pending = {enqueue(destinations[path]): path for path in ("/a",) * 8 + ("/b",)}
            expired = enqueue(destinations["/b"])
            sql = directory / "expire-unmatched-webhook.sql"
            sql.write_text("UPDATE gateway_webhook_deliveries SET deadline_at = now() - interval '1 second' "
                           "WHERE request_id = :'request';")
            command(*psql, "-v", f"request={expired}", "-f", sql, cwd=directory, env=sql_env)
            healthy_request = enqueue(healthy)
            path = f"/v1/projects/{project}/webhook-deliveries?account_id={account}"

            def deliveries():
                rows, _ = call(api, path, 200, headers=session)
                return {row["request_id"]: row for row in rows["items"]}

            with service("webhook-stale-registry", [gateway], directory, stale, lambda: ready(worker_port)):
                verify_event(fast.received.get(timeout=5), healthy[0], healthy_project, healthy_request)
                eventually(lambda: deliveries()[expired]["state"] == "dead", "unmatched event expiration", timeout=5)
                rows = deliveries()
                assert rows[expired]["last_error"] == "retry_window_expired" and rows[expired]["attempt_count"] == 0
                assert all(rows[request]["state"] == "pending" and rows[request]["attempt_count"] == 0
                           for request in pending), "The stale worker consumed an unmatched delivery"
                assert slow.received.empty(), "An unmatched destination got a webhook"

                peer_port = loopback_port()
                peer = dict(worker, API_GATEWAY_PORT=str(peer_port))
                with service("webhook-current-registry", [gateway], directory, peer, lambda: ready(peer_port)):
                    received = set()
                    for _ in pending:
                        sample = slow.received.get(timeout=5)
                        request = json.loads(sample[2])["data"]["request_id"]
                        assert request not in received and sample[0] == pending[request]
                        verify_event(sample, destinations[pending[request]][0], project, request)
                        received.add(request)

                    def settled():
                        rows = deliveries()
                        return all(rows[request]["state"] == "delivered" and rows[request]["attempt_count"] == 1
                                   for request in pending)

                    eventually(settled, "the current worker to settle all compatible deliveries", timeout=5)
                    assert slow.received.empty()
            print("PASS a stale registry preserved unmatched events and a matching worker delivered each signed event once")

        if case == "history":
            original = enqueue(destinations["/a"])
            sql = directory / "webhook-history.sql"
            sql.write_text("""
                INSERT INTO gateway_requests (
                    id, account_id, project_id, actor_id, idempotency_digest, intent_digest, model,
                    offer_id, provider, adapter, quote, estimated_usd_nanos, dispatched_at,
                    succeeded_at, webhook_subscription_id
                )
                SELECT 'req_' || lpad(n::text, 26, '0'), :'account', :'project', 'webhook-history',
                       lpad(n::text, 64, '0'), repeat('a', 64), 'runtime_image', 'fixture',
                       'self_hosted', 'connector_queue', '{}', 0, now(), now(), :'subscription'
                FROM generate_series(1, 52) n;
                INSERT INTO gateway_webhook_deliveries (id, request_id, event_type, occurred_at, payload)
                SELECT 'whd_' || substr(id, 5), id, 'request.succeeded', succeeded_at, '{}'
                FROM gateway_requests
                WHERE account_id = :'account' AND project_id = :'project' AND actor_id = 'webhook-history';
            """, encoding="utf-8")
            command(*psql, "-v", f"account={account}", "-v", f"project={project}",
                    "-v", f"subscription={destinations['/a'][0]['id']}", "-f", sql, cwd=directory, env=sql_env)
            requests = {original, *(f"req_{number:026d}" for number in range(1, 53))}
            for _ in range(4):
                enqueue(healthy)
            base = f"/v1/projects/{project}/webhook-deliveries"
            scope = f"?account_id={account}"
            sibling, _ = call(api, "/v1/projects" + scope, 201, method="POST", headers=session,
                              body={"name": "Sibling delivery history"})
            enqueue(subscription(session, account, sibling["id"], "same_url"))
            first, _ = call(api, base + scope, 200, headers=session)
            assert len(first["items"]) == 50 and first["next_before"] == first["items"][-1]["id"]
            second, _ = call(api, base + scope + f"&before={first['next_before']}", 200, headers=session)
            assert len(second["items"]) == 3 and second.get("next_before") is None
            items = first["items"] + second["items"]
            ids = [item["id"] for item in items]
            assert ids == sorted(set(ids), reverse=True)
            assert {item["request_id"] for item in items} == requests
            assert all(item["state"] == "pending" and item["next_attempt_at"] == item["available_at"]
                       for item in items)
            final = items[-1]
            detail, _ = call(api, base + f"/{final['id']}" + scope, 200, headers=session)
            assert detail == {"delivery": final, "attempts": []}
            call(api, f"/v1/projects/{sibling['id']}/webhook-deliveries/{final['id']}" + scope, 404, headers=session)
            call(api, f"/v1/projects/{healthy_project}/webhook-deliveries/{final['id']}?account_id={healthy_account}",
                 404, headers=healthy_session)
            print("PASS project delivery pages preserve scope, order, exclusive cursors, and detail")

        if case in ("both", "expired"):
            expired_session, expired_account, expired_project = provision(api)
            expired_target = subscription(expired_session, expired_account, expired_project, "slow_a")
            expired = [enqueue(expired_target) for _ in range(16)]
            sql = directory / "age-webhook-fixture.sql"
            sql.write_text("UPDATE gateway_webhook_deliveries SET deadline_at = now() - interval '1 second' "
                           "WHERE request_id = ANY (string_to_array(:'expired', ','));")
            command(*psql, "-v", "expired=" + ",".join(expired), "-f", sql, cwd=directory, env=sql_env)
            path = f"/v1/projects/{expired_project}/webhook-deliveries?account_id={expired_account}"
            queued, _ = call(api, path, 200, headers=expired_session)
            assert len(queued["items"]) == len(expired)
            assert all(row["state"] == "pending" and row["next_attempt_at"] is None for row in queued["items"])
            event = trace_schedule(expired_session, expired_account, expired_project, expired[0])
            assert event.get("Retry schedule") == "No further attempt scheduled"
            assert "Eligible to send after (UTC)" not in event
            request = enqueue(healthy)
            with service("webhook-expiry-worker", [gateway], directory, worker, lambda: ready(worker_port)):
                verify_event(fast.received.get(timeout=2.5), healthy[0], healthy_project, request)
                assert slow.received.empty()
                items, _ = call(api, path, 200, headers=expired_session)
                assert len(items["items"]) == len(expired)
                assert all(row["state"] == "dead" and row["last_error"] == "retry_window_expired"
                           and row["attempt_count"] == 0 for row in items["items"])
            print("PASS healthy delivery advanced past the expired backlog without a receiver call for dead events")

        if case in ("both", "stall"):
            pending = {enqueue(destinations[path]): path for path in ("/a", "/b", "/a", "/b", "/a", "/b")}
            healthy_request = enqueue(healthy)
            with service("webhook-stall-worker", [gateway], directory, worker, lambda: ready(worker_port)):
                try:
                    samples = [slow.received.get(timeout=3) for _ in range(3)]
                    assert {sample[0] for sample in samples} == set(destinations)
                    verify_event(fast.received.get(timeout=2.5), healthy[0], healthy_project, healthy_request)
                    assert slow.received.empty(), "aliases of the stalled receiver consumed reserved capacity"
                finally:
                    slow.release.set()
                by_request = {}
                for sample in samples + [slow.received.get(timeout=12) for _ in range(2 * len(pending) - len(samples))]:
                    request = json.loads(sample[2])["data"]["request_id"]
                    path = pending[request]
                    assert sample[0] == path
                    by_request.setdefault(request, []).append(verify_event(sample, destinations[path][0], project, request))
                assert set(by_request) == set(pending)
                assert all(len(attempts) == 2 and attempts[0] == attempts[1] for attempts in by_request.values())
                list_path = f"/v1/projects/{project}/webhook-deliveries?account_id={account}"

                def recovered():
                    rows, _ = call(api, list_path, 200, headers=session)
                    return {row["request_id"] for row in rows["items"] if row["state"] == "delivered"
                            and row["attempt_count"] == 2} == set(pending)

                eventually(recovered, "stalled receiver recovery")
            print("PASS the healthy receiver delivered during the stall and all retries kept their signed bytes")

        if case in ("cooldown", "overload"):
            cooldown_seconds = 8 if case == "cooldown" else 2
            slow.error_status = 503 if case == "cooldown" else 429
            slow.retry_after = str(cooldown_seconds) if case == "cooldown" else None
            slow.release.set()
            alias = subscription(session, account, project, "same_url")
            original = enqueue(destinations["/a"])
            path = f"/v1/projects/{project}/webhook-deliveries?account_id={account}"
            with service("webhook-first-worker", [gateway], directory, worker, lambda: ready(worker_port)):
                signed = verify_event(slow.received.get(timeout=3), destinations["/a"][0], project, original)
                first_received = slow.received_at[signed[0]]

                def retry_recorded():
                    rows, _ = call(api, path, 200, headers=session)
                    return any(row["request_id"] == original and row["state"] == "pending"
                               and row["attempt_count"] == 1 and row["last_error"] == "http_error"
                               for row in rows["items"])

                eventually(retry_recorded, "the receiver's retry delay", timeout=4)

            slow.slow = False
            queued = enqueue(alias)
            independent = enqueue(destinations["/b"])
            healthy_request = enqueue(healthy)
            rows, _ = call(api, path, 200, headers=session)
            schedule = {row["request_id"]: row for row in rows["items"]}
            delayed_until = schedule[queued]["receiver_available_after"]
            assert delayed_until and schedule[original]["receiver_available_after"] == delayed_until
            for request in (original, queued):
                row = schedule[request]
                assert row["next_attempt_at"] == max(row["available_at"], delayed_until, key=datetime.fromisoformat)
            assert datetime.fromisoformat(delayed_until) > datetime.fromisoformat(schedule[queued]["available_at"])
            unaffected = schedule[independent]
            assert unaffected["receiver_available_after"] is None
            assert unaffected["next_attempt_at"] == unaffected["available_at"]
            item = schedule[queued]
            detail_path = f"/v1/projects/{project}/webhook-deliveries/{item['id']}?account_id={account}"
            detail, _ = call(api, detail_path, 200, headers=session)
            assert detail["delivery"] == item and detail["attempts"] == []
            event = trace_schedule(session, account, project, queued)
            assert datetime.fromisoformat(event["Eligible to send after (UTC)"]) == datetime.fromisoformat(
                delayed_until
            )
            call(api, f"/v1/projects/{healthy_project}/webhook-deliveries/{item['id']}?account_id={healthy_account}",
                 404, headers=healthy_session)
            call(api, f"/v1/requests/{queued}/trace?account_id={healthy_account}&project_id={healthy_project}",
                 404, headers=healthy_session)
            trace_path = f"/v1/requests/{queued}/trace?account_id={account}&project_id={project}"
            _, original_trace = call(api, trace_path, 200, headers=session)
            trace_poll = {**session, "If-None-Match": original_trace["ETag"]}
            unchanged, _ = call(api, trace_path, 304, headers=trace_poll)
            assert unchanged == b""
            print("PASS scoped webhook list, detail, and request trace report the earliest eligible attempt")
            with service("webhook-replacement-worker", [gateway], directory, worker, lambda: ready(worker_port)):
                sample = slow.received.get(timeout=3)
                assert sample[0] == "/b", "the replacement sent to a receiver still in cooldown"
                verify_event(sample, destinations["/b"][0], project, independent)
                verify_event(fast.received.get(timeout=2.5), healthy[0], healthy_project, healthy_request)
                try:
                    slow.received.get(timeout=0.6)
                except Empty:
                    pass
                else:
                    raise AssertionError("a receiver alias received work before the requested delay elapsed")

                resume = {}
                for _ in range(2):
                    sample = slow.received.get(timeout=11)
                    assert sample[0] == "/a"
                    request = json.loads(sample[2])["data"]["request_id"]
                    sub = destinations["/a"][0] if request == original else alias[0]
                    resume[request] = verify_event(sample, sub, project, request)
                assert set(resume) == {original, queued} and resume[original] == signed
                assert all(slow.received_at[event[0]] - first_received >= cooldown_seconds for event in resume.values())

                def schedules_cleared():
                    results, _ = call(api, path, 200, headers=session)
                    items = results["items"]
                    return len(items) == len(schedule) and all(
                        row["state"] == "delivered" and row["next_attempt_at"] is None
                        and row["receiver_available_after"] is None for row in items
                    )

                eventually(schedules_cleared, "completed deliveries with no pending schedules")
                changed, updated_trace = call(api, trace_path, 200, headers=trace_poll)
                assert changed["evidence"]["delivery_status"] == "delivered"
                assert updated_trace["ETag"] != original_trace["ETag"]
            print("PASS receiver delay survived worker replacement, held its alias, and preserved signed event replay")

        if case == "locked-head":
            held_healthy = [enqueue(healthy) for _ in range(8)]
            ready_request = enqueue(healthy)
            held_expired = [enqueue(destinations["/a"]) for _ in range(8)]
            ready_expired = enqueue(destinations["/a"])
            scope = f"?account_id={account}"
            listing = f"/v1/projects/{project}/webhook-deliveries" + scope
            sql = directory / "locked-head.sql"
            sql.write_text("""
                INSERT INTO gateway_webhook_cooldowns (receiver_digest, available_after)
                VALUES (sha256(convert_to(:'receiver', 'UTF8')), now() + interval '1 minute');
                UPDATE gateway_webhook_deliveries SET deadline_at = now() - interval '1 second'
                WHERE request_id = ANY (string_to_array(:'expired', ','));
            """, encoding="utf-8")
            command(*psql, "-v", f"receiver={slow.url('/a')}",
                    "-v", "expired=" + ",".join([*held_expired, ready_expired]), "-f", sql, cwd=directory, env=sql_env)
            with subprocess.Popen([*psql, "-v", "held=" + ",".join([*held_healthy, *held_expired])], env=sql_env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as blocker:
                try:
                    blocker.stdin.write("BEGIN;\n"
                                        "SELECT count(*) FROM (SELECT id FROM gateway_webhook_deliveries "
                                        "WHERE request_id = ANY (string_to_array(:'held', ',')) FOR UPDATE) locked;\n")
                    blocker.stdin.flush()
                    assert select([blocker.stdout], [], [], 3)[0], "the fixture did not lock the queue heads"
                    assert blocker.stdout.readline() == "16\n"
                    with service("webhook-locked-head", [gateway], directory, worker, lambda: ready(worker_port)):
                        try:
                            sample = fast.received.get(timeout=3)
                        except Empty as error:
                            raise AssertionError("a locked queue head hid the next eligible delivery") from error
                        verify_event(sample, healthy[0], healthy_project, ready_request)

                        def expired_closed(requests):
                            page, _ = call(api, listing, 200, headers=session)
                            rows = {row["request_id"]: row for row in page["items"]}
                            return all(rows[request]["state"] == "dead"
                                       and rows[request]["last_error"] == "retry_window_expired" for request in requests)

                        eventually(lambda: expired_closed([ready_expired]), "expired delivery behind the locked head", timeout=3)
                        assert fast.received.empty() and slow.received.empty()
                        blocker.stdin.write("ROLLBACK;\n\\q\n")
                        blocker.stdin.flush()
                        assert blocker.wait(timeout=3) == 0
                        remaining = set(held_healthy)
                        for _ in held_healthy:
                            sample = fast.received.get(timeout=3)
                            request = json.loads(sample[2])["data"]["request_id"]
                            remaining.remove(request)
                            verify_event(sample, healthy[0], healthy_project, request)
                        eventually(lambda: expired_closed(held_expired), "released expired deliveries", timeout=3)
                        assert slow.received.empty()
                finally:
                    if blocker.poll() is None:
                        blocker.terminate()
            print("PASS oldest row locks did not hide sendable or expired events in either subscription")

        if case == "cooldown-backlog":
            alias = subscription(session, account, project, "same_url")
            queued = {enqueue(destinations["/a"] if index % 2 == 0 else alias) for index in range(10)}
            expired = enqueue(alias)
            exhausted = enqueue(alias)
            revoked_target = subscription(session, account, project, "same_url")
            revoked = enqueue(revoked_target)
            scope = f"?account_id={account}"
            base = f"/v1/projects/{project}"
            call(api, base + f"/webhooks/{revoked_target[0]['id']}" + scope, 204, method="DELETE", headers=session)
            independent = enqueue(destinations["/b"])
            healthy_request = enqueue(healthy)
            sql = directory / "cooldown-backlog.sql"
            sql.write_text("""
                INSERT INTO gateway_webhook_cooldowns (receiver_digest, available_after)
                VALUES (sha256(convert_to(:'receiver', 'UTF8')), now() + interval '1 minute');
                -- Fill the due probe with older paused deliveries so the worker must search all lanes.
                WITH fillers AS (
                    INSERT INTO gateway_requests (
                        id, account_id, project_id, actor_id, idempotency_digest, intent_digest,
                        model, offer_id, provider, adapter, quote, mock_latency_ms, estimated_usd_nanos,
                        created_at, canceled_at, webhook_subscription_id
                    )
                    SELECT 'req_' || lpad(n::text, 26, '0'), r.account_id, r.project_id, 'webhook-filler',
                           encode(sha256(convert_to(n::text, 'UTF8')), 'hex'), r.intent_digest,
                           r.model, r.offer_id, r.provider, r.adapter, r.quote, r.mock_latency_ms, 0,
                           now() - interval '2 hours', now() - interval '1 hour', r.webhook_subscription_id
                    FROM gateway_requests r CROSS JOIN generate_series(1, 64) n WHERE r.id = :'expired'
                    RETURNING id, canceled_at
                )
                INSERT INTO gateway_webhook_deliveries (id, request_id, event_type, occurred_at, payload, available_at)
                SELECT 'whd_' || right(id, 26), id, 'request.canceled', canceled_at, '{}', canceled_at
                FROM fillers;
                UPDATE gateway_webhook_deliveries SET deadline_at = now() - interval '1 second'
                WHERE request_id = :'expired';
                UPDATE gateway_webhook_deliveries SET state = 'sending', attempt_count = 6
                WHERE request_id = :'exhausted';
                INSERT INTO gateway_webhook_attempts (delivery_id, number)
                SELECT id, 6 FROM gateway_webhook_deliveries WHERE request_id = :'exhausted';
            """, encoding="utf-8")
            command(*psql, "-v", f"receiver={slow.url('/a')}", "-v", f"expired={expired}",
                    "-v", f"exhausted={exhausted}", "-f", sql, cwd=directory, env=sql_env)
            slow.slow = False
            with service("webhook-cooled-backlog", [gateway], directory, worker, lambda: ready(worker_port)):
                sample = slow.received.get(timeout=3)
                assert sample[0] == "/b"
                verify_event(sample, destinations["/b"][0], project, independent)
                verify_event(fast.received.get(timeout=3), healthy[0], healthy_project, healthy_request)
                listing = base + "/webhook-deliveries"
                expected = {expired: "retry_window_expired", exhausted: "lease_expired", revoked: "subscription_revoked"}

                def backlog_settled():
                    page, _ = call(api, listing + scope, 200, headers=session)
                    rows = {row["request_id"]: row for row in page["items"]}
                    for request in queued:
                        row = rows[request]
                        assert row["state"] == "pending" and row["attempt_count"] == 0
                    if any(rows[request]["state"] != "dead" for request in expected):
                        return False
                    assert {request: rows[request]["last_error"] for request in expected} == expected
                    detail, _ = call(api, listing + f"/{rows[exhausted]['id']}" + scope, 200, headers=session)
                    attempt, = detail["attempts"]
                    assert attempt["number"] == 6 and attempt["outcome"] == "lease_expired"
                    return True

                eventually(backlog_settled, "cooled backlog cleanup", timeout=3)
                assert slow.received.empty(), "an event was sent to the paused receiver"
            print("PASS cooled backlog sent only healthy work and closed expired, exhausted, and revoked deliveries")

        if case == "cooldown-concurrent":
            alias = subscription(session, account, project, "same_url")
            original = enqueue(destinations["/a"])
            slow.retry_after = "5"
            path = f"/v1/projects/{project}/webhook-deliveries?account_id={account}"
            peer_port = loopback_port()
            peer = dict(worker, API_GATEWAY_PORT=str(peer_port))
            with service("webhook-cooldown-writer", [gateway], directory, worker, lambda: ready(worker_port)):
                signed = verify_event(slow.received.get(timeout=3), destinations["/a"][0], project, original)
                with subprocess.Popen([*psql, "-v", f"receiver={slow.url('/a')}"], env=sql_env,
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as blocker:
                    try:
                        # The uncommitted row stalls the real worker's cooldown upsert without being visible to readers.
                        blocker.stdin.write("BEGIN;\n"
                                            "INSERT INTO gateway_webhook_cooldowns (receiver_digest, available_after) "
                                            "VALUES (sha256(convert_to(:'receiver', 'UTF8')), clock_timestamp());\n"
                                            "SELECT pg_backend_pid();\n")
                        blocker.stdin.flush()
                        assert select([blocker.stdout], [], [], 3)[0], "the fixture did not insert its row"
                        blocker_pid = int(blocker.stdout.readline())
                        slow.release.set()

                        def cooldown_blocked():
                            query = ("SELECT EXISTS (SELECT 1 FROM pg_stat_activity "
                                     f"WHERE {blocker_pid} = ANY (pg_blocking_pids(pid)) "
                                     "AND query LIKE 'INSERT INTO gateway_webhook_cooldowns%')")
                            return command(*psql, "-c", query, cwd=directory, env=sql_env) == "t"

                        eventually(cooldown_blocked, "the live cooldown write blocking on the fixture", timeout=3)
                        slow.slow = False
                        queued = {enqueue(destinations["/a"]): destinations["/a"][0], enqueue(alias): alias[0]}
                        independent = enqueue(destinations["/b"])
                        healthy_request = enqueue(healthy)
                        with service("webhook-concurrent-peer", [gateway], directory, peer, lambda: ready(peer_port)):
                            sample = slow.received.get(timeout=3)
                            assert sample[0] == "/b", "a worker leased an event during the receiver cooldown write"
                            verify_event(sample, destinations["/b"][0], project, independent)
                            verify_event(fast.received.get(timeout=3), healthy[0], healthy_project, healthy_request)
                            rows, _ = call(api, path, 200, headers=session)
                            pending = {row["request_id"]: row["attempt_count"] for row in rows["items"]
                                       if row["request_id"] in queued}
                            assert pending == dict.fromkeys(queued, 0)
                            blocker.stdin.write("ROLLBACK;\n\\q\n")
                            blocker.stdin.flush()
                            assert blocker.wait(timeout=3) == 0

                            def shared_delay():
                                rows, _ = call(api, path, 200, headers=session)
                                waits = [row["receiver_available_after"] for row in rows["items"]
                                         if row["request_id"] in (original, *queued)]
                                return len(waits) == 3 and None not in waits and len(set(waits)) == 1

                            eventually(shared_delay, "the committed delay on all receiver aliases", timeout=3)
                            try:
                                slow.received.get(timeout=0.5)
                            except Empty:
                                pass
                            else:
                                raise AssertionError("a receiver alias received work during the committed cooldown")
                            remaining = {original: destinations["/a"][0], **queued}
                            for _ in range(len(remaining)):
                                sample = slow.received.get(timeout=7)
                                assert sample[0] == "/a"
                                request = json.loads(sample[2])["data"]["request_id"]
                                event = verify_event(sample, remaining.pop(request), project, request)
                                if request == original:
                                    assert event == signed
                    finally:
                        if blocker.poll() is None:
                            blocker.terminate()
            print("PASS a concurrent cooldown write deferred both aliases while unrelated receivers stayed available")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--case", default="both",
                        choices=("both", "expired", "stall", "cooldown", "overload",
                                 "cooldown-concurrent", "cooldown-backlog", "locked-head", "history", "registry", "idle"))
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-webhook-backlog-") as temporary:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(temporary),
                 verification=lambda *params: verify(*params, args.case))


if __name__ == "__main__":
    main()
