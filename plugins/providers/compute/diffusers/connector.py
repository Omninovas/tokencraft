"""Serve a Diffusers workload through TokenCraft's queued media protocol."""

import argparse
from contextlib import closing
from hashlib import sha256
import json
import logging
import os
from pathlib import Path
import re
import signal

from contract import MediaError
from queue_store import Capacity, Conflict, Store
from server import Handler as MediaHandler, IDENTIFIER, REQUEST_LIMIT, Server, Worker, json_object, positive, valid

from pipelines import Diffusers, Profile


class GenerationWorker(Worker):
    def execute(self, job):
        profile = self.engine.profile
        output = self.store.results / job["handle"]
        output.unlink(missing_ok=True)
        try:
            self.engine.generate(json.loads(job["payload"])["input"], output)
            if not 0 < output.stat().st_size <= profile.max_bytes:
                raise MediaError("output exceeds the gateway artifact limit")
        except Exception as error:
            logging.error("model generation failed (%s)", type(error).__name__)
            output.unlink(missing_ok=True)
            self.store.finish(job)
        else:
            self.store.finish(job, content_type=profile.content_type)


class Handler(MediaHandler):
    def do_GET(self):
        if self.path == "/v1/tools":
            self.reply(404)
            return
        super().do_GET()

    def do_PUT(self):
        self.reply(404)

    def do_POST(self):
        if not self.authenticated():
            return
        if self.path != "/v1/jobs":
            self.reply(404)
            return
        try:
            if self.headers.get_content_type() != "application/json":
                raise MediaError("application/json required")
            length = self.length(REQUEST_LIMIT)
            body = self.rfile.read(length)
            if len(body) != length:
                raise MediaError("incomplete job submission")
            data = json.loads(body, object_pairs_hook=json_object)
            if (not isinstance(data, dict) or data.keys() != {"version", "request_id", "model", "input"}
                    or type(data["version"]) is not int or data["version"] != 1):
                raise MediaError("invalid job envelope")
            request_id = data["request_id"]
            if not valid(IDENTIFIER, request_id) or request_id != self.headers.get("Idempotency-Key"):
                raise MediaError("Idempotency-Key must match request_id")
        except (ValueError, RecursionError):
            self.reply(400, {"error": "invalid model submission"})
            return

        try:
            self.server.worker.engine.profile.validate_input(data["model"], data["input"])
            handle = self.server.store.submit(request_id, data, source_free=True)
        except (MediaError, UnicodeError):
            outcome = {"status": "rejected"}
        except Capacity:
            outcome = {"status": "unavailable", "retry_after_ms": 5000}
        except Conflict:
            self.reply(409, {"error": "request ID already belongs to another submission"})
            return
        else:
            outcome = {"status": "rejected"}
            if handle:
                self.server.worker.wakeup.set()
                outcome = {"status": "accepted", "handle": handle}
        self.reply(200, {"version": 1, "request_id": request_id, "outcome": outcome})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", required=True, type=Path)
    parser.add_argument("--state", required=True, type=Path)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=positive, default=8080)
    parser.add_argument("--max-requests", type=positive, default=32)
    parser.add_argument("--retention-hours", type=positive, default=24)
    parser.add_argument("--ffmpeg", default="ffmpeg")
    args = parser.parse_args()
    token = os.environ.get("TOKENCRAFT_MODEL_SERVICE_TOKEN", "")
    if not re.fullmatch(r"[A-Za-z0-9_-]{32,128}", token):
        parser.error("set TOKENCRAFT_MODEL_SERVICE_TOKEN to a 32–128 character URL-safe secret")
    os.umask(0o077)
    profile = Profile(args.profile)
    shape = {key: value for key, value in profile.pricing.items() if not key.startswith("usd_nanos_")}
    identity = json.dumps([profile.model, profile.alias, shape, profile.size], sort_keys=True).encode()

    def terminate(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, terminate)
    with closing(Store(args.state, args.max_requests, args.retention_hours * 3600, 0,
                       pack=f"diffusers:{sha256(identity).hexdigest()}")) as store:
        worker = GenerationWorker(Diffusers(profile, args.ffmpeg), store)
        try:
            with Server((args.host, args.port), store, worker, token, handler=Handler) as server:
                worker.thread.start()
                server.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            worker.stop.set()
            worker.wakeup.set()
            if worker.thread.is_alive():
                worker.thread.join()


if __name__ == "__main__":
    main()
