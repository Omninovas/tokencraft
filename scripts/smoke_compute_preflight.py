"""Verify configured preflight targets through the real gateway and worker."""

import argparse
from base64 import b64encode
from contextlib import ExitStack, closing
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from http.client import HTTPConnection
import json
from pathlib import Path
from secrets import token_hex
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlencode

from smoke_cell_faults import serve
from smoke_workflow_contract import HOST, MONITOR, call, loopback_port, ready, rehearse, service


MANIFEST_HEADER = "X-TokenCraft-Deployment-Manifest-Sha256"


class Compute(BaseHTTPRequestHandler):
    def answer(self, status, kind, payload, manifest=None):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(payload)))
        if manifest:
            self.send_header(MANIFEST_HEADER, manifest)
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        if self.path != "/v1/models" or self.headers.get("Authorization") != self.server.auth:
            return self.answer(403, "application/json", b"{}")
        models = [{"id": "synthetic-chat"}] if self.server.listed else []
        self.answer(200, "application/json", json.dumps({"data": models}).encode(), self.server.manifest)

    def do_POST(self):
        if self.path != "/v1/chat/completions" or self.headers.get("Authorization") != self.server.auth:
            return self.answer(403, "application/json", b"{}")
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request["model"] == "synthetic-chat" and request["max_tokens"] == 32
        self.server.submissions.append(request["stream"])
        usage = {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
        base = {"id": "fixture-completion", "model": "synthetic-chat"}
        observed = self.server.served_manifest
        if not request["stream"]:
            response = {**base, "choices": [{"message": {"content": "Blue"}, "finish_reason": "stop"}],
                        "usage": usage}
            return self.answer(200, "application/json", json.dumps(response).encode(), observed)
        chunks = [
            {**base, "choices": [{"index": 0, "delta": {"content": "Blue"}, "finish_reason": None}]},
            {**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            {**base, "choices": [], "usage": usage},
        ]
        wire = "".join(f"data: {json.dumps(chunk)}\n\n" for chunk in chunks)
        if self.server.complete_stream:
            wire += "data: [DONE]\n\n"
        self.answer(200, "text/event-stream", wire.encode(), observed)

    def log_message(self, *_args):
        pass


class InterruptedGatewayResponse(BaseHTTPRequestHandler):
    def forward(self):
        incoming = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        with closing(HTTPConnection(HOST, self.server.gateway_port, timeout=15)) as gateway:
            gateway.request(self.command, self.path, incoming, dict(self.headers))
            response = gateway.getresponse()
            body = response.read()
            if self.command == "POST" and self.server.interrupt:
                assert response.status == 200 and response.getheader("TokenCraft-Request-Id")
                self.server.interrupt = False
                return
            self.send_response(response.status)
            for name in ("Content-Type", "X-Request-Id", "TokenCraft-Request-Id"):
                if value := response.getheader(name):
                    self.send_header(name, value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    do_GET = forward
    do_POST = forward

    def log_message(self, *_args):
        pass


def verify(gateway, directory, settings, session, account, _project):
    api_port, worker_port = loopback_port(), loopback_port()
    gateway_origin = f"http://{HOST}:{api_port}"
    with ExitStack() as stack:
        servers = {}
        credentials = {}
        targets = []
        region = {"cloud": "local", "region": "workstation"}
        for priority, name in enumerate(("primary", "standby")):
            server = stack.enter_context(ThreadingHTTPServer((HOST, 0), Compute))
            server.manifest = sha256(name.encode()).hexdigest()
            server.served_manifest = server.manifest
            server.listed = True
            server.complete_stream = True
            server.submissions = []
            key_env = f"TOKENCRAFT_LOCAL_CHAT_KEY_{name.upper()}"
            credentials[key_env] = token_hex(24)
            server.auth = "Bearer " + credentials[key_env]
            stack.enter_context(serve(server))
            servers[name] = server
            targets.append({"id": name, "location": region, "zone": name, "priority": priority,
                            "endpoint": f"http://{HOST}:{server.server_port}/v1/chat/completions", "key_env": key_env,
                            "deployment_manifest_sha256": server.manifest})

        catalog = directory / "preflight-catalog.json"
        catalog.write_text(json.dumps({"version": 1, "offers": [{
            "id": "preflight-chat", "provider": "self_hosted", "model": "preflight-chat",
            "adapter": "openai_compatible_chat", "local_binding": "preflight-pool", "upstream_model": "synthetic-chat",
            "pricing": {"kind": "text", "usd_nanos_per_1000_input_tokens": 0, "usd_nanos_per_1000_output_tokens": 0},
        }]}))
        bindings = directory / "preflight-bindings.json"
        bindings.write_text(json.dumps({"version": 1, "cell": "fixture", "bindings": [{
            "name": "preflight-pool", "allowed_locations": [region], "targets": targets,
        }]}))
        env = dict(settings, **credentials, APP_BASE_URL=f"http://localhost:{api_port}",
                   API_GATEWAY_PORT=str(api_port), TOKENCRAFT_CORE_CATALOG=str(catalog),
                   TOKENCRAFT_LOCAL_CHAT_BINDINGS=str(bindings))
        stack.enter_context(service("preflight-api", [gateway], directory, env, lambda: ready(api_port)))
        worker = dict(env, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
        stack.enter_context(service("preflight-worker", [gateway], directory, worker, lambda: ready(worker_port)))

        config = directory / "preflight.json"
        plan = {"version": 1, "revision": "fixture-v1", "gateway_origin": gateway_origin,
                "binding": "preflight-pool", "offer": "preflight-chat", "max_cost_usd_nanos": 0,
                "require_runtime_identity": True, "targets": {}}
        for name in servers:
            project, _ = call(api_port, f"/v1/projects?account_id={account}", 201, method="POST",
                              headers=session, body={"name": f"Preflight {name}"})
            scope = urlencode({"account_id": account, "project_id": project["id"]})
            endpoint = f"/v1/compute-providers?{scope}"
            current, _ = call(api_port, endpoint, 200, headers=session)
            call(api_port, endpoint, 200, method="PUT", headers=session,
                 body={"binding": "preflight-pool", "order": [name], "expected_revision": current["revision"]})
            principal, _ = call(api_port, f"/v1/projects/{project['id']}/service-principals?account_id={account}",
                                201, method="POST", headers=session,
                                body={"name": "Synthetic preflight", "scopes": ["requests:submit", "requests:read"]})
            key_env = f"TOKENCRAFT_PREFLIGHT_KEY_{name.upper()}"
            plan["targets"][name] = key_env
            env[key_env] = principal["token"]

        def run(expected):
            config.write_text(json.dumps(plan))
            result = subprocess.run([gateway, "catalog", "preflight", "--catalog", catalog, "--config", config],
                                    cwd=directory, env=env, capture_output=True, text=True, timeout=35, check=False)
            assert result.returncode == expected, (result.stderr, result.stdout)
            for key in (*credentials, *plan["targets"].values()):
                assert env[key] not in result.stdout and env[key] not in result.stderr
            assert "http://" not in result.stdout and "Reply with one color" not in result.stdout
            return json.loads(result.stdout)

        report = run(0)
        assert report["configuration"]["state"] == "passed" and report["passed"]
        rows = {target["target"]: target for target in report["targets"]}
        assert set(rows) == set(servers)
        for name, row in rows.items():
            assert servers[name].submissions == [False, True]
            assert row["deployment_manifest_sha256"] == servers[name].manifest
            for mode in ("json", "sse"):
                assert row[mode]["code"] == "completed_on_expected_target"
                assert row[mode]["observed_manifest_sha256"] == servers[name].manifest
                assert row[mode]["usage"]["total_tokens"] == 5 and row[mode]["request_id"]
        print("PASS direct authenticated discovery, project-pinned JSON and SSE, usage and manifest evidence")

        monitor_port = loopback_port()
        monitor_origin = f"http://{HOST}:{monitor_port}"
        monitor_config = directory / "preflight-monitor.json"
        monitor_config.write_text(json.dumps({
            "version": 1, "cells": [{"id": "fixture", "providers": ["self_hosted"], "compute_profile": {
                "catalog": str(catalog), "bindings": str(bindings), "probes": [
                    {"provider": "self_hosted", "stack": "preflight-pool", "target": target["id"],
                     "token_env": target["key_env"]} for target in targets
                ],
            }}], "targets": [],
            "preflight": {"origin": monitor_origin, "executable": str(gateway), "jobs": [{
                "id": "chat", "cell": "fixture", "catalog": str(catalog), "config": str(config),
                "chat_bindings": str(bindings),
            }]},
        }))
        password = token_hex(32)
        monitor_env = dict(env, TOKENCRAFT_MONITOR_PASSWORD=password)
        basic = {"Authorization": "Basic " + b64encode(f"operator:{password}".encode()).decode()}
        with service("preflight-operations", [sys.executable, "-B", MONITOR / "monitor.py",
                     "--config", monitor_config, "--state-dir", directory / "preflight-ops-state", "--port", str(monitor_port)],
                     directory, monitor_env, lambda: call(monitor_port, "/api/preflight", 200, headers=basic)[0]["enabled"]):
            call(monitor_port, "/api/preflight/chat", 202, method="POST", headers={**basic, "Origin": monitor_origin})
            deadline = monotonic() + 12
            while monotonic() < deadline:
                job = call(monitor_port, "/api/preflight", 200, headers=basic)[0]["jobs"][0]
                if job["state"] != "running":
                    break
                sleep(0.05)
            assert job["state"] == "passed" and job["report"]["binding_sha256"] == report["binding_sha256"], job
        print("PASS Operations launches the same configured preflight and publishes its report")

        servers["standby"].listed = False
        report = run(1)
        standby = report["targets"][1]
        assert standby["model_discovery"]["code"] == "upstream_alias_missing"
        assert standby["sse"]["state"] == "skipped" and servers["standby"].submissions == [False, True, False, True]
        servers["standby"].listed = True

        servers["standby"].served_manifest = sha256(b"unreviewed-manifest").hexdigest()
        report = run(1)
        standby = report["targets"][1]
        assert standby["json"]["code"] == standby["sse"]["code"] == "runtime_manifest_mismatch"
        assert servers["standby"].served_manifest not in json.dumps(report)
        servers["standby"].served_manifest = servers["standby"].manifest

        servers["standby"].complete_stream = False
        report = run(1)
        standby = report["targets"][1]
        assert standby["json"]["state"] == "passed" and standby["sse"]["state"] == "failed"
        servers["standby"].complete_stream = True

        proxy = stack.enter_context(ThreadingHTTPServer((HOST, 0), InterruptedGatewayResponse))
        proxy.gateway_port, proxy.interrupt = api_port, True
        stack.enter_context(serve(proxy))
        plan["gateway_origin"] = f"http://{HOST}:{proxy.server_port}"
        before = [len(server.submissions) for server in servers.values()]
        report = run(1)
        primary = report["targets"][0]
        assert primary["json"]["code"] == "gateway_delivery_unconfirmed" and primary["json"]["request_id"]
        assert primary["sse"]["state"] == "passed"
        assert [len(server.submissions) for server in servers.values()] == [count + 2 for count in before]
        plan["gateway_origin"] = gateway_origin
        print("PASS an interrupted gateway response recovers the original receipt without resubmission")

        key_primary = plan["targets"]["primary"]
        plan["targets"]["primary"] = plan["targets"]["standby"]
        plan["targets"]["standby"] = key_primary
        report = run(1)
        assert all(target["json"]["code"] == target["sse"]["code"] == "trace_target_mismatch"
                   for target in report["targets"])
        print("PASS missing models skip inference, and mismatched manifests, truncated streams and wrong targets fail")

        counts = [len(server.submissions) for server in servers.values()]
        plan["targets"].pop("standby")
        assert run(1)["configuration"]["code"] == "configuration_invalid"
        assert [len(server.submissions) for server in servers.values()] == counts
        print("PASS invalid preflight configuration makes no inference calls")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-preflight-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)


if __name__ == "__main__":
    main()
