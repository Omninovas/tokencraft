"""Run an installed Claude Code client against the disposable Messages fixture."""

import argparse
import base64
from contextlib import closing, ExitStack
from functools import partial
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
from secrets import token_hex
import subprocess
from tempfile import TemporaryDirectory

from smoke_cell_faults import serve
from smoke_multimodal_chat import Fixture, configured_capabilities, PNG, USAGE
from smoke_stream_failover import MODEL
from smoke_workflow_contract import HOST, call, loopback_port, ready, rehearse, service


CLIENT_MODEL = "claude-haiku-4-5"
PROMPT = "Read the fixture palette note and report the verified color from it."
FINAL = "The fixture palette note confirms blue."
ID = "toolu_fixture_palette_read"


class Provider(Fixture):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        assert self.path == "/v1/chat/completions" and request["model"] == MODEL and request["stream"]
        tool, = request["tools"]
        assert tool["function"]["name"] == "Read" and "metadata" not in request
        assert all("x-anthropic-billing-header:" not in message["content"]
                   for message in request["messages"] if message["role"] == "system")
        user = next(message for message in request["messages"] if message["role"] == "user"
                    and isinstance(message["content"], list) and
                    any(part["type"] == "image_url" for part in message["content"]))
        image = next(part for part in user["content"] if part["type"] == "image_url")
        assert base64.b64decode(image["image_url"]["url"].partition(",")[2]) == base64.b64decode(PNG)
        assert any(part.get("text") == PROMPT for part in user["content"])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if request["messages"][-1]["role"] == "tool":
            result = request["messages"][-1]
            assert self.server.canary in result["content"] and result["tool_call_id"] == ID
            assert json.loads(request["messages"][-2]["tool_calls"][0]["function"]["arguments"]) == {"file_path": str(self.server.note)}
            self.frame({"content": "The fixture palette "})
            self.frame({"content": "note confirms blue."})
            self.frame({}, "stop")
        else:
            self.frame({"tool_calls": [{
                "index": 0, "id": ID, "type": "function",
                "function": {"name": "Read", "arguments": '{"file_path":'},
            }]})
            self.frame({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(str(self.server.note)) + "}"}}]})
            self.frame({}, "tool_calls")
        self.frame(None, usage=USAGE)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def recorder(gateway_port, secret, records):
    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            if self.headers.get("x-api-key") != secret or self.path.split("?")[0] != "/v1/messages":
                self.send_error(403, "fixture Messages endpoint only")
                records.append({"path": self.path, "status": 403})
                return
            length = int(self.headers.get("Content-Length", "0"))
            assert 0 < length < 64 * 1024
            body = self.rfile.read(length)
            message = json.loads(body)
            record = {"body": message}
            fields = {key: value for key, value in self.headers.items() if key.lower() not in {"host", "connection"}}
            with closing(HTTPConnection(HOST, gateway_port, timeout=15)) as connection:
                connection.request("POST", self.path, body, fields)
                response = connection.getresponse()
                record.update(status=response.status, receipt=response.getheader("TokenCraft-Request-Id"))
                self.send_response(response.status)
                for key, value in response.getheaders():
                    if key.lower() not in {"connection", "transfer-encoding", "date", "server"}:
                        self.send_header(key, value)
                self.end_headers()
                if response.status >= 400:
                    error = response.read()
                    record["error"] = error.decode(errors="replace")
                    self.wfile.write(error)
                else:
                    while line := response.readline():
                        self.wfile.write(line)
                        self.wfile.flush()
            records.append(record)
    return Proxy


