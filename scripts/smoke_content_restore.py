"""Exercise scoped content retrieval through a stalled and unconfirmed bucket response."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, TimeoutError
from contextlib import contextmanager, ExitStack
from functools import partial
from dataclasses import dataclass, field
from hashlib import sha256
import hmac
import json
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory
from threading import Event
from time import sleep
from urllib.parse import urlencode, urlsplit

from postgres_tools import hold_database_locks, postgres_bin
import smoke_artifact_downloads as media
from smoke_cell_faults import BucketHandler, Connector, HeldBucket, PIXELS, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_workflow_contract import (
    HOST, ROOT, assert_private_response, call, command, loopback_port, provision, ready, rehearse, service, wait_for_run,
)


@dataclass
class DeletePause:
    entered: Event = field(default_factory=Event)
    release: Event = field(default_factory=Event)


class RestoreBucketHandler(BucketHandler):
    def before_create(self, path):
        if path != self.server.hold_put or self.server.hold_put_ack:
            return super().before_create(path)
        self.server.put_entered.set()
        return self.server.release_put.wait(30)

    def reply(self, status, data=b""):
        if self.command == "PUT" and self.headers.get("If-None-Match") == "*":
            if urlsplit(self.path).path == self.server.hold_put:
                if self.server.hold_put_ack:
                    self.server.put_entered.set()
                    self.server.release_put.wait(30)
                self.server.put_status = status
                self.server.put_finished.set()
        super().reply(status, data)

    def do_PUT(self):
        if self.headers.get("If-None-Match") == "*":
            super().do_PUT()
            return
        path = urlsplit(self.path).path
        authorization = self.headers.get("Authorization", "")
        algorithm, _, fields = authorization.partition(" ")
        if (algorithm != "AWS4-HMAC-SHA256" or not path.startswith("/fixture-bucket/tokencraft-content/")
                or self.headers.get("Content-Length") != "0"
                or self.headers.get("X-Amz-Content-Sha256") != sha256(b"").hexdigest()):
            self.reply(403)
            return
        signed = dict(field.strip().split("=", 1) for field in fields.split(","))
        date = self.headers["X-Amz-Date"]
        scope = date[:8] + "/us-east-1/s3/aws4_request"
        names = signed["SignedHeaders"]
        headers = "".join(f"{name}:{self.headers[name].strip()}\n" for name in names.split(";"))
        canonical = "\n".join(("PUT", path, "", headers, names, sha256(b"").hexdigest()))
        message = "\n".join((algorithm, date, scope, sha256(canonical.encode()).hexdigest()))
        key = ("AWS4" + self.server.secret).encode()
        for part in scope.split("/"):
            key = hmac.digest(key, part.encode(), "sha256")
        expected = hmac.new(key, message.encode(), "sha256").hexdigest()
        if signed["Credential"] != f"fixture-access/{scope}" or not hmac.compare_digest(expected, signed["Signature"]):
            self.reply(403)
            return
        with self.server.lock:
            self.server.objects[path] = b""
            self.server.cold.discard(path)
        self.reply(200)

    def do_GET(self):
        path = self.signed_path()
        if not path:
            self.reply(403)
            return
        with self.server.lock:
            data = self.server.objects.get(path)
            cold = path in self.server.cold
            hold = self.server.hold_get == path
            capacity_hold = path == self.server.hold_capacity_path
            if hold:
                self.server.hold_get = None
            if capacity_hold:
                self.server.capacity_reads += 1
        if hold:
            self.server.entered.set()
            self.server.release_get.wait(12)
            self.server.checked.set()
        if capacity_hold:
            self.server.release_capacity.wait(10)
        if cold:
            self.reply(403, b"<Error><Code>InvalidObjectState</Code></Error>")
        else:
            self.reply(404 if data is None else 200, data or b"")

    def do_POST(self):
        req = urlsplit(self.path)
        body = self.rfile.read(min(4096, int(self.headers.get("Content-Length", "0"))))
        if (req.query != "restore"
                or not self.headers.get("Authorization", "").startswith("AWS4-HMAC-SHA256 Credential=fixture-access/")
                or self.headers.get("X-Amz-Content-Sha256") != sha256(body).hexdigest()
                or b"<Days>1</Days>" not in body or b"<Tier>Standard</Tier>" not in body):
            self.reply(400)
            return
        with self.server.lock:
            self.server.posts[req.path] += 1
            held = self.server.hold_post == req.path
        if held:
            self.server.post_entered.set()
            try:
                self.server.release_post.wait(12)
                self.reply(202)
            finally:
                self.server.post_finished.set()
            return
        # Simulate accepted retrieval with a lost acknowledgement.
        self.reply(503)

    def do_HEAD(self):
        req = urlsplit(self.path)
        with self.server.lock:
            if (req.path not in self.server.objects
                    or not self.headers.get("Authorization", "").startswith("AWS4-HMAC-SHA256 Credential=fixture-access/")):
                self.reply(404)
                return
            self.server.heads[req.path] += 1
            restoring = self.server.posts[req.path] > 0
        self.send_response(200)
        if restoring:
            self.send_header("x-amz-restore", 'ongoing-request="true"')
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_DELETE(self):
        path = self.signed_path()
        if not path:
            self.reply(403)
            return
        with self.server.lock:
            queued = self.server.delete_pauses.get(path)
            pause = queued.pop(0) if queued else None
        if pause:
            pause.entered.set()
            pause.release.wait(12)
            self.reply(503)
            return
        super().do_DELETE()


def verify_read_capacity(port, auth, bucket, primary_id, primary_history, legacy_history, audio):
    prefix = f"/fixture-bucket/tokencraft-content/v1/{primary_id}"
    for suffix, method, name, attempts in (
        ("/retrieve", "POST", prefix + ".tch", 4),
        ("/artifacts/0", "GET", prefix + "-0.tcm", 2),
    ):
        bucket.release_capacity.clear()
        with bucket.lock:
            bucket.hold_capacity_path = name
            bucket.capacity_reads = 0
        with ThreadPoolExecutor(max_workers=attempts) as pool:
            requests = [pool.submit(call, port, primary_history + suffix, (200, 503),
                                    method=method, headers=auth, timeout=9) for _ in range(attempts)]
            try:
                eventually(lambda: bucket.capacity_reads + sum(request.done() for request in requests) == attempts,
                           "primary archive reads to reach capacity", timeout=5)
                manifest, _ = call(port, legacy_history + "/retrieve", 200, method="POST", headers=auth)
                assert manifest["phase"] == "archived"
                artifact, _ = call(port, legacy_history + "/artifacts/0", 200, headers=auth)
                assert artifact == audio
                assert bucket.capacity_reads == attempts - 1
            finally:
                with bucket.lock:
                    bucket.hold_capacity_path = None
                bucket.release_capacity.set()
            results = [request.result(timeout=5)[0] for request in requests]
            problems = [result["error"]["code"] for result in results if isinstance(result, dict) and "error" in result]
            if method == "GET":
                assert problems == ["artifact_download_capacity"]
                assert [result for result in results if isinstance(result, bytes)] == [audio]
            else:
                assert problems == ["service_unavailable"]
                assert sum(result.get("phase") == "archived" for result in results) == attempts - 1
    assert call(port, primary_history + "/artifacts/0", 200, headers=auth)[0] == audio
    print("PASS a stalled bucket left capacity for the filesystem archive's manifest and artifact")


@contextmanager
def hold_content_reads(port, bucket, headers, expected, reads):
    bucket.release_get.clear()
    with ThreadPoolExecutor(max_workers=len(reads)) as requests:
        pending = []
        try:
            for path, method, object_path in reads:
                bucket.entered.clear()
                with bucket.lock:
                    bucket.hold_get = object_path
                pending.append(requests.submit(call, port, path, expected, method=method, headers=headers, timeout=9))
                assert bucket.entered.wait(4), "the content request did not reach storage"
            yield pending
        finally:
            bucket.release_get.set()


def assert_private_denials(pending, code):
    for request in pending:
        body, headers = request.result(timeout=5)
        assert body["error"]["code"] == code
        assert "no-store" in headers["Cache-Control"]


def deny_reads_after_organization_removal(port, bucket, headers, reads, query, account):
    try:
        with hold_content_reads(port, bucket, headers, 401, reads) as pending:
            query(account, "UPDATE accounts SET deleted_at = clock_timestamp() WHERE id = :'request';")
        assert_private_denials(pending, "unauthorized")
    finally:
        query(account, "UPDATE accounts SET deleted_at = NULL WHERE id = :'request';")


def warm_object(bucket, request):
    with bucket.lock:
        path, = (path for path in bucket.objects
                 if path.startswith("/fixture-bucket/tokencraft-artifacts/v1/") and f"/{request}-" in path)
    return path


def verify_workflow_downloads(port, session, account, project, bucket, query, stop_worker):
    base = f"/v1/projects/{project}"
    scope = "?" + urlencode({"account_id": account})
    draft, _ = call(port, base + "/workflows" + scope, 201, method="POST", headers=session, body={
        "schema": 1, "title": "Workflow output fixture", "max_usd_nanos": 0, "inputs": {},
        "nodes": [{"id": "image", "title": "Generate image", "kind": "image", "model": "example_image",
                   "max_usd_nanos": 0, "settings": {"prompt": {"source": "fixed", "value": "Synthetic image"},
                                                   "aspect_ratio": {"source": "fixed", "value": "1:1"}}}],
        "outputs": {"image": "image"},
    })
    management = base + f"/workflows/{draft['id']}"
    trial, _ = call(port, management + "/test-runs" + scope, 202, method="POST",
                    headers={**session, "Idempotency-Key": token_hex(16)},
                    body={"revision": draft["revision"], "inputs": {}})
    wait_for_run(port, trial, session)
    call(port, management + "/versions" + scope, 200, method="POST", headers=session,
         body={"revision": draft["revision"], "active_version": None})
    original, _ = call(port, management + "/apps" + scope, 201, method="POST", headers=session, body={
        "name": "Output fixture", "days": 1, "scopes": ["runs:submit", "runs:read", "outputs:read"],
    })
    app = {"Authorization": "Bearer " + original["secret"]}
    runs = base + f"/workflow-endpoints/{draft['id']}/runs"
    receipt, _ = call(port, runs, 202, method="POST",
                      headers={**app, "Idempotency-Key": token_hex(16)}, body={"inputs": {}})
    state, status_headers = wait_for_run(port, receipt, app)
    step, = state["steps"]
    output_url = state["outputs"]["image"]["download_url"]
    source = warm_object(bucket, step["request"])
    reads = ((output_url, "GET", source),)
    rotated, _ = call(port, management + f"/apps/{original['app_id']}/keys" + scope, 201,
                      method="POST", headers=session, body={"days": 1})
    new_key = {"Authorization": "Bearer " + rotated["secret"]}
    with hold_content_reads(port, bucket, app, 401, reads) as pending:
        call(port, management + f"/keys/{original['key_id']}" + scope, 204, method="DELETE", headers=session)
    assert_private_denials(pending, "unauthorized")
    assert call(port, output_url + scope, 200, headers=session)[0] == PIXELS
    assert call(port, output_url, 200, headers=new_key)[0] == PIXELS
    deny_reads_after_organization_removal(port, bucket, new_key, reads, query, account)
    assert call(port, output_url, 200, headers=new_key)[0] == PIXELS

    live, _ = call(port, runs, 202, method="POST",
                   headers={**new_key, "Idempotency-Key": token_hex(16)}, body={"inputs": {}})
    current, _ = wait_for_run(port, live, new_key)
    child, = current["steps"]
    live_url = current["outputs"]["image"]["download_url"]
    live_read = (live_url + scope, "GET", warm_object(bucket, child["request"]))

    stop_worker()
    with hold_content_reads(port, bucket, new_key, 404, reads) as pending:
        query(receipt["id"], "UPDATE workflow_runs SET updated_at = now() - interval '8 days' WHERE id = :'request';")
        assert query(receipt["id"], "SELECT content IS NOT NULL FROM workflow_runs WHERE id = :'request';") == "t"
    assert_private_denials(pending, "not_found")
    expired, _ = call(port, receipt["status_url"], 200,
                      headers={**new_key, "If-None-Match": status_headers["ETag"]})
    assert expired["status"] == "succeeded" and "outputs" not in expired
    with bucket.lock:
        assert source in bucket.objects
    print("PASS pending workflow output reads respected key revocation and the run retention deadline")
    return live_read, new_key


def verify(gateway, directory, settings, session, account, project, baseline=None):
    media.DURATION = 1
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    with ExitStack() as stack:
        bucket = HeldBucket()
        bucket.RequestHandlerClass = RestoreBucketHandler
        bucket.cold, bucket.posts, bucket.heads = set(), Counter(), Counter()
        bucket.hold_get = None
        bucket.hold_put, bucket.hold_put_ack = None, False
        bucket.put_entered, bucket.release_put, bucket.put_finished = Event(), Event(), Event()
        bucket.put_status = None
        bucket.entered, bucket.release_get, bucket.checked = Event(), Event(), Event()
        bucket.hold_post = None
        bucket.post_entered, bucket.release_post, bucket.post_finished = Event(), Event(), Event()
        bucket.delete_pauses = {}
        bucket.hold_capacity_path, bucket.capacity_reads, bucket.release_capacity = None, 0, Event()
        stack.enter_context(serve(bucket))
        connector = Connector()
        connector.RequestHandlerClass = media.AudioConnectorHandler
        connector.audio = media.make_audio()
        stack.enter_context(serve(connector))
        image = stack.enter_context(serve(Connector()))
        bindings = directory / "restore-bindings.json"
        bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "audio", "revision": "restore-fixture",
            "origin": f"http://{HOST}:{connector.server_port}/", "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_AUDIO",
        }, {
            "name": "example", "revision": "restore-fixture",
            "origin": f"http://{HOST}:{image.server_port}/", "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_IMAGE",
        }]}))
        catalog = directory / "restore-catalog.json"
        image_offer, = json.loads((ROOT / "examples/connector/catalog.json").read_bytes())["offers"]
        catalog.write_text(json.dumps({"version": 1, "offers": [image_offer, {
            "id": "fixture_audio", "provider": "self_hosted", "model": "fixture_audio",
            "adapter": "connector_queue", "upstream_model": "fixture-audio", "local_binding": "audio",
            "pricing": {"kind": "audio", "usd_nanos_per_second": 0, "durations_seconds": [1], "format": "wav"},
        }]}))
        legacy = directory / "legacy-content"
        legacy.mkdir(mode=0o700)
        settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog), TOKENCRAFT_CONNECTORS=str(bindings),
                        TOKENCRAFT_CONNECTOR_TOKEN_AUDIO=connector.token,
                        TOKENCRAFT_CONNECTOR_TOKEN_IMAGE=image.token,
                        TOKENCRAFT_CONTENT_ARCHIVE_DIR=str(legacy),
                        TOKENCRAFT_CONTENT_ARCHIVE_S3_ENDPOINT=f"http://{HOST}:{bucket.server_port}",
                        TOKENCRAFT_CONTENT_ARCHIVE_S3_BUCKET="fixture-bucket",
                        TOKENCRAFT_CONTENT_ARCHIVE_S3_REGION="us-east-1",
                        TOKENCRAFT_CONTENT_ARCHIVE_S3_ACCESS_KEY="fixture-access",
                        TOKENCRAFT_CONTENT_ARCHIVE_S3_SECRET_KEY=bucket.secret,
                        TOKENCRAFT_CONTENT_ARCHIVE_S3_AUTO_RESTORE="1")
        settings.update({
            f"TOKENCRAFT_ARTIFACT_S3_{part}": settings[f"TOKENCRAFT_CONTENT_ARCHIVE_S3_{part}"]
            for part in ("ENDPOINT", "BUCKET", "REGION", "ACCESS_KEY", "SECRET_KEY")
        })
        settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
        stack.enter_context(service("restore-api", [gateway], directory, settings, lambda: ready(port)))
        worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        archive_worker = stack.enter_context(
            service("restore-worker", [gateway], directory, worker, lambda: ready(worker_port)))
        db = urlsplit(settings["DATABASE_URL"])
        db_env = dict(PATH=settings["PATH"], PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
                      PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"))
        psql = postgres_bin() / "psql"
        scope = "?" + urlencode({"account_id": account, "project_id": project})
        admin_scope = "?" + urlencode({"account_id": account})

        def query(request, sql, **values):
            statement = directory / "restore-fixture.sql"
            statement.write_text(sql + "\n")
            variables = [part for key, value in values.items() for part in ("-v", f"{key}={value}")]
            return command(psql, "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", f"request={request}",
                           *variables, "-f", statement, cwd=directory, env=db_env)

        def auth_for(client, browser=session, organization=account, selected_project=project):
            path = f"/v1/projects/{selected_project}/service-principals?account_id={organization}"
            row, _ = call(port, path, 201, method="POST", headers=browser, body={
                "name": client, "client_ref": client, "scopes": ["requests:submit", "requests:read"],
            })
            return {"Authorization": "Bearer " + row["token"]}

        auth = auth_for("client-a")
        sibling = auth_for("client-b")

        def submit_audio(bearer=auth):
            receipt, _ = call(port, "/v1/audio", 202, method="POST",
                              headers={**bearer, "Idempotency-Key": token_hex(16)},
                              body={"task": "text_to_music", "model": "fixture_audio",
                                    "prompt": "Restore test audio", "duration_seconds": 1})
            wait_for_status(port, receipt, bearer, "succeeded", 18)
            rid = receipt["id"]
            return rid, f"/v1/requests/{rid}/content"

        def make_due(rid, target=""):
            query(rid, "UPDATE gateway_content_history SET archive_at = clock_timestamp() - interval '1 second', "
                       "target = coalesce(nullif(:'target', ''), target) WHERE request_id = :'request';", target=target)

        def archived_request():
            rid, base = submit_audio()
            make_due(rid)
            eventually(lambda: call(port, base, 200, headers=auth)[0]["phase"] == "archived",
                       "the archive is sealed", timeout=16)
            manifest = f"/fixture-bucket/tokencraft-content/v1/{rid}.tch"
            artifact = f"/fixture-bucket/tokencraft-content/v1/{rid}-0.tcm"
            with bucket.lock:
                assert all(path in bucket.objects for path in (manifest, artifact))
                bucket.cold.update((manifest, artifact))
            return rid, base, (manifest, artifact)

        def check_late_upload(action, old_port=None, hold_ack=False):
            rid, history = submit_audio()
            prefix = f"/fixture-bucket/tokencraft-content/v1/{rid}"
            object_path = prefix + ("-0.tcm" if action == "remove" else ".tch")
            control = submit_audio()[0] if old_port is not None else None
            bucket.hold_put, bucket.hold_put_ack = object_path, hold_ack
            for event in (bucket.put_entered, bucket.release_put, bucket.put_finished):
                event.clear()
            make_due(rid)
            try:
                assert bucket.put_entered.wait(8), "the bucket did not receive an archive upload"
                assert query(rid, """
                    SELECT archive_uploads FROM gateway_content_history WHERE request_id = :'request';
                """) == ("2" if action == "remove" else "1")
                if control:
                    # The bucket can finish the queued write even when its sender dies.
                    archive_worker.kill()
                    assert archive_worker.wait(timeout=5) < 0
                    old_worker_port = loopback_port()
                    stack.enter_context(service("archive-old-worker", [baseline], directory,
                        dict(worker, API_GATEWAY_PORT=str(old_worker_port)), lambda: ready(old_worker_port)))
                if action == "remove":
                    removal = f"/v1/projects/{project}/requests/{rid}/content" + admin_scope
                    call(old_port or port, removal, 200, method="DELETE", headers=session, timeout=2.5)
                else:
                    query(rid, """
                        UPDATE gateway_content_history
                        SET expires_at = clock_timestamp() - interval '1 second'
                        WHERE request_id = :'request';
                    """)
                phase = "removed" if action == "remove" else "expired"
                body, headers = call(port, history, 200, headers=auth, timeout=2.5)
                assert body["phase"] == phase and {"input", "result"}.isdisjoint(body)
                assert_private_response(headers)
                assert_private_response(call(port, history + "/artifacts/0", 404, headers=auth)[1])
                if control:
                    # Prove the old worker still purges ordinary rows on the migrated DB.
                    control_removal = f"/v1/projects/{project}/requests/{control}/content" + admin_scope
                    call(old_port, control_removal, 200, method="DELETE", headers=session)
                    eventually(lambda: query(control, """
                        SELECT purged_at IS NOT NULL FROM gateway_content_history WHERE request_id = :'request';
                    """) == "t", "the previous worker to purge an ordinary removal", timeout=6)
                    assert query(rid, """
                        SELECT retry_at = 'infinity'::timestamptz AND purged_at IS NULL
                        FROM gateway_content_history WHERE request_id = :'request';
                    """) == "t"
                    stack.enter_context(service("archive-new-worker", [gateway], directory,
                        worker, lambda: ready(worker_port)))
                eventually(lambda: query(rid, """
                    SELECT purged_at IS NOT NULL AND digest IS NULL AND input IS NULL
                    FROM gateway_content_history WHERE request_id = :'request';
                """) == "t", "the physical purge to finish before the upload returns", timeout=8)
                with bucket.lock:
                    assert bucket.objects[object_path] == b""
                assert not bucket.put_finished.is_set()
            finally:
                bucket.release_put.set()
            status = 200 if hold_ack else 412
            assert bucket.put_finished.wait(4) and bucket.put_status == status
            bucket.hold_put, bucket.hold_put_ack = None, False
            with bucket.lock:
                assert bucket.objects[object_path] == b""
                assert all(path == object_path or not path.startswith(prefix) for path in bucket.objects)
            assert call(port, history, 200, headers=auth)[0]["phase"] == phase

        if baseline:
            old_port = loopback_port()
            stack.enter_context(service("archive-old-api", [baseline], directory,
                dict(settings, API_GATEWAY_PORT=str(old_port), APP_BASE_URL=f"http://localhost:{old_port}"),
                lambda: ready(old_port)))
            check_late_upload("remove", old_port)
            print("PASS previous API hid content, previous worker respected the fence, and its replacement blocked the late upload")
            return

        check_late_upload("remove")
        check_late_upload("expire")
        check_late_upload("remove", hold_ack=True)
        print("PASS removal and expiry hid content, blocked late writes, and erased bytes from a write with a delayed acknowledgement")

        pending, pending_history = submit_audio()
        prefix = f"/fixture-bucket/tokencraft-content/v1/{pending}"
        object_path, manifest = prefix + "-0.tcm", prefix + ".tch"
        delete_pause = DeletePause()
        with bucket.lock:
            bucket.delete_pauses[manifest] = [delete_pause]
        bucket.hold_put = object_path
        for event in (bucket.put_entered, bucket.release_put, bucket.put_finished):
            event.clear()
        make_due(pending)
        try:
            assert bucket.put_entered.wait(8), "the bucket did not receive the late upload"
            removal = f"/v1/projects/{project}/requests/{pending}/content" + admin_scope
            call(port, removal, 200, method="DELETE", headers=session, timeout=2.5)
            assert delete_pause.entered.wait(8), "the manifest delete did not start"
            assert call(port, pending_history, 200, headers=auth)[0]["phase"] == "removed"
            bucket.release_put.set()
            assert bucket.put_finished.wait(4)
            assert bucket.put_status == 412, "an unrelated stalled delete allowed the pending upload to store bytes"
            with bucket.lock:
                assert bucket.objects[object_path] == b""
        finally:
            delete_pause.release.set()
            bucket.release_put.set()
        bucket.hold_put = None
        eventually(lambda: query(pending, """
            SELECT fenced_purge_at BETWEEN clock_timestamp() + interval '30 seconds'
                AND clock_timestamp() + interval '90 seconds' AND purged_at IS NULL
            FROM gateway_content_history WHERE request_id = :'request';
        """) == "t", "the failed manifest delete to preserve a purge retry", timeout=5)
        query(pending, """
            UPDATE gateway_content_history SET fenced_purge_at = clock_timestamp() - interval '1 second'
            WHERE request_id = :'request';
        """)
        eventually(lambda: query(pending, """
            SELECT purged_at IS NOT NULL AND digest IS NULL
            FROM gateway_content_history WHERE request_id = :'request';
        """) == "t", "a retry to complete the physical purge", timeout=6)
        print("PASS a failed manifest delete preserved cleanup retries and could not delay the late-upload marker")

        removed, history, removed_paths = archived_request()
        peer = loopback_port()
        stack.enter_context(service("restore-peer", [gateway], directory,
            dict(settings, API_GATEWAY_PORT=str(peer), APP_BASE_URL=f"http://localhost:{peer}"), lambda: ready(peer)))

        def waiting_content_reads():
            return int(query(removed, """
                SELECT count(*) FROM pg_stat_activity a JOIN pg_locks l ON l.pid = a.pid
                WHERE l.relation = 'gateway_content_history'::regclass AND NOT l.granted
                  AND (a.query LIKE 'WITH scoped AS (%' OR a.query LIKE 'SELECT a.content_type, a.byte_length%');
            """))

        db_lock = (psql, "-XqAtw", "-v", "ON_ERROR_STOP=1")
        held_history = "LOCK TABLE gateway_content_history IN ACCESS EXCLUSIVE MODE;"
        metadata = history + "?metadata_only=true"
        initial = [(metadata, "GET"), (history + "/artifacts/0", "GET")]
        more = [(history, "GET"), (history + "/retrieve", "POST"), *initial] * 2
        with ThreadPoolExecutor(max_workers=10) as clients:
            with hold_database_locks(db_lock, directory, db_env, held_history):
                pending = [clients.submit(call, port, path, 503, method=method, headers=auth, timeout=4)
                           for path, method in initial]
                eventually(lambda: waiting_content_reads() == 2, "both content database reads to reach PostgreSQL", timeout=1.6)
                pending.extend(clients.submit(call, port, path, 503, method=method, headers=auth, timeout=4)
                               for path, method in more)
                peak = waiting_content_reads()
                for _ in range(5):
                    sleep(0.04)
                    peak = max(peak, waiting_content_reads())
                assert peak == 2, f"{peak} retained content reads waited on PostgreSQL"
                call(port, "/v1/projects" + admin_scope, 200, headers=session, timeout=2)
                for request in pending:
                    denied, headers = request.result(timeout=4)
                    assert denied["error"]["code"] == "content_read_busy"
                    assert headers.get_all("Retry-After") == ["2"]
                    assert_private_response(headers)
        assert call(port, metadata, 200, headers=auth)[0]["phase"] == "archived"
        print("PASS retained history and artifact lookups shared two database slots and recovered after contention")

        pending_key, _ = call(port, f"/v1/projects/{project}/service-principals" + admin_scope, 201,
                              method="POST", headers=session, body={"name": "Waiting history reader",
                                                                   "scopes": ["requests:read"]})
        pending_auth = {"Authorization": "Bearer " + pending_key["token"]}
        with ThreadPoolExecutor(max_workers=1) as clients:
            with hold_database_locks(db_lock, directory, db_env, held_history):
                pending = clients.submit(call, port, metadata, 401, headers=pending_auth, timeout=4)
                eventually(lambda: waiting_content_reads() == 1, "the revoked metadata reader to reach PostgreSQL", timeout=1.6)
                call(peer, f"/v1/projects/{project}/keys/{pending_key['id']}" + admin_scope, 204,
                     method="DELETE", headers=session, timeout=2)
            assert_private_denials([pending], "unauthorized")
        print("PASS a history metadata read withheld the response after its waiting key was revoked")

        credentials = {"email": f"storage-fixture-{token_hex(8)}@example.test", "password": token_hex(24)}
        admin, _, _ = provision(port, **credentials)
        invitation, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=session,
                             body={"email": credentials["email"], "role": "admin"})
        call(port, f"/v1/invitations/{invitation['invitation_id']}/accept", 200, method="POST", headers=admin,
             body={"invitation": invitation["code"]})
        identity, _ = call(port, "/v1/auth/me", 200, headers=admin)

        def retained_state():
            return query(removed, """
                SELECT (SELECT content_removed_at FROM gateway_requests WHERE id = :'request'),
                  (SELECT purge_requested_at FROM gateway_content_history WHERE request_id = :'request'),
                  (SELECT count(*) FROM gateway_content_restores WHERE request_id = :'request'),
                  (SELECT count(*) FROM gateway_artifacts WHERE request_id = :'request'),
                  (SELECT count(*) FROM account_audit_logs WHERE target_id = :'request'),
                  (SELECT count(*) FROM gateway_export_events
                   WHERE request_id = :'request' AND event_type = 'request.content_removed');
            """)

        def deny_waiting_write(method, path, expected, admin, marker, change, body=None):
            baseline = retained_state()
            lock = (psql, "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", f"request={removed}")
            with ThreadPoolExecutor(max_workers=1) as clients:
                with hold_database_locks(lock, directory, db_env, r"""
                    SELECT id FROM gateway_requests WHERE id = :'request' FOR UPDATE
                    \gset
                """):
                    pending = clients.submit(call, port, path, expected, method=method, headers=admin, body=body)
                    eventually(lambda: query(removed, """
                        SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                          AND query LIKE '%' || :'marker' || '%');
                        """, marker=marker) == "t", "the content mutation to reach its row lock", timeout=5)
                    change()
                denied, headers = pending.result(timeout=8)
            assert denied["error"]["code"] == ("unauthorized" if expected == 401 else "not_found")
            assert_private_response(headers)
            assert retained_state() == baseline
            with bucket.lock:
                assert all(path in bucket.objects and bucket.posts[path] == 0 for path in removed_paths)

        deletion = f"/v1/projects/{project}/requests/{removed}/content" + admin_scope
        restoration = history + "/restore" + scope
        healthy, healthy_account, healthy_project = provision(port)
        healthy_id, _ = submit_audio(auth_for("healthy", healthy, healthy_account, healthy_project))
        healthy_removal = f"/v1/projects/{healthy_project}/requests/{healthy_id}/content?account_id={healthy_account}"
        busy_snapshot = retained_state()

        def waiting_writes():
            return int(query(removed, """
                SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                  AND (query LIKE 'SELECT content_removed_at, (adapter%'
                    OR query LIKE 'SELECT c.target FROM gateway_content_history%');
            """))

        lock = (psql, "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", f"request={removed}")
        with ThreadPoolExecutor(max_workers=8) as clients:
            with hold_database_locks(lock, directory, db_env, r"""
                SELECT id FROM gateway_requests WHERE id = :'request' FOR UPDATE
                \gset
            """):
                pending = [clients.submit(call, port, deletion, 503, method="DELETE", headers=session, timeout=6)]
                eventually(lambda: waiting_writes() == 1, "the first content write to wait on its request", timeout=3)
                operations = [(deletion, "DELETE", None), (restoration, "POST", {})] * 3
                pending.extend(clients.submit(call, port, path, 503, method=method,
                                              headers=session, body=body, timeout=6)
                               for path, method, body in operations)
                peak = waiting_writes()
                for _ in range(5):
                    sleep(0.075)
                    peak = max(peak, waiting_writes())
                assert peak == 1, f"{peak} content mutations from one organization waited on the request"
                call(port, "/v1/projects" + admin_scope, 200, headers=session, timeout=2)
                call(port, healthy_removal, 200, method="DELETE", headers=healthy, timeout=2)
                assert not pending[0].done()
                for future in pending:
                    error, headers = future.result(timeout=6)
                    assert error["error"]["code"] == "content_mutation_busy"
                    assert headers.get_all("Retry-After") == ["2"]
                    assert_private_response(headers)
        assert retained_state() == busy_snapshot
        assert call(port, history, 200, headers=auth)[0]["phase"] == "archived"
        print("PASS busy removals and restores shared one slot per organization and preserved the original content")

        deny_waiting_write("DELETE", deletion, 401, admin, "SELECT content_removed_at, (adapter",
                           lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=admin))
        _, login = call(peer, "/v1/auth/login", 200, method="POST", body=credentials)
        admin = {"Cookie": login["Set-Cookie"].split(";", 1)[0]}
        deny_waiting_write("POST", restoration, 404, admin, "SELECT c.target FROM gateway_content_history",
                           lambda: call(peer, f"/v1/accounts/{account}/members/{identity['user']['id']}", 200,
                                        method="DELETE", headers=session), body={})
        print("PASS content deletion and restore rechecked the administrator after waiting and preserved archived bytes")

        bucket.hold_get = removed_paths[0]
        call(port, history + "/restore" + scope, 202, method="POST", headers=session, body={})
        assert bucket.entered.wait(8), "restore worker did not request the manifest"
        with ThreadPoolExecutor(max_workers=1) as requests:
            remove = requests.submit(call, port, f"/v1/projects/{project}/requests/{removed}/content" + admin_scope,
                                     200, method="DELETE", headers=session)
            try:
                remove.result(timeout=2.5)
            except TimeoutError as error:
                raise AssertionError("Request removal waited on the stalled archive GET") from error
            finally:
                bucket.release_get.set()
        assert bucket.checked.wait(4)
        assert call(port, history, 200, headers=auth)[0]["phase"] == "removed"
        call(port, history + "/artifacts/0", 404, headers=auth)
        assert query(removed, "SELECT count(*) FROM gateway_content_restores WHERE request_id = :'request';") == "0"
        print("PASS request removal committed while the archive read remained stalled")

        dispatching, dispatch_history, dispatch_paths = archived_request()
        bucket.hold_post = dispatch_paths[0]
        try:
            call(port, dispatch_history + "/restore" + scope, 202, method="POST", headers=session, body={})
            assert bucket.post_entered.wait(8), "the storage restore did not reach its POST"
            deadline_query = "SELECT retry_at FROM gateway_content_history WHERE request_id = :'request';"
            dispatch_deadline = query(dispatching, deadline_query)
            removal = f"/v1/projects/{project}/requests/{dispatching}/content" + admin_scope
            removed_content, _ = call(peer, removal, 200, method="DELETE", headers=session, timeout=2.5)
            assert call(port, removal, 200, method="DELETE", headers=session)[0] == removed_content
            assert call(port, dispatch_history, 200, headers=auth)[0]["phase"] == "removed"
            call(port, dispatch_history + "/artifacts/0", 404, headers=auth)
            call(port, dispatch_history + "/restore" + scope, 404, method="POST", headers=session, body={})
            assert dispatch_deadline and query(dispatching, deadline_query) == dispatch_deadline
            assert query(dispatching, "SELECT count(*) FROM gateway_content_restores WHERE request_id = :'request';") == "0"
            # Leave the worker one full purge tick with the fence still in effect.
            sleep(2.25)
            with bucket.lock:
                assert all(path in bucket.objects for path in dispatch_paths)
            assert not bucket.post_finished.is_set()
        finally:
            bucket.release_post.set()
        assert bucket.post_finished.wait(4)
        # Advance the persisted fence in this disposable test instead of waiting 30 seconds.
        query(dispatching, "UPDATE gateway_content_history SET retry_at = clock_timestamp() - interval '1 second' "
                           "WHERE request_id = :'request';")
        eventually(lambda: query(dispatching, """
            SELECT purged_at IS NOT NULL FROM gateway_content_history WHERE request_id = :'request';
        """) == "t", "the dispatch fence to allow physical purge", timeout=6)
        assert query(dispatching, "SELECT count(*) FROM gateway_content_restores WHERE request_id = :'request';") == "0"
        with bucket.lock:
            assert all(path not in bucket.objects for path in dispatch_paths)
            assert [bucket.posts[path] for path in dispatch_paths] == [1, 0]
        print("PASS removal hid content during a stalled restore POST and later purged both stored objects")

        purging, purge_history, purge_paths = archived_request()
        independent, independent_history = submit_audio()
        first_delete = DeletePause()
        replacement_delete = DeletePause()
        interrupted_delete = DeletePause()
        with bucket.lock:
            bucket.delete_pauses[purge_paths[0]] = [first_delete, replacement_delete, interrupted_delete]
        purge_url = f"/v1/projects/{project}/requests/{purging}/content" + admin_scope
        claim = "SELECT retry_at FROM gateway_content_history WHERE request_id = :'request';"
        expire_claim = ("UPDATE gateway_content_history SET retry_at = clock_timestamp() - interval '1 second' "
                        "WHERE request_id = :'request';")
        worker_log = directory / "restore-worker.log"
        deferred = "content archive removal deferred"
        previous_deferrals = worker_log.read_text().count(deferred)
        try:
            removed_content, _ = call(port, purge_url, 200, method="DELETE", headers=session)
            assert first_delete.entered.wait(8), "the purge did not reach its first object"
            replay, _ = call(peer, purge_url, 200, method="DELETE", headers=session, timeout=2)
            assert replay == removed_content
            assert query(purging, claim)
            assert call(port, purge_history, 200, headers=auth)[0]["phase"] == "removed"
            call(port, purge_history + "/artifacts/0", 404, headers=auth)
            make_due(independent)
            eventually(lambda: call(port, independent_history, 200, headers=auth)[0]["phase"] == "archived",
                       "an independent archive on the same target to seal during a purge", timeout=5)

            takeover_port = loopback_port()
            takeover = dict(worker, API_GATEWAY_PORT=str(takeover_port))
            with service("purge-takeover", [gateway], directory, takeover, lambda: ready(takeover_port)):
                # Advance the old lease in the disposable fixture instead of waiting two minutes.
                query(purging, expire_claim)
                assert replacement_delete.entered.wait(6), "the replacement did not reclaim the expired purge"
                replacement_claim = query(purging, claim)
                assert replacement_claim and query(
                    purging, "SELECT retry_at > clock_timestamp() FROM gateway_content_history WHERE request_id = :'request';",
                ) == "t"
                assert worker_log.read_text().count(deferred) == previous_deferrals
                first_delete.release.set()
                eventually(lambda: worker_log.read_text().count(deferred) > previous_deferrals,
                           "the old worker to finish its failed delete", timeout=4)
                assert query(purging, claim) == replacement_claim
                replacement_delete.release.set()
                eventually(lambda: query(
                    purging, "SELECT retry_at < :'claim'::timestamptz AND retry_at > clock_timestamp() "
                    "AND purged_at IS NULL FROM gateway_content_history WHERE request_id = :'request';",
                    claim=replacement_claim,
                ) == "t", "the current failed delete to schedule a retry", timeout=4)
                with bucket.lock:
                    assert all(path in bucket.objects for path in purge_paths)

            query(purging, expire_claim)
            assert interrupted_delete.entered.wait(6), "the next purge did not contact storage"
            interrupted_claim = query(purging, claim)
            assert interrupted_claim
            archive_worker.kill()
            assert archive_worker.wait(timeout=5) < 0
            interrupted_delete.release.set()
            archive_worker = stack.enter_context(
                service("restore-worker-restarted", [gateway], directory, worker, lambda: ready(worker_port)))
            assert query(purging, claim) == interrupted_claim
            query(purging, expire_claim)
            eventually(lambda: query(
                purging, "SELECT purged_at IS NOT NULL AND retry_at IS NULL "
                "FROM gateway_content_history WHERE request_id = :'request';",
            ) == "t", "the restarted worker to finish the interrupted purge", timeout=6)
        finally:
            first_delete.release.set()
            replacement_delete.release.set()
            interrupted_delete.release.set()
        with bucket.lock:
            assert all(path not in bucket.objects for path in purge_paths)
            assert bucket.delete_pauses.pop(purge_paths[0]) == []
        print("PASS stalled purge left removal and sealing responsive, ignored a stale worker, and recovered after restart")

        kept, history, kept_paths = archived_request()
        bucket.entered.clear()
        bucket.release_get.clear()
        bucket.checked.clear()
        bucket.hold_get = kept_paths[0]
        call(port, history + "/restore", 403, method="POST", headers=auth, body={})
        first, _ = call(port, history + "/restore" + scope, 202, method="POST", headers=session, body={})
        repeat, _ = call(port, history + "/restore" + scope, 202, method="POST", headers=session, body={})
        assert first["requested_at"] == repeat["requested_at"] and first["total_objects"] == 2
        call(port, history, 404, headers=sibling)
        assert bucket.entered.wait(8), "the original worker did not reach the manifest"
        due = "UPDATE gateway_content_restores SET check_at = clock_timestamp() - interval '1 second' "
        replacement_port = loopback_port()
        replacement = dict(worker, API_GATEWAY_PORT=str(replacement_port))
        reserved = "SELECT count(*) FROM gateway_content_restores WHERE request_id = :'request'"
        try:
            replacement_worker = stack.enter_context(service("replacement-worker", [gateway], directory, replacement,
                                                              lambda: ready(replacement_port)))
            eventually(lambda: bucket.posts[kept_paths[1]] == 1, "another slot progressed during the read", timeout=6)
            assert bucket.posts[kept_paths[0]] == 0, "two workers claimed the same object"
            # Advance the stalled manifest's lease in the fixture instead of waiting 45 seconds.
            query(kept, due + "WHERE request_id = :'request' AND slot = -1;")
            eventually(lambda: query(kept, reserved + " AND retrieval_submissions = 1;") == "2",
                       "the replacement reserved each object once", timeout=14)
            eventually(lambda: all(bucket.posts[path] == 1 for path in kept_paths),
                       "each restore POST arrived", timeout=6)
        finally:
            bucket.release_get.set()
        assert bucket.checked.wait(4)
        query(kept, due + "WHERE request_id = :'request';")
        eventually(lambda: query(kept, reserved + " AND retrieval_confirmed;") == "2",
                   "HEAD reconciled the two unconfirmed submissions", timeout=14)
        with bucket.lock:
            assert all(bucket.posts[path] == 1 and bucket.heads[path] == 1 for path in kept_paths)
            assert all(bucket.posts[path] == 0 for path in removed_paths)
            bucket.cold.difference_update(kept_paths)
        query(kept, due + "WHERE request_id = :'request';")
        eventually(lambda: call(port, history, 200, headers=auth)[0]["restore"]["state"] == "ready",
                   "both restored ciphertext checks passed", timeout=14)
        file, _ = call(port, history + "/artifacts/0", 200, headers=auth)
        assert file == connector.audio
        call(port, history + "/artifacts/0", 404, headers=sibling)
        print("PASS the replacement recovered the expired claim, reconciled both POSTs, and restored exact scoped media")

        failed, history, failed_paths = archived_request()
        manifest_path, artifact_path = failed_paths
        with bucket.lock:
            bucket.cold.remove(artifact_path)
            ciphertext = bucket.objects[artifact_path]
            bucket.objects[artifact_path] = ciphertext[:-1] + bytes([ciphertext[-1] ^ 1])
        bucket.entered.clear()
        bucket.release_get.clear()
        bucket.checked.clear()
        bucket.hold_get = manifest_path
        call(port, history + "/restore" + scope, 202, method="POST", headers=session, body={})
        try:
            assert bucket.entered.wait(8), "a worker did not reach the held manifest"
            eventually(lambda: query(failed, reserved + " AND state = 'failed';") == "2",
                       "a corrupt object to retire the pending object in the same restore", timeout=8)
            progress = call(port, history, 200, headers=auth)[0]["restore"]
            assert progress["state"] == "failed" and progress["ready_objects"] == 0
        finally:
            bucket.release_get.set()
        assert bucket.checked.wait(4)

        replacement_worker.terminate()
        replacement_worker.wait(timeout=8)
        waiting_seal, waiting_history = submit_audio()
        bucket.entered.clear()
        bucket.release_get.clear()
        bucket.checked.clear()
        bucket.hold_get = warm_object(bucket, waiting_seal)
        make_due(waiting_seal)
        try:
            assert bucket.entered.wait(8), "the seal should read the warm object"
            with hold_database_locks((*db_lock, "-v", f"request={waiting_seal}"), directory, db_env, r"""
                SELECT id FROM gateway_requests WHERE id = :'request' FOR UPDATE
                \gset
            """):
                bucket.release_get.set()
                eventually(lambda: query(waiting_seal, """
                    SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                      AND query LIKE 'SELECT id FROM gateway_requests WHERE id = $1 AND content_removed_at IS NULL FOR UPDATE');
                """) == "t", "the seal to wait for the request lock", timeout=4)
        finally:
            bucket.release_get.set()
        eventually(lambda: call(port, waiting_history, 200, headers=auth)[0]["phase"] == "archived",
                   "the seal to finish after a short request lock", timeout=8)
        print("PASS a short request lock delayed archive publication until release without deferring the claim")

        for phase in ("warm read", "archive verification"):
            sealing, sealing_history = submit_audio()
            next_id, next_history = submit_audio()
            prefix = f"/fixture-bucket/tokencraft-content/v1/{sealing}"
            sealed_paths = (prefix + ".tch", prefix + "-0.tcm")
            held = warm_object(bucket, sealing) if phase == "warm read" else sealed_paths[1]
            bucket.entered.clear()
            bucket.release_get.clear()
            bucket.checked.clear()
            bucket.hold_get = held
            make_due(sealing)
            try:
                assert bucket.entered.wait(8), f"the archive worker did not reach its {phase}"
                with bucket.lock:
                    assert (sealed_paths[1] in bucket.objects) == (phase == "archive verification")
                removal = f"/v1/projects/{project}/requests/{sealing}/content" + admin_scope
                call(peer, removal, 200, method="DELETE", headers=session, timeout=2.5)
                assert call(port, sealing_history, 200, headers=auth)[0]["phase"] == "removed"
                call(port, sealing_history + "/artifacts/0", 404, headers=auth)
                eventually(lambda: query(sealing, """
                    SELECT purged_at IS NOT NULL FROM gateway_content_history WHERE request_id = :'request';
                """) == "t", f"the purge to finish during the stalled {phase}", timeout=5)
                assert not bucket.checked.is_set()
                make_due(next_id)
            finally:
                bucket.release_get.set()
            assert bucket.checked.wait(4)
            eventually(lambda: call(port, next_history, 200, headers=auth)[0]["phase"] == "archived",
                       "the sealing worker to resume", timeout=8)
            with bucket.lock:
                assert all(path not in bucket.objects for path in sealed_paths)
            assert call(port, sealing_history, 200, headers=auth)[0]["phase"] == "removed"
        print("PASS stalled archive reads allowed removal and purge, and the old worker published nothing afterward")

        primary_id, primary_history = submit_audio()
        legacy_id, legacy_history = submit_audio()
        bucket.entered.clear()
        bucket.release_get.clear()
        bucket.checked.clear()
        bucket.hold_get = f"/fixture-bucket/tokencraft-content/v1/{primary_id}-0.tcm"
        make_due(primary_id)
        assert bucket.entered.wait(8), "the primary seal did not reach the storage read"
        try:
            make_due(legacy_id, sha256(bytes(legacy.resolve())).hexdigest())
            eventually(lambda: call(port, legacy_history, 200, headers=auth)[0]["phase"] == "archived",
                       "legacy archive while the primary storage read is held", timeout=5)
            file, _ = call(port, legacy_history + "/artifacts/0", 200, headers=auth)
            assert file == connector.audio
            files = (legacy / f"{legacy_id}.tch", legacy / f"{legacy_id}-0.tcm")
            assert all(path.is_file() for path in files)
            call(port, f"/v1/projects/{project}/requests/{legacy_id}/content" + admin_scope, 200,
                 method="DELETE", headers=session)
            eventually(lambda: not any(path.exists() for path in files) and query(
                legacy_id, "SELECT purged_at IS NOT NULL FROM gateway_content_history WHERE request_id = :'request';"
            ) == "t",
                       "legacy archive purge while the primary storage read is held", timeout=4)
            assert not bucket.checked.is_set()
        finally:
            bucket.release_get.set()
        eventually(lambda: call(port, primary_history, 200, headers=auth)[0]["phase"] == "archived",
                   "the primary seal finished after the storage read was released", timeout=8)
        file, _ = call(port, primary_history + "/artifacts/0", 200, headers=auth)
        assert file == connector.audio
        print("PASS the previous filesystem target archived and purged content while primary storage was stalled")

        legacy_id, legacy_history = submit_audio()
        make_due(legacy_id, sha256(bytes(legacy.resolve())).hexdigest())
        eventually(lambda: call(port, legacy_history, 200, headers=auth)[0]["phase"] == "archived",
                   "a filesystem archive for download capacity checks", timeout=8)
        verify_read_capacity(port, auth, bucket, primary_id, primary_history, legacy_history, connector.audio)

        warm_id, warm_history = submit_audio()
        result_path = f"/v1/requests/{warm_id}/result"
        model_result_path = f"/v1/model-requests/{warm_id}/result"
        warm_result, _ = call(port, result_path, 200, headers=auth)
        warm_url = warm_result["result"]["audio"]["url"]
        warm, _ = call(port, warm_history, 200, headers=auth)
        assert warm["phase"] == "available" and "input" in warm and warm["result"] == warm_result["result"]
        routes = f"/v1/requests/{kept}/content"
        read_key, _ = call(port, f"/v1/projects/{project}/service-principals" + admin_scope, 201,
                           method="POST", headers=session, body={
                               "name": "Short-lived archive reader", "client_ref": "client-a",
                               "scopes": ["requests:read"],
                           })
        reader = {"Authorization": "Bearer " + read_key["token"]}
        reads = (
            (routes + "/retrieve", "POST", kept_paths[0]),
            (routes + "/artifacts/0", "GET", kept_paths[1]),
            (warm_url, "GET", warm_object(bucket, warm_id)),
        )
        with hold_content_reads(port, bucket, reader, 401, reads) as pending:
            database_reads = (result_path, model_result_path, warm_history)
            with ThreadPoolExecutor(max_workers=len(database_reads)) as clients:
                with hold_database_locks((psql, "-XqAtw", "-v", "ON_ERROR_STOP=1"),
                                         directory, db_env, "LOCK TABLE gateway_provider_runs IN ACCESS EXCLUSIVE MODE;"):
                    database_pending = [clients.submit(call, port, path, 401, headers=reader, timeout=8)
                                        for path in database_reads]
                    eventually(lambda: query(warm_id, """
                        SELECT count(DISTINCT l.pid) = 3
                        FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
                        WHERE l.relation = 'gateway_provider_runs'::regclass AND NOT l.granted
                          AND l.mode = 'AccessShareLock'
                          AND (a.query LIKE 'SELECT p.response_payload AS %' OR a.query LIKE 'WITH scoped AS (%');
                    """) == "t", "native and warm reads to reach PostgreSQL", timeout=4)
                    call(port, f"/v1/projects/{project}/keys/{read_key['id']}" + admin_scope, 204,
                         method="DELETE", headers=session)
                assert_private_denials(database_pending, "unauthorized")
        assert_private_denials(pending, "unauthorized")
        deny_reads_after_organization_removal(port, bucket, auth, reads, query, account)
        for path in (result_path, model_result_path):
            assert call(port, path, 200, headers=auth)[0] == warm_result
            call(port, path, 404, headers=sibling)
        assert call(port, warm_history, 200, headers=auth)[0] == warm
        call(port, warm_history, 404, headers=sibling)
        assert call(port, warm_url, 200, headers=auth)[0] == connector.audio
        assert call(port, routes + "/artifacts/0", 200, headers=auth)[0] == connector.audio
        print("PASS pending native content reads denied revoked credentials and removed organizations")

        def stop_worker():
            archive_worker.terminate()
            assert archive_worker.wait(timeout=8) == 0

        workflow_read, workflow_key = verify_workflow_downloads(port, session, account, project, bucket, query, stop_worker)
        print("PASS a pending workflow-app download denied the removed organization")
        # Cleanup is stopped so expiry can be checked while ciphertext still exists.
        query(warm_id, """
            UPDATE gateway_content_history SET archive_at = clock_timestamp() - interval '1 second'
            WHERE request_id = :'request';
            UPDATE gateway_provider_runs SET result_expires_at = clock_timestamp() - interval '1 second'
            WHERE request_id = :'request';
        """)
        assert query(warm_id, "SELECT response_payload IS NOT NULL FROM gateway_provider_runs "
                              "WHERE request_id = :'request';") == "t"
        for path in (result_path, model_result_path):
            call(port, path, 404, headers=auth)
        phase, _ = call(port, warm_history, 200, headers=auth)
        assert phase["phase"] == "archiving" and {"input", "result"}.isdisjoint(phase)
        print("PASS warm expiry stopped native result and retained content delivery before ciphertext cleanup")

        object_prefix = f"/fixture-bucket/tokencraft-content/v1/{primary_id}"
        expiring = (
            (primary_history + "/artifacts/0", "GET", object_prefix + "-0.tcm"),
            (primary_history + "/retrieve", "POST", object_prefix + ".tch"),
        )
        with hold_content_reads(port, bucket, auth, 404, expiring) as pending:
            lock = (psql, "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", f"request={primary_id}")
            with ThreadPoolExecutor(max_workers=1) as clients:
                with hold_database_locks(lock, directory, db_env, r"""
                    SELECT id FROM gateway_requests WHERE id = :'request' FOR UPDATE
                    \gset
                """):
                    restore = clients.submit(call, port, primary_history + "/restore" + scope, 404,
                                             method="POST", headers=session, body={})
                    eventually(lambda: query(primary_id, """
                      SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                        AND query LIKE 'SELECT c.target FROM gateway_content_history%');
                      """) == "t", "the restore to reach its request lock", timeout=5)
                    query(primary_id, """
                        UPDATE gateway_content_history
                        SET archive_at = least(archive_at, now() - interval '2 seconds'),
                            expires_at = now() - interval '1 second'
                        WHERE request_id = :'request';
                    """)
                assert_private_response(restore.result(timeout=8)[1])
            assert query(primary_id, "SELECT count(*) FROM gateway_content_restores WHERE request_id = :'request';") == "0"
            expired, _ = call(port, primary_history, 200, headers=auth)
            assert expired["phase"] == "expired" and {"input", "result"}.isdisjoint(expired)
        assert_private_denials(pending, "not_found")
        with bucket.lock:
            assert all(object_prefix + suffix in bucket.objects for suffix in (".tch", "-0.tcm"))
        print("PASS in-flight archive reads and restore refused expired content while both objects still existed")
        with bucket.lock:
            assert all(bucket.posts[path] == 0 for path in failed_paths)
        assert query(failed, reserved + " AND state = 'failed' AND retrieval_submissions = 0;") == "2"
        print("PASS a corrupt archived object retired its held sibling without requesting either restore")

        session_read = ((routes + "/retrieve" + scope, "POST", kept_paths[0]), workflow_read)
        with hold_content_reads(port, bucket, session, 401, session_read) as pending:
            call(port, "/v1/auth/logout", 200, method="POST", headers=session)
        assert_private_denials(pending, "unauthorized")
        manifest, _ = call(port, routes + "/retrieve", 200, method="POST", headers=auth)
        assert manifest["phase"] == "archived"
        assert call(port, workflow_read[0], 200, headers=workflow_key)[0] == PIXELS
        print("PASS session logout took effect before pending archive and workflow reads returned")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--baseline-gateway", type=Path, help="Exercise the archive upload race through the prior API.")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-content-restore-") as folder:
        baseline = args.baseline_gateway.resolve(strict=True) if args.baseline_gateway else None
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(folder),
                 verification=partial(verify, baseline=baseline))


if __name__ == "__main__":
    main()
