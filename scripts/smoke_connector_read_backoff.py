"""Verify connector retry hints with a disposable database and a loopback connector."""

import argparse
from collections import defaultdict
from contextlib import ExitStack
from email.utils import formatdate
import json
from math import ceil
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory
from threading import Event
from time import monotonic, time
from urllib.parse import urlsplit

from postgres_tools import postgres_bin
from smoke_cell_faults import Connector, ConnectorHandler, PIXELS, eventually, serve
from smoke_connector_recovery import read_image, wait_for_status
from smoke_workflow_contract import HOST, ROOT, call, command, loopback_port, ready, rehearse, service


class BackoffConnector(ConnectorHandler):
    def do_POST(self):
        if self.path != "/v1/jobs" or not self.authorized():
            return self.reply(404, {})
        job = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        request = job["request_id"]
        assert self.headers["Idempotency-Key"] == request
        with self.server.lock:
            self.server.jobs[request] += 1
            self.server.requests[request] = job
        if job["input"]["prompt"] == "lookup":
            self.close_connection = True
            return
        return self.reply(200, {"version": 1, "request_id": request,
                                "outcome": {"status": "accepted", "handle": request}})

    def do_GET(self):
        pieces = self.path.strip("/").split("/")
        if not self.authorized() or pieces[:2] != ["v1", "jobs"]:
            return self.reply(404, {})
        if len(pieces) == 4 and pieces[2] == "by-request":
            operation, request = "lookup", pieces[3]
        elif len(pieces) == 3:
            operation, request = "status", pieces[2]
        elif len(pieces) == 5 and pieces[3:] == ["artifacts", "0"]:
            operation, request = "artifact", pieces[2]
        else:
            return self.reply(404, {})
        with self.server.lock:
            job = self.server.requests.get(request)
            if not job:
                return self.reply(404, {})
            prompt = job["input"]["prompt"]
            reads = self.server.reads[request, operation]
            reads.append(monotonic())
            ordinal = len(reads)
            late_charge = prompt == "late-charge"
        recheck = ordinal == 1 and prompt == f"recheck-{operation}"
        if recheck and not self.server.release_rechecks.wait(timeout=8):
            return self.reply(503, {})
        if recheck or (ordinal == 1 and prompt == operation) or (late_charge and operation == "status" and ordinal == 2):
            seconds = 12 if recheck else 14 if operation == "lookup" else 8
            now = time()
            when = ceil(now + seconds) if operation == "artifact" else now + seconds
            retry_at = monotonic() + when - now
            with self.server.lock:
                self.server.earliest[request, operation] = (ordinal, retry_at)
                if late_charge:
                    self.server.earliest[request, "artifact"] = (len(self.server.reads[request, "artifact"]), retry_at)
            self.send_response(503 if operation == "artifact" else 429)
            self.send_header("Retry-After", formatdate(when, usegmt=True) if operation == "artifact" else str(seconds))
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if operation == "lookup":
            return self.reply(200, {"version": 1, "request_id": request, "handle": request})
        if operation == "status":
            reply = {"version": 1, "status": "succeeded", "handle": request}
            if not late_charge or ordinal > 1:
                reply["provider_charge"] = {"unit": "credit", "quantity": "1.25"}
            return self.reply(200, reply)
        if late_charge and ordinal == 1:
            return self.reply(503, {})
        return self.reply(200, PIXELS, "image/png")