def verify(gateway, directory, settings, session, account, project, *, cli):
    with ExitStack() as stack:
        supplier = stack.enter_context(serve(ThreadingHTTPServer((HOST, 0), Provider)))
        supplier.requests = []
        scratch = directory / "client"
        scratch.mkdir()
        config = scratch / "config"
        config.mkdir()
        supplier.note = scratch / "palette-note.txt"
        supplier.canary = "fixture-blue-" + token_hex(8)
        supplier.note.write_text(f"Verified color is blue. Verification marker {supplier.canary}.\n")
        port = loopback_port()
        env = dict(settings, **configured_capabilities(directory, supplier.server_port),
                   TOKENCRAFT_PROCESS_ROLE="combined", API_GATEWAY_PORT=str(port))
        catalog_path = Path(env["TOKENCRAFT_CORE_CATALOG"])
        catalog = json.loads(catalog_path.read_bytes())
        catalog["offers"][0]["model"] = CLIENT_MODEL
        catalog_path.write_text(json.dumps(catalog))
        stack.enter_context(service("claude-agent", [gateway], directory, env, lambda: ready(port)))
        key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                      headers=session, method="POST", body={"name": "claude-agent", "client_ref": "claude-agent",
                      "scopes": ["requests:submit", "requests:read"]})
        secret = key["token"]
        records = []
        proxy = stack.enter_context(serve(ThreadingHTTPServer((HOST, 0), recorder(port, secret, records))))
        policy = f'''(version 1)
            (allow default)
            (deny file-read* (subpath "/Users"))
            (deny file-write* (subpath "/Users"))
            (allow file-read-metadata (literal "/Users") (literal {json.dumps(str(Path.home()))}))
            (allow file-read* (literal {json.dumps(str(cli))}))
            (deny mach-lookup (global-name "com.apple.securityd") (global-name "com.apple.SecurityServer")
                              (global-name "com.apple.securityd.xpc"))
            (deny network*)
            (allow network-outbound (remote tcp "localhost:{proxy.server_port}"))'''
        request = {"type": "user", "message": {"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}},
            {"type": "text", "text": PROMPT},
        ]}}
        process = subprocess.run([
            "/usr/bin/sandbox-exec", "-p", policy, cli, "--bare", "--restricted", "--print", "--verbose",
            "--input-format", "stream-json", "--output-format", "stream-json", "--include-partial-messages",
            "--model", CLIENT_MODEL, "--tools", "Read", "--allowedTools", "Read",
            "--strict-mcp-config", "--setting-sources", "", "--no-session-persistence", "--max-turns", "2",
            "--system-prompt", "Use only the supplied read tool to verify the color.",
        ], cwd=scratch, input=json.dumps(request) + "\n", text=True, capture_output=True, timeout=35, env={
            "PATH": "/usr/bin:/bin", "CLAUDE_CONFIG_DIR": str(config),
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_TELEMETRY": "1",
            "DISABLE_ERROR_REPORTING": "1", "ANTHROPIC_API_KEY": secret,
            "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS": "1", "DISABLE_PROMPT_CACHING": "1",
            "CLAUDE_CODE_DISABLE_THINKING": "1", "MAX_THINKING_TOKENS": "0",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS": "256",
            "ANTHROPIC_BASE_URL": f"http://{HOST}:{proxy.server_port}",
        })
        if process.returncode:
            errors = [(record["status"], record.get("error")) for record in records]
            raise AssertionError(f"Claude Code exited {process.returncode}: {errors}\n"
                                 + process.stderr.replace(secret, "[synthetic key]")[-1200:])
        first, second = records
        assert all(record["status"] == 200 and record["receipt"] for record in records)
        assert first["receipt"] != second["receipt"]
        assert all("user_id" in record["body"]["metadata"] for record in records)
        blocks = [block for message in second["body"]["messages"] for block in message["content"]]
        tool_result, = [block for block in blocks if block["type"] == "tool_result"]
        assert tool_result["tool_use_id"] == ID and supplier.canary in json.dumps(tool_result["content"])
        output = [json.loads(line) for line in process.stdout.splitlines()]
        events = [item["event"] for item in output if item.get("type") == "stream_event"]
        arguments = [event["delta"]["partial_json"] for event in events
                     if event.get("delta", {}).get("type") == "input_json_delta"]
        assert len(arguments) == 2 and json.loads("".join(arguments)) == {"file_path": str(supplier.note)}
        text = [event["delta"]["text"] for event in events
                if event.get("delta", {}).get("type") == "text_delta"]
        assert len(text) == 2 and "".join(text) == FINAL
        result, = [item for item in output if item.get("type") == "result"]
        assert result["result"] == FINAL and not result["is_error"]
        assert len(supplier.requests) == 2
        auth = {"Authorization": f"Bearer {secret}"}
        for record in records:
            receipt = record["receipt"]
            state, _ = call(port, f"/v1/requests/{receipt}", 200, headers=auth)
            assert state["status"] == "succeeded"
            trace, _ = call(port, f"/v1/requests/{receipt}/trace", 200, headers=auth)
            attempt, = trace["evidence"]["routing"]["attempts"]
            assert attempt["state"] == "succeeded"
        usage, _ = call(port, f"/v1/usage?account_id={account}&project_id={project}&client_ref=claude-agent",
                        200, headers=session)
        assert usage["totals"]["requests"] == 2
        print("PASS Claude Code streamed image and text, executed the fragmented Read call and streamed the final answer")
        print("PASS both unmodified native Messages calls completed with distinct scoped receipts, trace and usage")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path, help="TokenCraft api-gateway executable")
    parser.add_argument("admin", type=Path, help="matching TokenCraft admin-cli executable")
    parser.add_argument("--claude", required=True, type=Path, help="installed Claude Code 2.1.319 executable")
    options = parser.parse_args()
    with TemporaryDirectory(prefix="tc-claude-agent-run-") as directory:
        rehearse(options.gateway.resolve(strict=True), options.admin.resolve(strict=True), Path(directory),
                 verification=partial(verify, cli=options.claude.resolve(strict=True)))


if __name__ == "__main__":
    main()
