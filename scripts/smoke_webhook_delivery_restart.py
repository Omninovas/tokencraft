"""Exercise webhook acknowledgement and lease takeover with disposable workers."""

import argparse
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
from queue import Queue
from secrets import token_hex
from tempfile import TemporaryDirectory
from threading import Event
from urllib.parse import urlencode, urlsplit

from smoke_cell_faults import eventually, serve
from smoke_workflow_contract import HOST, call, command, loopback_port, postgres_bin, ready, rehearse, service


class Receiver(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        release = Event()
        self.server.receipts.put((self.headers["webhook-id"], body, release))
        if release.wait(4):
            self.send_response(204)
            self.end_headers()


def verify(gateway, directory, settings, session, account, project):
    port = int(settings["API_GATEWAY_PORT"])
    project_path = f"/v1/projects/{project}"
    query = "?" + urlencode({"account_id": account})
    database = urlsplit(settings["DATABASE_URL"])
    pg_env = dict(PATH=settings["PATH"], PGHOST=database.hostname, PGPORT=str(database.port),
                  PGDATABASE=database.path.lstrip("/"), PGUSER=database.username, PGPASSWORD=database.password)
    lease_script = directory / "expire-webhook-lease.sql"
    lease_script.write_text("UPDATE gateway_webhook_deliveries SET available_at = now() - interval '1 second' "
                            "WHERE id = :'delivery' AND state = 'sending' RETURNING attempt_count;")

    with ExitStack() as stack:
        receiver = stack.enter_context(serve(ThreadingHTTPServer((HOST, 0), Receiver)))
        receiver.receipts = Queue()
        config = directory / "restart-webhooks.json"
        config.write_text(json.dumps({"destinations": {"fixture": f"http://{HOST}:{receiver.server_port}/events"}}))
        settings = dict(settings, TOKENCRAFT_DEMO_WEBHOOK_CONFIG=str(config), TOKENCRAFT_DEMO_WEBHOOK_KEY=token_hex(32))
        stack.enter_context(service("webhook-api", [gateway], directory, settings, lambda: ready(port)))
        hook, _ = call(port, project_path + "/webhooks" + query, 201, method="POST", headers=session,
                       body={"name": "Restart fixture", "destination_id": "fixture"})
        principal, _ = call(port, project_path + "/service-principals" + query, 201, method="POST", headers=session,
                            body={"name": "Restart fixture", "scopes": ["requests:submit", "requests:cancel"]})
        auth = {"Authorization": "Bearer " + principal["token"]}

        def worker(label):
            worker_port = loopback_port()
            process = stack.enter_context(service(label, [gateway], directory,
                dict(settings, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port)),
                lambda: ready(worker_port)))
            return process, worker_port

        def stop(process, worker_port):
            def withdrawn():
                assert process.poll() is None, "The worker exited while its webhook response was held"
                try:
                    report, _ = call(worker_port, "/ready", (200, 503), timeout=0.3)
                    return not report["ready"]
                except OSError:
                    return True
            process.terminate()
            eventually(withdrawn, "worker readiness withdrawal", timeout=1)

        def enqueue():
            quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=auth,
                            body={"model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"}})
            accepted, _ = call(port, "/v1/requests", 202, method="POST",
                               headers={**auth, "Idempotency-Key": token_hex(16)},
                               body={"quote_id": quote["id"], "input": quote["input"],
                                     "delivery": {"webhook_subscription_id": hook["id"]}})
            call(port, accepted["status_url"] + "/cancel", 200, method="POST", body={}, headers=auth)
            return accepted["id"]

        def receive(request):
            delivery, body, release = receiver.receipts.get(timeout=6)
            stack.callback(release.set)
            assert json.loads(body)["data"]["request_id"] == request
            return delivery, body, release

        def detail(delivery):
            return call(port, project_path + "/webhook-deliveries/" + delivery + query, 200, headers=session)[0]

        def expire(delivery):
            assert command(postgres_bin() / "psql", "-XqwAt", "-v", "ON_ERROR_STOP=1", "-v", f"delivery={delivery}",
                           "-f", lease_script, cwd=directory, env=pg_env) == "1"

        request = enqueue()
        pending, worker_port = worker("original-webhook-worker")
        delivery, _, release = receive(request)
        stop(pending, worker_port)
        expire(delivery)
        assert pending.poll() is None, "The worker exited while its webhook response was still held"
        release.set()
        assert pending.wait(timeout=5) == 0
        result = detail(delivery)
        assert result["delivery"]["state"] == "delivered", "The worker dropped an acknowledgement before lease takeover"
        assert [(item["outcome"], item["http_status"]) for item in result["attempts"]] == [("delivered", 204)]

        request = enqueue()
        original, worker_port = worker("preempted-webhook-worker")
        delivery, body, release = receive(request)
        worker("replacement-webhook-worker")
        stop(original, worker_port)
        expire(delivery)
        claimed, received, replacement = receive(request)
        assert claimed == delivery and received == body
        release.set()
        assert original.wait(timeout=5) == 0
        result = detail(delivery)
        assert result["delivery"]["state"] == "sending" and result["delivery"]["attempt_count"] == 2
        assert [item["outcome"] for item in result["attempts"]] == [None, "lease_expired"]
        replacement.set()
        eventually(lambda: detail(delivery)["delivery"]["state"] == "delivered", "replacement webhook acknowledgement")
        assert [item["outcome"] for item in detail(delivery)["attempts"]] == ["delivered", "lease_expired"]
        assert receiver.receipts.empty()
        print("PASS webhook shutdown recorded an unreplaced acknowledgement and fenced a superseded attempt")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-webhook-restart-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)