def verify(gateway, directory, settings, session, account, project):
    api, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    connector = Connector()
    connector.RequestHandlerClass = BackoffConnector
    connector.requests, connector.earliest, connector.reads = {}, {}, defaultdict(list)
    connector.release_rechecks = Event()
    bindings = directory / "read-backoff-bindings.json"
    bindings.write_text(json.dumps({"version": 1, "bindings": [{
        "name": "example", "revision": "read-backoff", "origin": f"http://{HOST}:{connector.server_port}/",
        "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE", "completion_webhooks": True,
    }]}))
    catalog = directory / "read-backoff-catalog.json"
    catalog_data = json.loads((ROOT / "examples/connector/catalog.json").read_text())
    offer = catalog_data["offers"][0]
    catalog_data["offers"].append({**offer, "id": "free_fixture_image", "model": "free_fixture_image",
                                   "pricing": {**offer["pricing"], "usd_nanos_per_image": 0}})
    catalog.write_text(json.dumps(catalog_data), encoding="utf-8")
    settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog),
                    TOKENCRAFT_CONNECTORS=str(bindings), TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=connector.token)
    settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
    worker = dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
    db = urlsplit(settings["DATABASE_URL"])
    pg_env = dict(PATH=settings["PATH"], PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
                  PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"))
    psql = (postgres_bin() / "psql", "-XAtqw", "-v", "ON_ERROR_STOP=1")
    sql = directory / "poll-deferred.sql"
    sql.write_text("SELECT EXISTS (SELECT 1 FROM gateway_provider_runs "
                   "WHERE request_id = :'request' AND accepted_at IS NOT NULL "
                   "AND lease_until IS NULL AND poll_after > clock_timestamp());\n")

    with ExitStack() as stack:
        stack.enter_context(serve(connector))
        stack.callback(connector.release_rechecks.set)
        stack.enter_context(service("read-backoff-api", [gateway], directory, settings, lambda: ready(api)))
        key, _ = call(api, f"/v1/projects/{project}/service-principals?account_id={account}", 201, method="POST",
                      headers=session, body={"name": "Read backoff",
                                             "scopes": ["requests:submit", "requests:read", "requests:cancel"]})
        auth = {"Authorization": "Bearer " + key["token"]}

        def submit(prompt, model="example_image"):
            receipt, _ = call(api, "/v1/image", 202, method="POST",
                              headers={**auth, "Idempotency-Key": token_hex(16)},
                              body={"model": model, "task": "text_to_image", "prompt": prompt,
                                    "count": 1, "aspect_ratio": "1:1"})
            return receipt

        def confirm_delays():
            with connector.lock:
                early = [key[1] for key, (start, when) in connector.earliest.items()
                         if any(seen + 0.05 < when for seen in connector.reads[key][start:])]
                assert not early, f"Connector retried before Retry-After elapsed for {', '.join(early)}"

        with service("read-backoff-first-worker", [gateway], directory, worker, lambda: ready(worker_port)):
            targets = {operation: submit(operation) for operation in ("status", "artifact", "lookup")}
            # The ambiguous submission enters receipt recovery without another POST.
            eventually(lambda: len(connector.earliest) == 3, "all three connector read throttles", timeout=8)
            for operation in ("status", "artifact"):
                request = targets[operation]["id"]
                eventually(lambda: command(*psql, "-v", f"request={request}", "-f", sql, cwd=directory,
                                           env=pg_env) == "t", f"{operation} poll deferral", timeout=3)
            targets["late-charge"] = submit("late-charge")
            eventually(lambda: len(connector.earliest) == 5, "the optional charge read throttle", timeout=6)
            healthy = submit("healthy")
            wait_for_status(api, healthy, auth, "succeeded", 4)
            confirm_delays()

        lookup_schedule = directory / "receipt-lookup-schedule.sql"
        lookup_schedule.write_text("""
            SELECT coalesce(p.receipt_lookup_anchor = least(r.uncertain_at, r.dispatched_at)
                            AND h.next_lookup_at > statement_timestamp(), false),
                   p.receipt_lookup_anchor IS NULL AND h.next_lookup_at IS NULL AND h.reconciled_at IS NOT NULL
            FROM gateway_requests r
            JOIN gateway_provider_runs p ON p.request_id = r.id
            JOIN gateway_connector_completions h ON h.request_id = r.id
            WHERE r.id = :'request';
        """, encoding="utf-8")
        lookup_args = (*psql, "-v", f"request={targets['lookup']['id']}", "-f", lookup_schedule)
        assert command(*lookup_args, cwd=directory, env=pg_env) == "t|f", (
            "Connector backoff did not preserve the original receipt recovery window")

        callback = connector.requests[targets["status"]["id"]]["completion"]
        call(api, callback["path"], 204, method="POST", body={"version": 1},
             headers={"Authorization": "Bearer " + callback["token"]})
        request = targets["status"]["id"]
        assert command(*psql, "-v", f"request={request}", "-f", sql, cwd=directory, env=pg_env) == "t"
        sample = directory / "legacy-callback-schedule.sql"
        sample.write_text("""
            -- Model an older API moving the normal schedule without changing the backoff.
            UPDATE gateway_provider_runs SET poll_after = statement_timestamp()
            WHERE request_id = :'request';
            SELECT s.eligible
            FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
            CROSS JOIN LATERAL public.gateway_provider_work_sample(
                jsonb_build_object('poll', jsonb_build_array(p.binding_digest)),
                NULL, r.account_id, r.project_id
            ) s
            WHERE p.request_id = :'request' AND s.lane = 'poll';
        """, encoding="utf-8")
        assert command(*psql, "-v", f"request={request}", "-f", sample, cwd=directory, env=pg_env) == "0", (
            "The provider work sampler counted a poll with an active explicit delay")
        with service("read-backoff-replacement", [gateway], directory, worker, lambda: ready(worker_port)):
            for target in targets.values():
                state = wait_for_status(api, target, auth, "succeeded", 18)
                assert state["upstream"]["provider_charge"]["unit"] == "credit"
                assert read_image(api, target, auth) == PIXELS
                assert connector.jobs[target["id"]] == 1
            assert command(*lookup_args, cwd=directory, env=pg_env) == "f|t", (
                "Receipt recovery left the original lookup window active after acknowledgement")
            confirm_delays()
            for operation in ("status", "artifact", "lookup"):
                assert len(connector.reads[targets[operation]["id"], operation]) == 2
            late_charge = targets["late-charge"]["id"]
            assert len(connector.reads[late_charge, "status"]) == 3 and len(connector.reads[late_charge, "artifact"]) == 2
            free = submit("status", model="free_fixture_image")
            request = free["id"]
            eventually(lambda: command(*psql, "-v", f"request={request}", "-f", sql, cwd=directory,
                                       env=pg_env) == "t", "the free accepted job's poll delay", timeout=4)
            canceled, _ = call(api, free["status_url"] + "/cancel", 200, method="POST", headers=auth, body={})
            assert canceled["status"] == "canceled"
            native_path = f"/v1/requests/{request}"
            detail, _ = call(api, native_path, 200, headers=auth)
            assert [event["kind"] for event in detail["events"]] == [
                "accepted", "provider_submit_started", "canceled"]
            trace, _ = call(api, native_path + "/trace", 200, headers=auth)
            steps = {step["id"]: step for step in trace["evidence"]["steps"]}
            assert steps["provider"]["started_at"] == detail["events"][1]["at"]
            assert steps["outcome"]["parent_id"] == "provider"
            retained = directory / "canceled-provider-schedule.sql"
            retained.write_text("""
                SELECT upstream_handle = :'request' AND accepted_at IS NOT NULL
                    AND num_nonnulls(request_payload, lease_until, poll_after, poll_deadline, poll_retry_after) = 0
                FROM gateway_provider_runs WHERE request_id = :'request';
            """, encoding="utf-8")
            assert command(*psql, "-v", f"request={request}", "-f", retained, cwd=directory, env=pg_env) == "t", (
                "Canceling an accepted free request left its provider schedule active")
            assert len(connector.reads[request, "status"]) == 1

            rechecks = {operation: submit(f"recheck-{operation}") for operation in ("status", "artifact")}
            shorten_window = directory / "shorten-original-poll-window.sql"
            shorten_window.write_text("""
                UPDATE gateway_provider_runs SET poll_deadline = clock_timestamp() + interval '3 seconds'
                WHERE request_id IN (:'status_id', :'artifact_id');
            """, encoding="utf-8")
            try:
                eventually(lambda: all(connector.reads[receipt["id"], operation] for operation, receipt in rechecks.items()),
                           "both accepted jobs to start their final reads", timeout=6)
                command(*psql, "-v", f"status_id={rechecks['status']['id']}", "-v",
                        f"artifact_id={rechecks['artifact']['id']}", "-f", shorten_window, cwd=directory, env=pg_env)
            finally:
                connector.release_rechecks.set()
            for target in rechecks.values():
                state = wait_for_status(api, target, auth, "awaiting_reconciliation", 8)
                assert state["recheck"]["state"] == "available"

        for target in rechecks.values():
            request = target["id"]
            recheck_path = f"/v1/projects/{project}/requests/{request}/recheck?account_id={account}"
            call(api, recheck_path, 202, method="POST", headers=session, body={})
            call(api, recheck_path, 409, method="POST", headers=session, body={})
            pending, _ = call(api, f"/v1/requests/{request}", 200, headers=auth)
            assert pending["status"] == "awaiting_reconciliation" and pending["recheck"]["state"] == "pending"
            callback = connector.requests[request]["completion"]
            call(api, callback["path"], 204, method="POST", body={"version": 1},
                 headers={"Authorization": "Bearer " + callback["token"]})

        with service("read-backoff-recheck-worker", [gateway], directory, worker, lambda: ready(worker_port)):
            for operation, target in rechecks.items():
                state = wait_for_status(api, target, auth, "succeeded", 18)
                assert state["recheck"]["state"] == "finished"
                assert read_image(api, target, auth) == PIXELS
                request = target["id"]
                assert connector.jobs[request] == 1 and len(connector.reads[request, operation]) == 2
                assert len(connector.reads[request, "status"]) == (1 if operation == "artifact" else 2)
        confirm_delays()
        print("PASS operator rechecks kept explicit status and artifact delays beyond the original polling deadline")
        print("PASS cancellation cleared the accepted free job's schedule and retained its provider handle and trace")
        print("PASS status, artifact, and receipt reads honored Retry-After across callback and worker restart")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-connector-read-backoff-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)


if __name__ == "__main__":
    main()
