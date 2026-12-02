import base64
from contextlib import closing
from http.client import HTTPConnection
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep
import unittest

from monitor import Console
from preflight import Runner, load_settings


class Preflight(unittest.TestCase):
    def test_opt_in_auth_origin_and_persisted_concurrency_guard(self):
        with TemporaryDirectory() as directory:
            path = Path(directory)
            config = {"origin": "https://operations.example.test", "executable": "gateway", "jobs": [{
                "id": "chat", "cell": "production", "config": "plan.json",
                "catalog": "catalog.json", "chat_bindings": "bindings.json",
            }]}
            for entry in ("plan.json", "catalog.json", "bindings.json"):
                (path / entry).write_text("{}")
            gate = path / "complete"
            executable = path / "gateway"
            executable.write_text(f"#!{sys.executable}\n"
                                  "import json, os, sys, time\n"
                                  "from pathlib import Path\n"
                                  "assert sys.argv[1:3] == ['catalog', 'preflight']\n"
                                  "assert os.environ['TOKENCRAFT_LOCAL_CHAT_BINDINGS'].endswith('bindings.json')\n"
                                  f"release = Path({str(gate)!r})\n"
                                  "while not release.exists(): time.sleep(0.01)\n"
                                  "print(json.dumps({'version':1,'cell':'production','passed':True,'targets':[]}))\n")
            executable.chmod(0o700)
            settings = load_settings(path, config, {"production": {}})
            runner = Runner(settings, path)
            with self.assertRaises(ValueError):
                Runner(settings, path)
            try:
                with Console(("127.0.0.1", 0), "fixture", None, 15, {}, None, runner) as server:
                    thread = Thread(target=server.serve_forever, daemon=True)
                    thread.start()
                    try:
                        def request(method, route, headers=None, body=None):
                            with closing(HTTPConnection("127.0.0.1", server.server_port, timeout=2)) as wire:
                                wire.request(method, route, body=body, headers=headers or {})
                                reply = wire.getresponse()
                                data = reply.read()
                                return reply.status, json.loads(data) if reply.headers["Content-Type"] == "application/json" else data

                        auth = {"Authorization": "Basic " + base64.b64encode(b"operator:fixture").decode()}
                        trusted = {**auth, "Origin": "https://operations.example.test"}
                        route = "/api/preflight/chat"
                        self.assertEqual(request("POST", route)[0], 401)
                        self.assertEqual(request("POST", route, auth)[0], 403)
                        self.assertEqual(request("POST", route, {**auth, "Origin": "https://foreign.example.test"})[0], 403)
                        self.assertEqual(request("POST", route, trusted, body=b"{}")[0], 400)
                        self.assertEqual(request("POST", route + "?name=other", trusted)[0], 404)
                        self.assertEqual(request("POST", route, trusted)[0], 202)
                        self.assertEqual(request("POST", route, trusted)[0], 409)
                        self.assertTrue(request("GET", "/api/preflight", auth)[1]["busy"])
                        gate.touch()
                        limit = monotonic() + 3
                        while request("GET", "/api/preflight", auth)[1]["busy"] and monotonic() < limit:
                            sleep(0.01)
                        report = request("GET", "/api/preflight", auth)[1]["jobs"][0]
                        self.assertEqual(report["state"], "passed")
                        self.assertTrue(report["report"]["passed"])
                        self.assertEqual(request("POST", route, trusted)[0], 429)
                    finally:
                        server.shutdown()
                        thread.join()
            finally:
                runner.close()
            restored = Runner(settings, path)
            try:
                self.assertEqual(restored.status()["jobs"][0]["state"], "passed")
                self.assertEqual(restored.start("chat")[0], 429)
            finally:
                restored.close()
