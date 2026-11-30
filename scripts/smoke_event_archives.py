"""Verify scheduled event retirement and scoped recovery with a disposable bucket and gateway."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from hashlib import sha256
from http.client import HTTPConnection
import importlib.util
import json
from pathlib import Path
from secrets import token_hex
import socket
import subprocess
from tempfile import TemporaryDirectory
from threading import Event
from urllib.parse import urlencode, urlsplit

from postgres_tools import hold_database_locks, postgres_bin
from smoke_cell_faults import BucketHandler, Connector, HeldBucket, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_workflow_contract import HOST, ROOT, assert_private_response, call, command, loopback_port, provision, ready, rehearse, service


MAX_ARCHIVE_BYTES = 8 * 1024 * 1024


class ColdArchiveHandler(BucketHandler):
    def do_GET(self):
        requested = urlsplit(self.path).path
        with self.server.lock:
            self.server.read_paths.append(requested)
            fault = self.server.read_faults.get(requested)
        if fault is None and not self.server.cold.is_set():
            return super().do_GET()
        path = self.signed_path()
        with self.server.lock:
            if not path or path not in self.server.objects:
                self.reply(404)
                return
        if fault == "unavailable":
            self.reply(503)
            return
        if isinstance(fault, Event):
            if not fault.wait(8):
                self.reply(503)
                return
            return super().do_GET()
        if self.server.hold_verification.is_set():
            self.server.verification_started.set()
            if not self.server.release_verification.wait(7):
                self.reply(503)
                return
        self.reply(403, b"<Error><Code>InvalidObjectState</Code></Error>")

    def do_POST(self):
        request = urlsplit(self.path)
        body = self.rfile.read(min(4096, int(self.headers.get("Content-Length", "0"))))
        with self.server.lock:
            if (request.query != "restore" or request.path not in self.server.objects
                    or not self.headers.get("Authorization", "").startswith("AWS4-HMAC-SHA256 Credential=fixture-access/")
                    or self.headers.get("X-Amz-Content-Sha256") != sha256(body).hexdigest()
                    or b"<Days>1</Days>" not in body or b"<Tier>Standard</Tier>" not in body):
                self.reply(400)
                return
            self.server.restore_requests.append(request.path)
        self.reply(202)


@contextmanager
def hold_export_reads(port, bucket, object_path, paths, auth):
    release = Event()
    with bucket.lock:
        bucket.read_faults[object_path] = release
        before = bucket.read_paths.count(object_path)
    with ThreadPoolExecutor(max_workers=len(paths)) as readers:
        try:
            pending = [
                readers.submit(call, port, path, status, headers=auth, timeout=8, max_bytes=MAX_ARCHIVE_BYTES)
                for path, status in paths
            ]
            eventually(lambda: bucket.read_paths.count(object_path) >= before + len(paths),
                       "the scoped exports to reach storage", timeout=5)
            yield pending
        finally:
            with bucket.lock:
                bucket.read_faults.pop(object_path)
            release.set()


def assert_export_errors(pending, codes):
    for request, code in zip(pending, codes, strict=True):
        denied, headers = request.result(timeout=5)
        assert denied["error"]["code"] == code
        assert "no-store" in headers["Cache-Control"]
        assert "X-TokenCraft-Next-After" not in headers and "X-TokenCraft-Content-Sha256" not in headers


def verify_export_delivery(port, account, project, session, reader, bucket, archive, advance_clock,
                           expected_project, expected_client):
    body = {"project_id": project, "client_ref": "studio-first"}
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=reader, body=body)
    page = f"/v1/exports/{snapshot['id']}/data"
    feed = "/v1/exports/events?" + urlencode({"project_id": project})
    download = f"/v1/archives/{archive}/data"
    with bucket.lock:
        object_path, = (path for path in bucket.objects if archive in path)

    prefix = f"/v1/projects/{project}"
    query = "?" + urlencode({"account_id": account})
    credential, _ = call(port, prefix + "/service-principals" + query, 201, method="POST",
                         headers=session, body={"name": "Export delivery fixture", "scopes": ["exports:read"]})
    auth = {"Authorization": "Bearer " + credential["token"]}
    with hold_export_reads(port, bucket, object_path, [(path, 401) for path in (page, feed, download)], auth) as pending:
        call(port, prefix + f"/keys/{credential['id']}" + query, 204, method="DELETE", headers=session)
    assert_export_errors(pending, ["unauthorized"] * 3)
    for path, expected in ((page, expected_client), (feed, expected_project), (download, expected_project)):
        result, headers = call(port, path, 200, headers=reader, max_bytes=MAX_ARCHIVE_BYTES)
        assert result == expected and headers["X-TokenCraft-Content-Sha256"] == sha256(expected).hexdigest()
    print("PASS revoked export credentials received private denials while authorized readers kept the same bytes")

    manifest, _ = call(port, f"/v1/archives/{archive}", 200, headers=reader)
    try:
        with hold_export_reads(port, bucket, object_path, [(page, 404), (download, 409)], reader) as pending:
            advance_clock("""
                UPDATE gateway_export_snapshots
                SET created_at = now() - interval '2 days', expires_at = now() - interval '1 day'
                WHERE id = :'snapshot';
                UPDATE gateway_archives SET restored_until = now() - interval '1 second' WHERE id = :'archive';
            """, snapshot=snapshot["id"], archive=archive)
        assert_export_errors(pending, ["not_found", "conflict"])
    finally:
        advance_clock("UPDATE gateway_archives SET restored_until = :'until'::timestamptz WHERE id = :'archive';",
                      until=manifest["restored_until"], archive=archive)
    print("PASS snapshot and restore-window expiration stopped pending downloads without advancing a cursor")


@contextmanager
def slow_download(port, path, auth):
    with socket.socket() as connection:
        connection.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 * 1024)
        connection.settimeout(5)
        connection.connect((HOST, port))
        client = HTTPConnection(HOST, port)
        client.sock = connection
        try:
            client.request("GET", path, headers={"Origin": f"http://localhost:{port}", **auth})
            with client.getresponse() as response:
                assert response.status == 200
                assert int(response.headers["Content-Length"]) >= 5 * 1024 * 1024
                yield
        finally:
            client.close()


def verify_archive_download_capacity(port, path, reader, client, project, expected_archive, first_event):
    def retry_download():
        body, headers = call(port, path, (200, 503), headers=reader, max_bytes=MAX_ARCHIVE_BYTES)
        if isinstance(body, dict):
            return False
        assert body == expected_archive
        assert headers["X-TokenCraft-Content-Sha256"] == sha256(body).hexdigest()
        return True

    with slow_download(port, path, reader):
        with slow_download(port, path, reader):
            busy, headers = call(port, path, (200, 503), headers=reader, max_bytes=MAX_ARCHIVE_BYTES)
            assert isinstance(busy, dict), "A third archive download succeeded while two responses were stalled"
            assert busy["error"]["code"] == "export_capacity"
            assert headers["Retry-After"] == "2"
            assert headers["Cache-Control"] == "private, no-store"
            call(port, path, 401)
            call(port, path, 404, headers=client)
            feed = f"/v1/exports/events?project_id={project}&limit=1"
            assert call(port, feed, 200, headers=client)[0] == first_event
            receipt, _ = call(port, "/v1/image", 202, method="POST",
                              headers={**client, "Idempotency-Key": token_hex(16)},
                              body={"model": "example_image", "task": "text_to_image",
                                    "prompt": "Archive contention fixture", "count": 1, "aspect_ratio": "1:1"})
            call(port, receipt["status_url"], 200, headers=client)
        eventually(retry_download, "archive download after one disconnect", timeout=5)

    wait_for_status(port, receipt, client, "succeeded", 18)
    print("PASS stalled archive downloads applied backpressure and left scoped exports and admission available")
    return receipt["id"]


def verify_archive_page_isolation(port, account, project, session, reader, bucket, archive, expected, query):
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=reader, body={"project_id": project})
    page = f"/v1/exports/{snapshot['id']}/data"
    feed = f"/v1/exports/events?project_id={project}"
    hot, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST", headers=session,
                  body={"name": "Hot export isolation fixture"})
    hot_scope = {"account_id": account, "project_id": hot["id"]}
    query("""
        INSERT INTO gateway_export_events (account_id, project_id, request_id, event_type, occurred_at, data)
        VALUES (:'account', :'project', 'hot-export-fixture', 'request.accepted', now(), '{}');
        SELECT publish_gateway_export_events(1000, :'project');
    """, account=account, project=hot["id"])
    hot_url = "/v1/exports/events?" + urlencode(hot_scope)
    hot_events, _ = call(port, hot_url, 200, headers=session)
    assert json.loads(hot_events)["request_id"] == "hot-export-fixture"

    with bucket.lock:
        object_path, = (path for path in bucket.objects if archive in path)
        before = bucket.read_paths.count(object_path)
    with ThreadPoolExecutor(max_workers=2) as clients:
        with hold_export_reads(port, bucket, object_path, [(feed, 200), (page, 200)], reader) as held:
            excess = [clients.submit(call, port, path, 503, headers=reader, timeout=4) for path in (feed, page)]
            eventually(lambda: all(task.done() for task in excess) or bucket.read_paths.count(object_path) >= before + 4,
                       "excess archive pages to reject or reach storage", timeout=3)
            assert call(port, hot_url, 200, headers=session, timeout=2)[0] == hot_events
            live, _ = call(port, "/v1/exports", 201, method="POST", headers=session, body=hot_scope, timeout=2)
            assert call(port, f"/v1/exports/{live['id']}/data?" + urlencode(hot_scope),
                        200, headers=session, timeout=2)[0] == hot_events
            for pending in excess:
                denied, headers = pending.result(timeout=4)
                assert denied["error"]["code"] == "export_capacity" and headers["Retry-After"] == "2"
                assert_private_response(headers)
                assert "X-TokenCraft-Next-After" not in headers
        assert all(task.result(timeout=5)[0] == expected for task in held)
    print("PASS stalled archive-backed pages left a separate live feed and snapshot responsive")

    first, remainder = expected.split(b"\n", 1)
    event = json.loads(first)
    with slow_download(port, page, reader), slow_download(port, feed, reader):
        denied, headers = call(port, feed, 503, headers=reader, timeout=2)
        assert denied["error"]["code"] == "export_capacity" and headers["Retry-After"] == "2"
        assert call(port, hot_url, 200, headers=session, timeout=2)[0] == hot_events
        # Keep one verified event hot in this fixture so the same feed has a prefix to return.
        query("UPDATE gateway_export_events SET archive_id = NULL, data = :'data'::jsonb WHERE id = :'event';",
              data=json.dumps(event["data"]), event=event["id"])
        try:
            prefix, headers = call(port, feed, 200, headers=reader, timeout=2)
            assert prefix == first + b"\n"
            assert headers["X-TokenCraft-Has-More"] == "true"
            assert headers["X-TokenCraft-Next-After"] == event["id"]
            assert headers["X-TokenCraft-Content-Sha256"] == sha256(prefix).hexdigest()
        finally:
            query("UPDATE gateway_export_events SET archive_id = :'archive', data = NULL WHERE id = :'event';",
                  archive=archive, event=event["id"])

    def recovered():
        body, _ = call(port, feed + "&after=" + event["id"], (200, 503), headers=reader, max_bytes=MAX_ARCHIVE_BYTES)
        if isinstance(body, dict):
            return False
        assert body == remainder
        return True

    eventually(recovered, "archive page continuation after the transport released capacity", timeout=5)
    print("PASS slow archive page consumers preserved a verified hot prefix and resumed from its cursor")


def verify_export_backpressure(port, directory, psql, pg_env, project, auth, after):
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=auth,
                       body={"project_id": project, "after": after})
    path = f"/v1/exports/{snapshot['id']}/data"
    expected, _ = call(port, path, 200, headers=auth)
    assert expected
    with ThreadPoolExecutor(max_workers=10) as reads, subprocess.Popen(
        [psql, "-XqAtw", "-v", "ON_ERROR_STOP=1"],
        cwd=directory, env=pg_env, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
    ) as holder:
        try:
            holder.stdin.write("SET lock_timeout = '3s';\nBEGIN;\n"
                               "LOCK TABLE gateway_export_snapshots IN ACCESS EXCLUSIVE MODE;\nSELECT 'held';\n")
            holder.stdin.flush()
            assert holder.stdout.readline().strip() == "held"

            def waiting_for_snapshot():
                return int(command(psql, "-XqAtw", "-c",
                    "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                    "AND query LIKE '%FROM gateway_export_snapshots%'",
                    cwd=directory, env=pg_env))

            admitted = [reads.submit(call, port, path, 200, headers=auth) for _ in range(4)]
            eventually(lambda: waiting_for_snapshot() == 4, "four held export reads", timeout=3)
            excess = [reads.submit(call, port, path, 503, headers=auth) for _ in range(6)]

            def backpressure_ready():
                count = waiting_for_snapshot()
                assert count < 10, "Export downloads occupied all ten gateway database connections"
                return all(task.done() for task in excess)

            eventually(backpressure_ready, "immediate backpressure for excess exports", timeout=3)
            assert waiting_for_snapshot() == 4
            responses = [task.result() for task in excess]
            responses.append(call(port, f"/v1/exports/events?project_id={project}", 503, headers=auth))
            responses.append(call(port, "/v1/exports", 503, method="POST", headers=auth, body={"project_id": project}))
            for payload, headers in responses:
                assert payload["error"]["code"] == "export_capacity"
                assert headers.get("Retry-After") == "2"
                assert headers.get("Cache-Control") == "private, no-store"

            receipt, _ = call(port, "/v1/image", 202, method="POST", headers={**auth, "Idempotency-Key": token_hex(16)},
                              body={"model": "example_image", "task": "text_to_image", "prompt": "Export contention fixture",
                                    "count": 1, "aspect_ratio": "1:1"})
            call(port, receipt["status_url"], 200, headers=auth)
            assert waiting_for_snapshot() == 4
        finally:
            holder.stdin.close()
            holder.wait(timeout=5)
        assert all(task.result(timeout=5)[0] == expected for task in admitted)
    wait_for_status(port, receipt, auth, "succeeded", 18)
    assert call(port, path, 200, headers=auth)[0] == expected
    print("PASS export backpressure capped blocked reads and preserved admission, status and exact snapshot bytes")


def verify_export_metadata_capacity(port, peer, account, project, session, reader, archive, query, hold):
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=reader,
                       body={"project_id": project})
    projects = f"/v1/projects?account_id={account}"
    detail = f"/v1/exports/{snapshot['id']}"
    manifest = f"/v1/archives/{archive}"
    paths = [
        (f"/v1/exports?project_id={project}", 200),
        (detail, 200),
        (f"/v1/archives?project_id={project}", 200),
        (manifest + "/data", 409),
    ]
    tables = "LOCK TABLE gateway_export_snapshots, gateway_archives IN ACCESS EXCLUSIVE MODE;"

    def waiting():
        return int(query("""
            SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
               AND (query LIKE 'SELECT id, project_id, client_ref, after_event_id,%'
                    OR query LIKE 'SELECT id, project_id, client_ref, export_id,%');
        """))

    def busy(response):
        body, headers = response
        assert body["error"]["code"] == "export_capacity"
        assert headers["Retry-After"] == "2"
        assert_private_response(headers)
        assert "X-TokenCraft-Next-After" not in headers and "X-TokenCraft-Content-Sha256" not in headers

    with ThreadPoolExecutor(max_workers=10) as reads:
        with hold(tables):
            admitted = [reads.submit(call, port, path, status, headers=reader) for path, status in paths]
            eventually(lambda: waiting() == 4, "four held export metadata reads", timeout=3)
            excess = [reads.submit(call, port, paths[i % len(paths)][0], 503, headers=reader) for i in range(6)]

            def backpressure():
                return waiting() == 10 or all(task.done() for task in excess)

            eventually(backpressure, "export metadata backpressure", timeout=3)
            blocked = waiting()
            assert blocked == 4, f"Expected four blocked metadata reads, observed {blocked}"
            for task in excess:
                busy(task.result())
            call(port, projects, 200, headers=session)
        assert admitted[1].result(timeout=5)[0] == snapshot
        for task in admitted:
            task.result(timeout=5)
    with hold(tables):
        busy(call(port, manifest, 503, headers=reader))
    print("PASS four export metadata reads preserved project reads and returned private retry hints on saturation and timeout")

    project_path = f"/v1/projects/{project}"
    account_query = f"?account_id={account}"
    credential, _ = call(port, project_path + "/service-principals" + account_query, 201, method="POST",
                         headers=session, body={"name": "Export metadata fixture", "scopes": ["exports:read"]})
    auth = {"Authorization": "Bearer " + credential["token"]}
    with ThreadPoolExecutor(max_workers=2) as reads:
        with hold(tables):
            pending = [reads.submit(call, port, path, 401, headers=auth) for path in (detail, manifest)]
            eventually(lambda: waiting() >= 2, "both metadata lookups to wait", timeout=3)
            call(peer, project_path + f"/keys/{credential['id']}" + account_query, 204, method="DELETE", headers=session)
        assert_export_errors(pending, ["unauthorized"] * len(pending))
    assert call(port, detail, 200, headers=reader)[0] == snapshot
    assert call(port, manifest, 200, headers=reader)[0]["id"] == archive
    print("PASS revoked readers could not receive export or archive metadata after a database wait")


def verify_byte_paging(port, project, auth, archived):
    spec = importlib.util.spec_from_file_location("export_to_postgres", ROOT / "examples/postgres/export_to_postgres.py")
    importer = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(importer)
    base = f"http://{HOST}:{port}"
    token = auth["Authorization"].removeprefix("Bearer ")
    binding = {"project": project, "client": ""}
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=auth, body={"project_id": project})
    snapshot_path = f"/v1/exports/{snapshot['id']}/data"

    def download(path, **query):
        cursor, pages = "", []
        for _ in range(32):
            params = {**query, **({"after": cursor} if cursor else {})}
            payload, headers = importer.gateway(base, token, path + "?" + urlencode(params))
            _, cursor, more = importer.read_page(payload, headers, binding, cursor)
            pages.append(payload)
            if more == "false":
                return pages
        raise AssertionError("export did not reach the final cursor")

    expected = b"".join(download(snapshot_path, limit=1))
    assert expected.startswith(archived) and len(expected) > MAX_ARCHIVE_BYTES
    for pages in (download(snapshot_path), download("/v1/exports/events", project_id=project)):
        assert sum(len(page) >= 5 * 1024 * 1024 for page in pages) == 2
        assert b"".join(pages) == expected
    print("PASS live and snapshot pages split between large archived and hot events with exact importer cursors")


def verify_later_cold_archive(port, scope, session, auth, bucket, first, second, third):
    project = scope["project_id"]
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=auth, body={"project_id": project})
    paths = (f"/v1/exports/{snapshot['id']}/data", "/v1/exports/events")

    @contextmanager
    def fault_object(archive, fault="cold"):
        with bucket.lock:
            path, = (path for path in bucket.objects if archive in path)
            bucket.read_faults[path] = fault
            bucket.read_paths.clear()
        try:
            yield path
        finally:
            with bucket.lock:
                bucket.read_faults.pop(path)
            if isinstance(fault, Event):
                fault.set()

    def read(path, *, after=None, status=200, timeout=5):
        query = {"project_id": project, **({"after": after} if after else {})}
        return call(port, path + "?" + urlencode(query), status, headers=auth,
                    max_bytes=MAX_ARCHIVE_BYTES, timeout=timeout)

    def cursor(body, headers):
        assert headers["X-TokenCraft-Has-More"] == "true"
        assert headers["X-TokenCraft-Content-Sha256"] == sha256(body).hexdigest()
        last = json.loads(body.splitlines()[-1])["id"]
        assert headers["X-TokenCraft-Next-After"] == last
        return last

    for path in paths:
        with fault_object(second):
            body, headers = read(path)
            assert body == first
            error, error_headers = read(path, after=cursor(body, headers), status=409)
            assert error["error"]["code"] == "archive_retrieval_required"
            assert "X-TokenCraft-Next-After" not in error_headers

        with fault_object(third) as cold_path:
            body, headers = read(path)
            assert body.startswith(first)
            with bucket.lock:
                assert cold_path not in bucket.read_paths
            remainder, remainder_headers = read(path, after=cursor(body, headers))
            assert len(remainder) >= 5 * 1024 * 1024
            before_cold = cursor(remainder, remainder_headers)
            error, _ = read(path, after=before_cold, status=409)
            assert error["error"]["code"] == "archive_retrieval_required"
        recovered, final = read(path, after=before_cold)
        assert recovered and final["X-TokenCraft-Has-More"] == "false"
        assert final["X-TokenCraft-Content-Sha256"] == sha256(recovered).hexdigest()
        expected_remaining = body[len(first):] + remainder + recovered

        with fault_object(second, "unavailable"):
            body, headers = read(path)
            assert body == first
            error, error_headers = read(path, after=cursor(body, headers), status=503)
            assert error["error"]["code"] == "service_unavailable"
            assert "X-TokenCraft-Next-After" not in error_headers
        with fault_object(second, Event()) as stalled_path:
            body, headers = read(path, timeout=5)
            assert body == first
            with bucket.lock:
                assert stalled_path in bucket.read_paths
            after_stall = cursor(body, headers)
        remaining, final = read(path, after=after_stall)
        assert remaining == expected_remaining and final["X-TokenCraft-Has-More"] == "false"
    print("PASS readable archive prefixes advance the cursor and byte overflow skips later storage reads")
    print("PASS failed and stalled lookahead return verified pages and retry from the same cursor")

    def seal(after=None):
        queued, _ = call(port, "/v1/archives", 202, method="POST", headers=session,
                         body={**scope, "export_id": snapshot["id"], "after": after})
        path = f"/v1/archives/{queued['id']}"

        def detail():
            return call(port, path, 200, headers=auth)[0]

        eventually(lambda: detail()["state"] in ("stored", "archive_failed"), "the manual seal to settle", timeout=10)
        return detail()

    def restored(manifest):
        path = f"/v1/archives/{manifest['id']}"
        call(port, path + "/restore", 202, method="POST", headers=auth)
        eventually(lambda: call(port, path, 200, headers=auth)[0]["state"] == "available",
                   "the manual seal to verify", timeout=10)
        data, _ = call(port, path + "/data", 200, headers=auth, max_bytes=MAX_ARCHIVE_BYTES)
        assert sha256(data).hexdigest() == manifest["content_sha256"]
        return data

    with fault_object(second):
        head = seal()
        assert head["state"] == "stored" and head["has_more"] is True, head["error_code"]
        assert head["last_event_id"] == json.loads(first.splitlines()[-1])["id"]
        blocked = seal(head["last_event_id"])
        assert blocked["state"] == "archive_failed" and blocked["error_code"] == "archive_source_retrieval_required"
        assert blocked["last_event_id"] is None and blocked["stored_at"] is None
        assert restored(head) == first

    tail = seal(head["last_event_id"])
    assert tail["id"] == blocked["id"]
    parts = []
    for _ in range(4):
        assert tail["state"] == "stored", tail["error_code"]
        parts.append(restored(tail))
        if not tail["has_more"]:
            break
        tail = seal(tail["last_event_id"])
    else:
        raise AssertionError("the manual seal did not reach the end of the snapshot")
    assert b"".join(parts) == expected_remaining
    print("PASS a manual seal retained a verified prefix and recovered the same continuation after retrieval")


def verify_export_publication(port, session, account, directory, psql, pg_env, query):
    projects = []
    for label in ("busy", "snapshot", "background"):
        project, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST", headers=session,
                          body={"name": f"Publication {label} fixture"})
        projects.append(project["id"])
        query("INSERT INTO gateway_export_events (account_id, project_id, request_id, event_type, occurred_at, data) "
              "VALUES (:'account', :'project', :'request', 'request.accepted', now(), '{}');",
              account=account, project=project["id"], request=label)
    busy, snapshot_project, background = projects

    def read(project, after=None, limit=500):
        params = {"account_id": account, "project_id": project, "limit": limit}
        if after:
            params["after"] = after
        body, headers = call(port, "/v1/exports/events?" + urlencode(params), 200, headers=session)
        return list(map(json.loads, body.splitlines())), headers

    with subprocess.Popen([psql, "-XqwAt", "-v", "ON_ERROR_STOP=1", "-v", f"project={busy}"],
                          cwd=directory, env=pg_env, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as holder:
        try:
            holder.stdin.write("BEGIN;\nSELECT publish_gateway_export_events(1000, :'project');\n")
            holder.stdin.flush()
            assert holder.stdout.readline().strip() == "1"
            query("INSERT INTO gateway_export_events (account_id, project_id, request_id, event_type, occurred_at, data) "
                  "VALUES (:'account', :'project', 'later', 'request.accepted', now(), '{}');",
                  account=account, project=busy)
            snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=session,
                               body={"account_id": account, "project_id": snapshot_project})
            assert not snapshot["pending_at_creation"], "Another project blocked snapshot publication"
            assert [row["request_id"] for row in read(snapshot_project)[0]] == ["snapshot"]
            assert query("SELECT publish_gateway_export_events(1000, NULL);") == "1"
            assert [row["request_id"] for row in read(background)[0]] == ["background"]
            events, headers = read(busy)
            assert events == [] and headers["X-TokenCraft-Publication-Pending"] == "true"
        finally:
            holder.stdin.close()
            holder.wait(timeout=5)

    assert query("SELECT publish_gateway_export_events(1000, :'project');", project=busy) == "2"
    first, headers = read(busy, limit=1)
    second, last = read(busy, after=headers["X-TokenCraft-Next-After"])
    assert [row["request_id"] for row in first + second] == ["busy", "later"]
    assert last["X-TokenCraft-Publication-Pending"] == "false"
    assert query("SELECT watermark FROM gateway_export_heads WHERE project_id = :'project';", project=busy) == "2"
    print("PASS snapshots and background publication advanced independent projects while a publisher held its transaction")


def verify_snapshot_receipts(port, scope, reader, other_reader, cursor, advance_fixture_clock):
    path = "/v1/exports"
    headers = {**reader, "Idempotency-Key": token_hex(16)}
    intent = {**scope, "require_creation_receipt": True}
    call(port, path, 400, method="POST", body=intent, headers=reader)
    call(port, path, 400, method="POST", body=intent, headers={**reader, "Idempotency-Key": "short"})

    def create():
        return call(port, path, (200, 201), method="POST", body=intent, headers=headers)[0]

    with ThreadPoolExecutor(max_workers=2) as workers:
        initial = workers.submit(create)
        retry = workers.submit(create)
        first, second = initial.result(), retry.result()
    assert first == second
    snapshot_id = first["id"]
    assert call(port, path, 200, method="POST", body=scope, headers=headers)[0] == first
    assert call(port, path + "?" + urlencode(scope), 200, headers=reader)[0] == {
        "exports": [first], "next_before": None, "creation_receipts": True,
    }
    for changed in ({"client_ref": "studio-first"}, {"after": cursor}):
        call(port, path, 409, method="POST", body={**intent, **changed}, headers=headers)

    other, _ = call(port, path, 201, method="POST", body=intent,
                    headers={**other_reader, "Idempotency-Key": headers["Idempotency-Key"]})
    assert other["id"] != snapshot_id
    advance_fixture_clock("UPDATE gateway_export_snapshots "
                          "SET created_at = created_at - interval '2 days', expires_at = expires_at - interval '2 days' "
                          "WHERE id = :'snapshot';", snapshot=snapshot_id)
    call(port, path, 409, method="POST", body=intent, headers=headers)
    call(port, path, 201, method="POST", body=intent,
         headers={**reader, "Idempotency-Key": token_hex(16)})
    assert len(call(port, path + "?" + urlencode(scope), 200, headers=reader)[0]["exports"]) == 2
    print("PASS concurrent export creation recovered one receipt, isolated callers and rejected changed or expired keys")


def wait_for_locked_query(query, marker):
    eventually(lambda: query("""
        SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock'
          AND query LIKE '%' || :'marker' || '%');
        """, marker=marker) == "t", f"the query to wait on a lock ({marker})", timeout=5)


def verify_snapshot_authority(port, peer, owner, account, query, hold):
    row, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST", headers=owner,
                  body={"name": "Snapshot authority fixture"})
    project = row["id"]
    project_path = f"/v1/projects/{project}"
    account_query = "?" + urlencode({"account_id": account})
    principal_path = project_path + "/service-principals"
    client = "snapshot-client"
    intent = {"account_id": account, "project_id": project, "require_creation_receipt": True}
    credential, _ = call(port, principal_path + account_query, 201, method="POST", headers=owner,
                         body={"name": "Bound export reader", "client_ref": client,
                               "scopes": ["exports:read"], "attach": False})
    rotate_path = f"{principal_path}/{credential['principal_id']}/keys{account_query}"
    receipt = token_hex(16)

    def bearer(key):
        return {"Authorization": f"Bearer {key['token']}", "Idempotency-Key": receipt}

    def revoke(key):
        call(peer, f"{project_path}/keys/{key['id']}{account_query}", 204, method="DELETE", headers=owner)

    def rotate():
        return call(port, rotate_path, 201, method="POST", body={}, headers=owner)[0]

    def create(headers, status):
        return call(port, "/v1/exports", status, method="POST", body=intent, headers=headers, timeout=12)

    def snapshot_count():
        return query("SELECT count(*) FROM gateway_export_snapshots WHERE project_id = :'project';", project=project)

    def denied_while_waiting(headers, lock_mode, marker, change, status, code):
        before = snapshot_count()
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with hold(f"LOCK TABLE gateway_export_snapshots IN {lock_mode} MODE;"):
                response = tasks.submit(create, headers, status)
                wait_for_locked_query(query, marker)
                change()
            body, response_headers = response.result(timeout=8)
        assert body["error"]["code"] == code and "id" not in body
        assert_private_response(response_headers)
        assert snapshot_count() == before

    insert = "INSERT INTO gateway_export_snapshots"
    lookup = "creation_key_digest = $4"
    denied_while_waiting(bearer(credential), "SHARE", insert, lambda: revoke(credential), 401, "unauthorized")
    assert snapshot_count() == "0"
    replacement = rotate()
    snapshot, _ = create(bearer(replacement), 201)
    assert snapshot["client_ref"] == client
    denied_while_waiting(bearer(replacement), "ACCESS EXCLUSIVE", lookup,
                         lambda: revoke(replacement), 401, "unauthorized")
    assert create(bearer(rotate()), 200)[0] == snapshot
    assert snapshot_count() == "1"

    login = {"email": f"snapshot-fixture-{token_hex(8)}@example.test", "password": token_hex(24)}
    admin, _, _ = provision(port, **login)
    invited, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                      body={"email": login["email"], "role": "admin"})
    call(port, f"/v1/invitations/{invited['invitation_id']}/accept", 200, method="POST", headers=admin,
         body={"invitation": invited["code"]})
    identity, _ = call(port, "/v1/auth/me", 200, headers=admin)
    denied_while_waiting({**admin, "Idempotency-Key": receipt}, "SHARE", insert,
                         lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=admin),
                         401, "unauthorized")
    _, signed_in = call(peer, "/v1/auth/login", 200, method="POST", body=login)
    admin = {"Cookie": signed_in["Set-Cookie"].split(";", 1)[0], "Idempotency-Key": receipt}
    browser_snapshot, _ = create(admin, 201)
    assert browser_snapshot["id"] != snapshot["id"]
    denied_while_waiting(admin, "ACCESS EXCLUSIVE", lookup,
                         lambda: call(peer, f"/v1/accounts/{account}/members/{identity['user']['id']}",
                                      200, method="DELETE", headers=owner),
                         404, "not_found")
    assert snapshot_count() == "2"
    print("PASS snapshot creation and replay used current project key and browser authority under contention")


def verify_archive_worker_isolation(port, scope, session, reader, client, boundary, stored, bucket, advance_clock):
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=session,
                       body={**scope, "after": boundary})
    request, _ = call(port, "/v1/image", 202, method="POST", headers={**client, "Idempotency-Key": token_hex(16)},
                      body={"model": "example_image", "task": "text_to_image", "prompt": "Archive isolation fixture",
                            "count": 1, "aspect_ratio": "1:1"})
    wait_for_status(port, request, client, "succeeded", 18)

    def seal(after=None):
        return call(port, "/v1/archives", 202, method="POST", headers=session,
                    body={**scope, "export_id": snapshot["id"], "after": after})[0]["id"]

    def detail(archive):
        return call(port, f"/v1/archives/{archive}", 200, headers=reader)[0]

    def restore():
        advance_clock("UPDATE gateway_archives SET restored_until = now() - interval '1 hour' WHERE id = :'archive';",
                      archive=stored)
        call(port, f"/v1/archives/{stored}/restore", 202, method="POST", headers=reader)

    bucket.hold.set()
    try:
        first = seal()
        eventually(bucket.stalled_uploads, "held manual archive upload")
        assert seal() == first
        restore()
        advance_clock("UPDATE gateway_export_events SET occurred_at = now() - interval '3 days' "
                      "WHERE request_id = :'request';", request=request["id"])
        eventually(lambda: detail(stored)["state"] == "available",
                   "restore completed while the seal upload was held", timeout=5)

        def queued_schedule():
            return advance_clock(
                "SELECT id FROM gateway_archives WHERE project_id = :'project' AND automatic AND state = 'queued';",
                project=scope["project_id"],
            )

        eventually(queued_schedule, "scheduled range queued while the seal was held", timeout=7)
        scheduled = queued_schedule()
        assert bucket.stalled_uploads() == 1 and detail(first)["state"] == "sealing"
    finally:
        bucket.hold.clear()
        bucket.release.set()
    eventually(lambda: detail(first)["stored_at"], "first seal after releasing the upload")
    eventually(lambda: detail(scheduled)["stored_at"], "scheduled seal after releasing the upload")

    release_read = Event()
    with bucket.lock:
        object_path, = (path for path in bucket.objects if stored in path)
        reads = bucket.read_paths.count(object_path)
        bucket.read_faults[object_path] = release_read
    try:
        restore()
        eventually(lambda: bucket.read_paths.count(object_path) > reads, "held archive restore verification")
        second = seal(detail(first)["last_event_id"])
        eventually(lambda: detail(second)["stored_at"], "seal completed while a restore was held", timeout=5)
        assert detail(stored)["state"] == "restoring"
    finally:
        release_read.set()
        with bucket.lock:
            bucket.read_faults.pop(object_path)
    eventually(lambda: detail(stored)["state"] == "available", "restore after releasing verification")
    print("PASS held seal and restore I/O left the other archive work and range scheduling available")


def verify_archive_write_authority(port, peer, owner, account, project, archive, bucket, query, hold):
    scope = {"account_id": account, "project_id": project}
    principal_path = f"/v1/projects/{project}/service-principals?account_id={account}"
    credential, _ = call(port, principal_path, 201, method="POST", headers=owner,
                         body={"name": "Archive authority fixture", "scopes": ["exports:read"], "attach": False})
    reader = {"Authorization": f"Bearer {credential['token']}"}
    credentials = {"email": f"archive-fixture-{token_hex(8)}@example.test", "password": token_hex(24)}
    admin, _, _ = provision(port, **credentials)
    invited, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                      body={"email": credentials["email"], "role": "admin"})
    call(port, f"/v1/invitations/{invited['invitation_id']}/accept", 200, method="POST", headers=admin,
         body={"invitation": invited["code"]})
    identity, _ = call(port, "/v1/auth/me", 200, headers=admin)
    snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=owner, body=scope)

    def seal_count():
        return query("SELECT count(*) FROM gateway_archives WHERE export_id = :'id';", id=snapshot["id"])

    def restore_state():
        return query("""
          SELECT state, generation, retrieve_cold, restore_check_at, retrieval_attempted_at, retrieval_submissions
          FROM gateway_archives WHERE id = :'id';
          """, id=archive)

    def waiting(path, headers, status, body, lock, marker, change, state):
        before = state()
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with lock:
                response = tasks.submit(call, port, path, status, method="POST", headers=headers, body=body, timeout=12)
                wait_for_locked_query(query, marker)
                if change is not None:
                    change()
            denied, response_headers = response.result(timeout=8)
        assert denied["error"]["code"] == ("unauthorized" if status == 401 else "not_found")
        assert_private_response(response_headers)
        assert state() == before

    seal = {**scope, "export_id": snapshot["id"]}
    snapshot_lock = hold("SELECT id FROM gateway_export_snapshots WHERE id = :'id' FOR UPDATE\n\\gset",
                         id=snapshot["id"])
    waiting("/v1/archives", admin, 401, seal, snapshot_lock, "INSERT INTO gateway_archives AS a",
            lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=admin), seal_count)
    expiring = hold(r"""
        SELECT id FROM gateway_export_snapshots WHERE id = :'id' FOR UPDATE
        \gset
        UPDATE gateway_export_snapshots
        SET created_at = clock_timestamp() - interval '1 minute', expires_at = clock_timestamp() - interval '1 second'
        WHERE id = :'id';
        """, id=snapshot["id"], commit=True)
    waiting("/v1/archives", owner, 404, seal, expiring, "INSERT INTO gateway_archives AS a", None, seal_count)
    assert seal_count() == "0"

    def lock_archive():
        return hold("SELECT id FROM gateway_archives WHERE id = :'id' FOR UPDATE\n\\gset", id=archive)

    restore = f"/v1/archives/{archive}/restore"
    marker = "UPDATE gateway_archives SET state = 'restore_queued'"
    waiting(restore, reader, 401, None, lock_archive(), marker,
            lambda: call(peer, f"/v1/projects/{project}/keys/{credential['id']}?account_id={account}",
                         204, method="DELETE", headers=owner), restore_state)
    _, signed_in = call(peer, "/v1/auth/login", 200, method="POST", body=credentials)
    admin = {"Cookie": signed_in["Set-Cookie"].split(";", 1)[0]}
    waiting(restore + "?" + urlencode({**scope, "retrieve": "true"}), admin, 404, {}, lock_archive(), marker,
            lambda: call(peer, f"/v1/accounts/{account}/members/{identity['user']['id']}",
                         200, method="DELETE", headers=owner), restore_state)
    with bucket.lock:
        assert not bucket.restore_requests
    print("PASS archive seals and restore jobs respected current credentials and snapshot expiry under contention")


def verify(gateway, directory, settings, session, account, project):
    port = int(settings["API_GATEWAY_PORT"])
    worker_port, peer = loopback_port(), loopback_port()
    scope = urlencode({"account_id": account, "project_id": project})
    archive_list = "/v1/archives?" + scope
    principal_path = f"/v1/projects/{project}/service-principals?account_id={account}"
    feed = "/v1/exports/events"
    database = urlsplit(settings["DATABASE_URL"])
    pg_env = dict(PATH=settings["PATH"], PGHOST=database.hostname, PGPORT=str(database.port),
                  PGDATABASE=database.path.lstrip("/"), PGUSER=database.username, PGPASSWORD=database.password)
    psql = postgres_bin() / "psql"

    def advance_fixture_clock(statement, **bindings):
        script = directory / "fixture-clock.sql"
        script.write_text(statement)
        args = [piece for key, value in bindings.items() for piece in ("-v", f"{key}={value}")]
        return command(psql, "-XqwAt", "-v", "ON_ERROR_STOP=1", *args, "-f", script,
                       cwd=directory, env=pg_env)

    def hold(statement, *, commit=False, **bindings):
        args = [piece for key, value in bindings.items() for piece in ("-v", f"{key}={value}")]
        return hold_database_locks((psql, "-XqwAt", "-v", "ON_ERROR_STOP=1", *args), directory, pg_env, statement,
                                   commit=commit)

    with ExitStack() as stack:
        bucket = HeldBucket()
        bucket.RequestHandlerClass = ColdArchiveHandler
        bucket.cold, bucket.hold_verification, bucket.verification_started, bucket.release_verification = (
            Event() for _ in range(4)
        )
        bucket.restore_requests = []
        bucket.read_faults, bucket.read_paths = {}, []
        stack.enter_context(serve(bucket))
        connector = stack.enter_context(serve(Connector()))
        bindings = directory / "archive-connector.json"
        bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "example", "revision": "archive-fixture", "origin": f"http://{HOST}:{connector.server_port}/",
            "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE",
        }]}))
        settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(ROOT / "examples/connector/catalog.json"),
                        TOKENCRAFT_CONNECTORS=str(bindings), TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=connector.token,
                        TOKENCRAFT_DEMO_ARCHIVE_KEY=token_hex(32), TOKENCRAFT_DEMO_ARCHIVE_AUTO_AFTER_DAYS="1",
                        TOKENCRAFT_DEMO_ARCHIVE_RETIRE_AFTER_DAYS="1")
        settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
        settings.update({f"TOKENCRAFT_DEMO_ARCHIVE_S3_{suffix}": value for suffix, value in {
            "ENDPOINT": f"http://{HOST}:{bucket.server_port}", "BUCKET": "fixture-bucket", "REGION": "us-east-1",
            "ACCESS_KEY": "fixture-access", "SECRET_KEY": bucket.secret, "AUTO_RESTORE": "1",
        }.items()})
        stack.enter_context(service("archive-api", [gateway], directory, settings, lambda: ready(port)))
        stack.enter_context(service("archive-peer", [gateway], directory,
            dict(settings, API_GATEWAY_PORT=str(peer), APP_BASE_URL=f"http://localhost:{peer}"), lambda: ready(peer)))
        verify_export_publication(port, session, account, directory, psql, pg_env, advance_fixture_clock)
        verify_snapshot_authority(port, peer, session, account, advance_fixture_clock, hold)
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        workers = stack.enter_context(ExitStack())
        workers.enter_context(service("archive-worker", [gateway], directory, worker, lambda: ready(worker_port)))
        stack.callback(bucket.release_verification.set)

        def key(name, scopes, client=None):
            row, _ = call(port, principal_path, 201, method="POST", headers=session,
                          body={"name": name, "client_ref": client, "scopes": scopes})
            return {"Authorization": "Bearer " + row["token"]}

        project_reader = key("Project archive reader", ["exports:read"])
        clients = [key(label, ["requests:submit", "requests:read", "exports:read"], label)
                   for label in ("studio-first", "studio-second")]
        client_intent = {"project_id": project}
        client_headers = {**clients[0], "Idempotency-Key": token_hex(16)}
        empty, _ = call(port, "/v1/exports", 201, method="POST", body=client_intent, headers=client_headers)
        receipts = []
        for auth in clients:
            receipt, _ = call(port, "/v1/image", 202, method="POST",
                              headers={**auth, "Idempotency-Key": token_hex(16)},
                              body={"model": "example_image", "task": "text_to_image", "prompt": "Private fixture",
                                    "count": 1, "aspect_ratio": "1:1"})
            wait_for_status(port, receipt, auth, "succeeded", 18)
            receipts.append(receipt["id"])

        def read_feed(auth, **query):
            return call(port, feed + "?" + urlencode({"project_id": project, **query}),
                        200, headers=auth, max_bytes=MAX_ARCHIVE_BYTES)

        def published():
            body, _ = read_feed(project_reader)
            completed = {event["request_id"] for event in map(json.loads, body.splitlines())
                         if event["type"] == "request.succeeded"}
            return completed == set(receipts)

        eventually(published, "event publication")
        advance_fixture_clock("UPDATE gateway_export_events "
                              "SET data = data || jsonb_build_object('fixture_padding', repeat('t', 5 * 1024 * 1024)) "
                              "WHERE request_id = :'request' AND event_type = 'request.succeeded';",
                              request=receipts[1])
        advance_fixture_clock("UPDATE gateway_export_events SET occurred_at = now() - interval '3 days' "
                              "WHERE project_id = :'project';", project=project)
        expected, expected_headers = read_feed(clients[0])
        assert {event["request_id"] for event in map(json.loads, expected.splitlines())} == {receipts[0]}
        assert receipts[1].encode() not in expected and b"Private fixture" not in expected
        expected_project, _ = read_feed(project_reader)
        first_page, first_headers = read_feed(clients[0], limit=1)
        after_first = first_headers["X-TokenCraft-Next-After"]
        second_page, _ = read_feed(clients[0], after=after_first)
        assert first_headers["X-TokenCraft-Has-More"] == "true"
        assert first_page + second_page == expected
        assert call(port, "/v1/exports", 200, method="POST",
                    body={**client_intent, "client_ref": "studio-first"}, headers=client_headers)[0] == empty
        assert call(port, f"/v1/exports/{empty['id']}/data", 200, headers=clients[0])[0] == b""
        print("PASS export receipt kept its original cutoff after new events were published")

        verify_snapshot_receipts(port, {"account_id": account, "project_id": project, "client_ref": "studio-second"},
                                 project_reader, session, after_first, advance_fixture_clock)

        def archives():
            return call(port, archive_list, 200, headers=session)[0]["archives"]

        eventually(lambda: any(row["automatic"] and row["stored_at"] for row in archives()), "automatic seal")
        manifest, = archives()
        assert manifest["can_request_retrieval"]
        archive_id = manifest["id"]
        verify_archive_write_authority(port, peer, session, account, project, archive_id, bucket,
                                       advance_fixture_clock, hold)
        advance_fixture_clock("UPDATE gateway_archives SET stored_at = now() - interval '2 days' "
                              "WHERE id = :'archive';", archive=archive_id)
        eventually(lambda: any(row.get("retired_at") for row in archives()), "automatic retirement")
        assert read_feed(clients[0])[0] == expected
        assert read_feed(project_reader)[0] == expected_project
        archived_first, archived_headers = read_feed(clients[0], limit=1)
        assert archived_first == first_page
        for name in ("X-TokenCraft-Has-More", "X-TokenCraft-Next-After", "X-TokenCraft-Content-Sha256"):
            assert archived_headers[name] == first_headers[name]
        assert read_feed(clients[0], after=after_first)[0] == second_page
        print("PASS the automatic archive preserved the exact client feed after PostgreSQL retirement")
        verify_export_metadata_capacity(port, peer, account, project, session, project_reader, archive_id,
                                        advance_fixture_clock, hold)
        verify_archive_page_isolation(port, account, project, session, project_reader, bucket,
                                      archive_id, expected_project, advance_fixture_clock)

        archive = f"/v1/archives/{archive_id}"
        with bucket.lock:
            object_path, = (path for path in bucket.objects if archive_id in path)
            sealed_object = bucket.objects[object_path]
            bucket.objects[object_path] = sealed_object[:-1] + bytes([sealed_object[-1] ^ 1])
        try:
            response, headers = call(port, feed + f"?project_id={project}&limit=1", 500, headers=clients[0])
            assert response["error"]["code"] == "internal_error"
            assert "X-TokenCraft-Next-After" not in headers
        finally:
            with bucket.lock:
                bucket.objects[object_path] = sealed_object
        restore = archive + "/restore?" + scope + "&retrieve=true"
        bucket.cold.set()
        response, _ = call(port, feed + f"?project_id={project}", 409, headers=clients[0])
        assert response["error"]["code"] == "archive_retrieval_required" and archive_id not in json.dumps(response)
        call(port, archive, 404, headers=clients[0])
        call(port, restore, 403, method="POST", body={}, headers=project_reader)
        assert bucket.restore_requests == []

        bucket.hold_verification.set()
        call(port, archive + "/restore", 202, method="POST", headers=project_reader)
        assert bucket.verification_started.wait(8), "read-only archive verification did not start"
        verifying, _ = call(port, archive, 200, headers=project_reader)
        assert verifying["state"] == "restoring"
        for _ in range(2):
            call(port, restore, 202, method="POST", body={}, headers=session)
        bucket.hold_verification.clear()
        bucket.release_verification.set()
        eventually(lambda: len(bucket.restore_requests) == 1, "administrator's storage retrieval", timeout=12)
        eventually(lambda: call(port, archive, 200, headers=project_reader)[0]["restore_check_at"], "restore poll")
        bucket.cold.clear()
        advance_fixture_clock("UPDATE gateway_archives SET restore_check_at = now() WHERE id = :'archive';",
                              archive=archive_id)
        eventually(lambda: call(port, archive, 200, headers=project_reader)[0]["state"] == "available",
                   "verified cold restore")
        archive_data, archive_headers = call(port, archive + "/data", 200, headers=project_reader,
                                             max_bytes=MAX_ARCHIVE_BYTES)
        assert archive_headers["X-TokenCraft-Content-Sha256"] == sha256(archive_data).hexdigest()
        assert archive_data == expected_project
        assert {event["request_id"] for event in map(json.loads, archive_data.splitlines())} == set(receipts)
        call(port, archive + "/data", 404, headers=clients[0])
        recovered, headers = read_feed(clients[0])
        assert recovered == expected
        assert headers["X-TokenCraft-Content-Sha256"] == sha256(expected).hexdigest()
        cursor = headers["X-TokenCraft-Next-After"]
        assert cursor == expected_headers["X-TokenCraft-Next-After"]
        assert read_feed(clients[0], after=cursor)[0] == b""
        assert len(bucket.restore_requests) == 1
        assert connector.jobs == {identifier: 1 for identifier in receipts}
        print("PASS the administrator's retrieval superseded in-flight verification and the original cursor resumed")
        verify_export_delivery(port, account, project, session, project_reader, bucket, archive_id,
                               advance_fixture_clock, expected_project, expected)
        next_key = token_hex(32)
        read_keys = "TOKENCRAFT_DEMO_ARCHIVE_READ_KEYS"
        write_key = "TOKENCRAFT_DEMO_ARCHIVE_KEY"
        old_data = archive + "/data"
        rotated = {write_key: next_key, read_keys: settings[write_key]}

        def additional_reader(name, keys):
            api_port = loopback_port()
            stack.enter_context(service(name, [gateway], directory,
                                        {**settings, **keys, "API_GATEWAY_PORT": str(api_port)},
                                        lambda: ready(api_port)))
            return api_port

        preloaded = additional_reader("archive-api-preloaded", {read_keys: next_key})
        promoted = additional_reader("archive-api-promoted", rotated)
        historical, _ = call(promoted, old_data, 200, headers=project_reader, max_bytes=MAX_ARCHIVE_BYTES)
        assert historical == expected_project

        workers.close()
        workers.enter_context(service("archive-worker-promoted", [gateway], directory, {**worker, **rotated},
                                      lambda: ready(worker_port)))
        archive_scope = {"account_id": account, "project_id": project}
        snapshot, _ = call(port, "/v1/exports", 201, method="POST", headers=session,
                           body={**archive_scope, "client_ref": "studio-first"})
        queued, _ = call(port, "/v1/archives", 202, method="POST", headers=session,
                         body={**archive_scope, "export_id": snapshot["id"]})
        new_archive = f"/v1/archives/{queued['id']}"
        eventually(lambda: call(port, new_archive, 200, headers=clients[0])[0]["stored_at"],
                   "seal scoped history with the promoted key")
        call(port, new_archive + "/restore", 202, method="POST", headers=clients[0])
        eventually(lambda: call(port, new_archive, 200, headers=clients[0])[0]["state"] == "available",
                   "verify the new archive under the promoted worker")
        new_data = new_archive + "/data"
        for reader_port in (preloaded, promoted):
            body, headers = call(reader_port, new_data, 200, headers=clients[0])
            assert body == expected
            assert headers["X-TokenCraft-Content-Sha256"] == sha256(expected).hexdigest()
            call(reader_port, new_data, 404, headers=clients[1])
        call(port, new_data, 500, headers=clients[0])
        print("PASS staged archive rotation preserved retired history and scoped reads across both key assignments")
        for setting in (write_key, read_keys):
            invalid = {**settings, setting: b"fixture-secret-marker\xff", "API_GATEWAY_PORT": str(loopback_port())}
            rejected = subprocess.run([gateway], cwd=directory, env=invalid, stdin=subprocess.DEVNULL,
                                      capture_output=True, timeout=10)
            assert rejected.returncode != 0 and setting.encode() in rejected.stderr
            assert b"fixture-secret-marker" not in rejected.stdout + rejected.stderr
        print("PASS malformed archive keys failed startup without exposing the supplied bytes")
        new_request = verify_archive_download_capacity(
            port, old_data, project_reader, clients[0], project, archive_data, first_page,
        )
        last_archived_client_event = json.loads(expected.splitlines()[-1])["id"]
        verify_export_backpressure(port, directory, psql, pg_env, project, clients[0], last_archived_client_event)
        advance_fixture_clock("UPDATE gateway_export_events "
                              "SET data = data || jsonb_build_object('fixture_padding', repeat('h', 5 * 1024 * 1024)) "
                              "WHERE request_id = :'request' AND event_type = 'request.succeeded';",
                              request=new_request)
        verify_byte_paging(port, project, project_reader, expected_project)

        def retire_next_archive(request=None):
            seen = {row["id"] for row in archives()}
            advance_fixture_clock(
                "UPDATE gateway_export_events SET occurred_at = now() - interval '3 days' "
                "WHERE project_id = :'project' AND archive_id IS NULL "
                "AND (nullif(:'request', '') IS NULL OR request_id = :'request');",
                project=project, request=request or "",
            )

            def sealed():
                return [row["id"] for row in archives()
                        if row["id"] not in seen and row["automatic"] and row.get("stored_at")]

            eventually(sealed, "next contiguous archive seal")
            archive_id, = sealed()
            advance_fixture_clock("UPDATE gateway_archives SET stored_at = now() - interval '2 days' "
                                  "WHERE id = :'archive';", archive=archive_id)
            eventually(lambda: any(row["id"] == archive_id and row.get("retired_at") for row in archives()),
                       "next contiguous archive retirement")
            return archive_id

        second = retire_next_archive(new_request)
        third = retire_next_archive()
        verify_later_cold_archive(promoted, archive_scope, session, project_reader, bucket, expected_project, second, third)

        last_archived, _ = call(promoted, f"/v1/archives/{third}", 200, headers=project_reader)
        boundary = last_archived["last_event_id"]
        seen = {row["id"] for row in archives()}
        for client in clients:
            receipt, _ = call(port, "/v1/image", 202, method="POST",
                              headers={**client, "Idempotency-Key": token_hex(16)},
                              body={"model": "example_image", "task": "text_to_image",
                                    "prompt": "Seal byte boundary fixture", "count": 1, "aspect_ratio": "1:1"})
            wait_for_status(port, receipt, client, "succeeded", 18)
        snapshot, _ = call(promoted, "/v1/exports", 201, method="POST", headers=project_reader,
                           body={"project_id": project, "after": boundary})
        advance_fixture_clock("""
            UPDATE gateway_export_events
            SET occurred_at = now() - interval '3 days',
                data = CASE WHEN event_type = 'request.succeeded'
                        THEN data || jsonb_build_object('fixture_padding', repeat('b', 5 * 1024 * 1024))
                        ELSE data END
            WHERE project_id = :'project' AND archive_id IS NULL;
        """, project=project)
        snapshot_path = f"/v1/exports/{snapshot['id']}/data"
        head, first_headers = call(promoted, snapshot_path, 200, headers=project_reader, max_bytes=MAX_ARCHIVE_BYTES)
        follow = first_headers["X-TokenCraft-Next-After"]
        tail, last_headers = call(promoted, snapshot_path + "?" + urlencode({"after": follow}),
                                  200, headers=project_reader, max_bytes=MAX_ARCHIVE_BYTES)
        assert first_headers["X-TokenCraft-Has-More"] == "true" and last_headers["X-TokenCraft-Has-More"] == "false"
        assert all(5 * 1024 * 1024 < len(page) <= MAX_ARCHIVE_BYTES for page in (head, tail))

        def newly_stored():
            added = [row for row in archives() if row.get("automatic") and row["id"] not in seen]
            assert all(row["state"] != "archive_failed" for row in added), added
            return [row for row in added if row["stored_at"]]

        eventually(lambda: len(newly_stored()) == 2, "both byte-bounded automatic archives")
        auto = sorted(newly_stored(), key=lambda row: row["created_at"])
        for row, payload in zip(auto, (head, tail), strict=True):
            assert row["last_event_id"] == json.loads(payload.splitlines()[-1])["id"]
            assert row["content_sha256"] == sha256(payload).hexdigest()
            assert row["event_count"] == len(payload.splitlines()) and row["has_more"] is False
        ranges = advance_fixture_clock("""
            SELECT a.after_seq, a.through_seq, s.through_seq
            FROM gateway_archives a JOIN gateway_export_snapshots s
              ON (s.account_id, s.project_id, s.id) = (a.account_id, a.project_id, a.export_id)
            WHERE a.id IN (:'first', :'second') ORDER BY a.after_seq;
        """, first=auto[0]["id"], second=auto[1]["id"])
        (start, edge, first_snapshot), (next_start, end, last_snapshot) = (
            tuple(map(int, row.split("|"))) for row in ranges.splitlines()
        )
        assert edge == next_start == first_snapshot and end == last_snapshot
        assert [edge - start, end - next_start] == [row["event_count"] for row in auto]
        advance_fixture_clock("UPDATE gateway_archives SET stored_at = now() - interval '2 days' "
                              "WHERE id IN (:'first', :'second');", first=auto[0]["id"], second=auto[1]["id"])
        ids = {row["id"] for row in auto}
        eventually(lambda: {row["id"] for row in archives() if row.get("retired_at")} >= ids,
                   "both byte-bounded automatic archives retired")

        after = None
        for index, expected_page in enumerate((head, tail)):
            manual, _ = call(port, "/v1/archives", 202, method="POST", headers=session,
                             body={**archive_scope, "export_id": snapshot["id"], "after": after})
            path = f"/v1/archives/{manual['id']}"
            eventually(lambda: call(promoted, path, 200, headers=project_reader)[0]["stored_at"],
                       "byte-bounded manual archive")
            seal, _ = call(promoted, path, 200, headers=project_reader)
            assert seal["has_more"] is (index == 0)
            after = seal["last_event_id"]
            call(promoted, path + "/restore", 202, method="POST", headers=project_reader)
            eventually(lambda: call(promoted, path, 200, headers=project_reader)[0]["state"] == "available",
                       "verified manual archive restore")
            data, _ = call(promoted, path + "/data", 200, headers=project_reader, max_bytes=MAX_ARCHIVE_BYTES)
            assert data == expected_page
        assert after == last_headers["X-TokenCraft-Next-After"]
        print("PASS automatic archives retired contiguous byte-bounded ranges and manual seals resumed by event ID")
        verify_archive_worker_isolation(promoted, archive_scope, session, project_reader, clients[0],
                                        boundary, manual["id"], bucket, advance_fixture_clock)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-event-archives-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)


if __name__ == "__main__":
    main()
