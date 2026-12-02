"""Exercise model profiles and durable queue receipts without loading a GPU model."""

from contextlib import contextmanager
from http.client import HTTPConnection
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread
import time
import unittest

from connector import GenerationWorker, Handler, Server, Store
from pipelines import Profile


ROOT = Path(__file__).resolve().parent.parent
TOKEN = "a" * 64
ARTIFACT = b"synthetic artifact"


class Fixture:
    def __init__(self, profile):
        self.profile = profile
        self.calls = []

    def generate(self, payload, destination):
        self.calls.append(payload)
        destination.write_bytes(ARTIFACT)


@contextmanager
def start(state, engine):
    store = Store(state, 1, 3600, 0, pack=engine.profile.alias)
    worker = GenerationWorker(engine, store)
    try:
        with Server(("127.0.0.1", 0), store, worker, TOKEN, handler=Handler) as server:
            thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
            worker.thread.start()
            thread.start()
            try:
                yield server.server_port
            finally:
                server.shutdown()
                thread.join()
    finally:
        worker.stop.set()
        worker.wakeup.set()
        worker.thread.join()
        store.close()


def request(port, path, *, submission=None, authenticate=True):
    headers = {"Authorization": f"Bearer {TOKEN}"} if authenticate else {}
    body = None
    if submission is not None:
        headers.update({"Content-Type": "application/json", "Idempotency-Key": submission["request_id"]})
        body = json.dumps(submission)
    client = HTTPConnection("127.0.0.1", port, timeout=3)
    try:
        client.request("POST" if body is not None else "GET", path, body, headers)
        reply = client.getresponse()
        kind = reply.headers.get_content_type()
        data = reply.read()
        return reply.status, kind, json.loads(data) if kind == "application/json" else data
    finally:
        client.close()


class GenerationContractTest(unittest.TestCase):
    def test_image_and_video_keep_one_authenticated_receipt_and_artifact_across_restart(self):
        for alias, fields in (
            ("z-image-turbo", {"kind": "image", "count": 1, "aspect_ratio": "1:1"}),
            ("wan2-1-t2v", {"kind": "video", "duration_seconds": 5, "aspect_ratio": "16:9", "resolution": "480p"}),
        ):
            with self.subTest(model=alias), TemporaryDirectory() as directory:
                profile = Profile(ROOT / alias)
                engine = Fixture(profile)
                state = Path(directory)
                payload = {"prompt": "Synthetic workload", **fields}
                submission = {"version": 1, "model": alias, "request_id": "req_first", "input": payload}
                with start(state, engine) as port:
                    self.assertEqual(request(port, "/v1/jobs", submission=submission, authenticate=False)[0], 401)
                    invalid = dict(submission, input=dict(payload, aspect_ratio="3:2"))
                    self.assertEqual(request(port, "/v1/jobs", submission=invalid)[2]["outcome"], {"status": "rejected"})
                    accepted = request(port, "/v1/jobs", submission=submission)[2]
                    handle = accepted["outcome"]["handle"]
                    self.assertEqual(request(port, "/v1/jobs", submission=submission)[2], accepted)
                    self.assertEqual(
                        request(port, "/v1/jobs", submission=dict(submission, request_id="req_second"))[2]["outcome"]["status"],
                        "unavailable",
                    )
                    deadline = time.monotonic() + 3
                    while request(port, f"/v1/jobs/{handle}")[2]["status"] != "succeeded":
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(0.02)
                with start(state, engine) as port:
                    self.assertEqual(request(port, "/v1/jobs/by-request/req_first")[2]["handle"], handle)
                    self.assertEqual(request(port, f"/v1/jobs/{handle}/artifacts/0"),
                                     (200, profile.content_type, ARTIFACT))
                    self.assertEqual(request(port, "/v1/jobs", submission=submission)[2], accepted)
                self.assertEqual(engine.calls, [payload])


if __name__ == "__main__":
    unittest.main()
