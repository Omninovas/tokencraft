"""Verify live DNS discovery and chat stream recovery in a disposable cell."""

import argparse
from contextlib import ExitStack, closing, contextmanager
from csv import DictReader
from http.client import HTTPConnection, IncompleteRead
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import StringIO
import json
from pathlib import Path
import socket
from socketserver import BaseRequestHandler, ThreadingUDPServer
import struct
import subprocess
from tempfile import TemporaryDirectory
from threading import Event, Lock
from urllib.parse import urlsplit

from postgres_tools import postgres_bin

from smoke_cell_faults import FORWARDED, eventually, serve
from smoke_workflow_contract import (
    HOST, ROOT, assert_private_response, call, command, loopback_port, ready, rehearse, service,
)


CHAT = "/v1/chat/completions"
MODEL = "fixture-stream"
SERVICE = "_tokencraft._tcp.cell.test"
FIRST, PEER = "first.cell.test", "peer.cell.test"
IPV4 = socket.inet_aton(HOST)


def dns_name(name):
    return b"".join(bytes([len(label)]) + label.encode("ascii") for label in name.split(".")) + b"\0"


def dns_record(name, kind, data):
    return dns_name(name) + struct.pack("!HHIH", kind, 1, 1, len(data)) + data


class Discovery(ThreadingUDPServer):
    def __init__(self, primary_port, peer_port):
        super().__init__((HOST, 0), DnsQuery)
        self.ports = {FIRST: primary_port, PEER: peer_port}
        self.lock = Lock()
        self.publish(FIRST)

    def publish(self, *members):
        with self.lock:
            self.members = members


class DnsQuery(BaseRequestHandler):
    def handle(self):
        packet, transport = self.request
        if len(packet) < 17 or struct.unpack_from("!H", packet, 4)[0] != 1:
            return
        end = packet.find(b"\0", 12)
        if end < 0 or end + 5 > len(packet):
            return
        question = packet[12:end + 1]
        kind, dns_class = struct.unpack_from("!HH", packet, end + 1)
        if dns_class != 1:
            return

        answers, addresses = [], []
        ports = self.server.ports
        with self.server.lock:
            members = self.server.members
        if question == dns_name(SERVICE) and kind == 33:
            for member in members:
                records = struct.pack("!HHH", 0, 10, ports[member]) + dns_name(member)
                answers.append(dns_record(SERVICE, 33, records))
                addresses.append(dns_record(member, 1, IPV4))
        elif kind == 1:
            answers = [dns_record(name, 1, IPV4) for name in members if question == dns_name(name)]

        flags = 0x8480 | (struct.unpack_from("!H", packet, 2)[0] & 0x0100)
        header = packet[:2] + struct.pack("!HHHHH", flags, 1, len(answers), 0, len(addresses))
        transport.sendto(header + packet[12:end + 5] + b"".join(answers + addresses), self.client_address)


class Inference(ThreadingHTTPServer):
    def __init__(self):
        super().__init__((HOST, 0), InferenceRequest)
        self.release = Event()
        self.buffered_started = Event()
        self.buffered_release = Event()
        self.lock = Lock()
        self.submissions = 0


class InferenceRequest(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path != CHAT or request["model"] != MODEL or not isinstance(request["stream"], bool):
            self.send_error(400)
            return
        with self.server.lock:
            self.server.submissions += 1
        if not request["stream"]:
            self.server.buffered_started.set()
            if not self.server.buffered_release.wait(timeout=15):
                self.send_error(503)
                return
            self.buffered()
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.frame("first")
        if request["messages"][-1]["content"] == "Interrupt after the first chunk":
            return
        if self.server.release.wait(30):
            self.frame("second", "stop", {"prompt_tokens": 2, "completion_tokens": 2})
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()

    def buffered(self):
        body = json.dumps({
            "id": "upstream-buffered-fixture", "model": MODEL,
            "choices": [{"index": 0, "message": {"content": "buffered result"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3},
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def frame(self, content, finish=None, usage=None):
        payload = {
            "id": "upstream-fixture", "model": MODEL, "usage": usage,
            "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": finish}],
        }
        self.wfile.write(b"data: " + json.dumps(payload).encode() + b"\n\n")
        self.wfile.flush()


def configure_chat(directory, model_port):
    catalog, bindings = directory / "stream-catalog.json", directory / "stream-bindings.json"
    catalog.write_text(json.dumps({"version": 1, "offers": [{
        "id": MODEL, "provider": "self_hosted", "model": MODEL, "upstream_model": MODEL,
        "adapter": "openai_compatible_chat", "local_binding": MODEL,
        "pricing": {"kind": "text", "usd_nanos_per_1000_input_tokens": 0, "usd_nanos_per_1000_output_tokens": 0},
    }]}))
    bindings.write_text(json.dumps({"version": 1, "bindings": [{
        "name": MODEL, "endpoint": f"http://{HOST}:{model_port}{CHAT}",
    }]}))
    return {"TOKENCRAFT_CORE_CATALOG": str(catalog), "TOKENCRAFT_LOCAL_CHAT_BINDINGS": str(bindings)}


def local_proxy(directory, dns, port, path):
    config = (ROOT / "deploy/haproxy/cell-api.cfg").read_text()
    assert config.count("    parse-resolv-conf") == 1
    config = config.replace("    parse-resolv-conf", f"    nameserver fixture {HOST}:{dns.server_address[1]}")
    config = config.replace("global\n", f"global\n    stats socket {path} mode 600 level user\n", 1)
    filename = directory / "stream-haproxy.cfg"
    filename.write_text(config)
    trusted = directory / "stream-trust.txt"
    trusted.write_text(f"{HOST}/32\n")
    return filename, {
        "TOKENCRAFT_LB_BIND": f"{HOST}:{port}", "TOKENCRAFT_LB_TRUSTED_INGRESS_FILE": str(trusted),
        "TOKENCRAFT_LB_MAX_CONNECTIONS": "64", "TOKENCRAFT_LB_CONNECTIONS_PER_API": "16",
        "TOKENCRAFT_LB_API_SLOTS": "2", "TOKENCRAFT_LB_API_ADDRESS": SERVICE,
        "TOKENCRAFT_LB_ENABLE_IP_RATE_LIMIT": "false",
    }


def proxy_stats(path, command):
    with closing(socket.socket(socket.AF_UNIX)) as client:
        client.settimeout(2)
        client.connect(str(path))
        client.sendall((command + "\n").encode())
        with client.makefile("r") as response:
            return response.read()


def api_states(path):
    _, header, *rows = proxy_stats(path, "show servers state").splitlines()
    columns = header.lstrip("# ").split()
    stats = proxy_stats(path, "show stat").removeprefix("# ")
    status = {row["svname"]: row["status"] for row in DictReader(StringIO(stats))
              if row["pxname"] == "cell_api"}
    servers = (dict(zip(columns, row.split())) for row in rows if row.strip())
    return {int(row["srv_port"]): status[row["srv_name"]] for row in servers
            if row["be_name"] == "cell_api" and row["srv_addr"] == HOST}


@contextmanager
def stream(port, headers, body):
    with closing(HTTPConnection(HOST, port, timeout=8)) as client:
        client.request("POST", CHAT, body, headers)
        response = client.getresponse()
        assert response.status == 200, response.status
        assert response.headers.get_content_type() == "text/event-stream"
        assert_private_response(response.headers)
        yield response


def frames(response):
    while line := response.readline():
        if line.startswith(b"data: "):
            data = line[6:].rstrip()
            yield data.decode() if data == b"[DONE]" else json.loads(data)


@contextmanager
def hold_reporting_and_stream_storage(psql, directory, env):
    with subprocess.Popen(psql, cwd=directory, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as holder:
        try:
            holder.stdin.write("SET statement_timeout = '5s';\nBEGIN;\n"
                               "LOCK TABLE gateway_supplier_settlements, gateway_chat_deltas "
                               "IN ACCESS EXCLUSIVE MODE;\n"
                               "SELECT 'held';\n")
            holder.stdin.flush()
            assert holder.stdout.readline().strip() == "held"
            yield
        finally:
            holder.stdin.close()
            assert holder.wait(timeout=5) == 0


def verify_buffered_replay(ingress, auth, other, supplier, psql, directory, pg_env, query):
    prompt = "Recover the original buffered response"
    responses = {"model": MODEL, "input": prompt, "max_output_tokens": 32, "store": False}
    headers = {**auth, "Idempotency-Key": "buffered-recovery", "X-TokenCraft-App-Ref": "buffered-recovery"}
    submissions = supplier.submissions
    with closing(HTTPConnection(HOST, ingress, timeout=8)) as client:
        client.request("POST", "/v1/responses", json.dumps(responses), {
            **headers, "Origin": f"http://localhost:{ingress}", "Content-Type": "application/json",
        })
        assert supplier.buffered_started.wait(timeout=8)
    with hold_reporting_and_stream_storage(psql, directory, pg_env):
        supplier.buffered_release.set()

        def completion_time():
            return query("""
                SELECT extract(epoch FROM date_trunc('second', succeeded_at))::bigint
                FROM gateway_requests WHERE app_ref = 'buffered-recovery';
            """)

        eventually(completion_time, "the result to commit while reporting and stream storage are locked", timeout=8)
        result, receipt = call(ingress, "/v1/responses", 200, method="POST", body=responses, headers=headers, timeout=10)
        assert_private_response(receipt)
        assert result["status"] == "completed" and result["output"][0]["content"][0]["text"] == "buffered result"
        assert (result["usage"]["input_tokens"], result["usage"]["output_tokens"], result["usage"]["total_tokens"]) == (7, 3, 10)
        assert completion_time() == str(result["completed_at"])
        chat, same = call(ingress, CHAT, 200, method="POST", headers=headers, body={
            "model": MODEL, "messages": [{"role": "user", "content": prompt}], "max_tokens": 32,
        })
        assert chat["id"] == receipt["TokenCraft-Request-Id"] == same["TokenCraft-Request-Id"]
        assert chat["created"] == result["created_at"]
        assert chat["choices"][0]["message"]["content"] == "buffered result"
        assert chat["usage"] == {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
        assert supplier.submissions == submissions + 1
        native_result = receipt["Location"] + "/result"
        body, _ = call(ingress, native_result, 200, headers=auth)
        assert body["result"]["text"] == "buffered result"
        call(ingress, native_result, 404, headers=other)
    print("PASS buffered Responses and Chat Completions recovered the original text and usage "
          "after disconnect while reporting and stream storage were locked")


def run(gateway, directory, settings, session, account, project):
    api = int(settings["API_GATEWAY_PORT"])
    peer, worker, ingress = (loopback_port() for _ in range(3))
    with ExitStack() as stack:
        supplier = stack.enter_context(serve(Inference()))
        stack.callback(supplier.release.set)
        stack.callback(supplier.buffered_release.set)
        dns = stack.enter_context(serve(Discovery(api, peer)))
        settings = dict(settings, **configure_chat(directory, supplier.server_port))

        def start_gateway(label, port, role):
            env = dict(settings, TOKENCRAFT_PROCESS_ROLE=role, API_GATEWAY_PORT=str(port))
            return stack.enter_context(service(label, [gateway], directory, env, lambda: ready(port)))

        primary = start_gateway("stream-primary", api, "api")
        start_gateway("stream-peer", peer, "api")
        start_gateway("stream-worker", worker, "worker")
        stats_path = directory / "stats"
        config, proxy_env = local_proxy(directory, dns, ingress, stats_path)
        stack.enter_context(service("stream-ingress", ["haproxy", "-db", "-f", config], directory,
            dict(proxy_env, PATH=settings["PATH"], LANG="C"),
            lambda: call(ingress, "/_tokencraft/ingress-ready", 200)[0] == b""))
        assert api_states(stats_path) == {api: "UP"}

        def project_key(client_ref):
            grant, _ = call(api, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                headers=session, method="POST", body={"name": client_ref, "client_ref": client_ref,
                    "scopes": ["requests:submit", "requests:read"]})
            return {**FORWARDED, "Authorization": f"Bearer {grant['token']}"}

        auth = project_key("stream-client")
        other = project_key("sibling-client")
        submission = {**auth, "Content-Type": "application/json", "Idempotency-Key": "sse-recovery"}
        body = json.dumps({"model": MODEL, "stream": True, "stream_options": {"include_usage": True},
                           "messages": [{"role": "user", "content": "Two fixture chunks"}]}).encode()

        with stream(ingress, submission, body) as original:
            request_id = original.headers["TokenCraft-Request-Id"]
            assert request_id
            events = frames(original)
            preamble, first = next(events), next(events)
            assert preamble["choices"][0]["delta"] == {"role": "assistant"}
            assert first["choices"][0]["delta"] == {"content": "first"}
            assert not supplier.release.is_set()

            dns.publish(FIRST, PEER)
            eventually(lambda: api_states(stats_path) == {api: "UP", peer: "UP"},
                       "peer discovered without proxy restart")
            primary.kill()
            primary.wait(timeout=5)
            try:
                remaining = original.read()
            except IncompleteRead as error:
                remaining = error.partial
            except ConnectionResetError:
                remaining = b""
            assert b"[DONE]" not in remaining and b"second" not in remaining

        def primary_withdrawn():
            states = api_states(stats_path)
            return states.get(api, "").startswith("DOWN") and states.get(peer) == "UP"

        eventually(primary_withdrawn, "failed primary excluded while still in DNS")
        with stream(ingress, submission, body) as replay:
            assert replay.headers["TokenCraft-Request-Id"] == request_id
            events = frames(replay)
            assert [next(events), next(events)] == [preamble, first]
            supplier.release.set()
            second, finish, usage, done = list(events)
            assert second["choices"][0]["delta"] == {"content": "second"}
            assert finish["choices"][0]["finish_reason"] == "stop"
            assert usage["usage"] == {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4}
            assert done == "[DONE]"
        path = f"/v1/requests/{request_id}"
        receipt, _ = call(ingress, path, 200, headers=auth)
        assert receipt["status"] == "succeeded"
        call(ingress, path, 404, headers=other)

        dns.publish(PEER)
        eventually(lambda: api_states(stats_path) == {peer: "UP"}, "obsolete SRV entry removed from the proxy")
        assert call(ingress, path, 200, headers=auth)[0]["id"] == request_id
        assert supplier.submissions == 1
        print("PASS SRV discovery added and removed replicas while the original scoped stream recovered "
              "with complete output, exact usage, and one inference call", flush=True)

        interrupted = json.loads(body)
        interrupted["messages"][-1]["content"] = "Interrupt after the first chunk"
        with stream(ingress, {**submission, "Idempotency-Key": "sse-retention"}, json.dumps(interrupted)) as response:
            interrupted_id = response.headers["TokenCraft-Request-Id"]
            delivered = list(frames(response))
            assert any(isinstance(frame, dict) and frame.get("choices") and
                       frame["choices"][0].get("delta") == {"content": "first"} for frame in delivered)
        outcome, _ = call(ingress, f"/v1/requests/{interrupted_id}", 200, headers=auth)
        assert outcome["status"] == "awaiting_reconciliation"
        assert supplier.submissions == 2

        db = urlsplit(settings["DATABASE_URL"])
        pg_env = dict(PATH=settings["PATH"], PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
                      PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"))
        sql = directory / "stream-retention.sql"
        psql = (postgres_bin() / "psql", "-XqAtw", "-v", "ON_ERROR_STOP=1",
                "-v", f"partial={interrupted_id}", "-v", f"complete={request_id}")

        def query(statement):
            sql.write_text(statement, encoding="utf-8")
            return command(*psql, "-f", sql, cwd=directory, env=pg_env)

        assert query("""
            SELECT p.stream_cleanup_at = r.uncertain_at + interval '1 hour'
                AND EXISTS (SELECT 1 FROM gateway_chat_deltas d WHERE d.request_id = r.id)
            FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
            WHERE r.id = :'partial';
        """) == "t", "The interrupted stream did not keep its original replay window"
        query("""
            UPDATE gateway_chat_deltas SET stored_at = now() - interval '3 hours'
                WHERE request_id IN (:'partial', :'complete');
            UPDATE gateway_requests SET uncertain_at = now() - interval '2 hours' WHERE id = :'partial';
        """)
        eventually(lambda: query("""
            SELECT p.stream_cleanup_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM gateway_chat_deltas d WHERE d.request_id = p.request_id)
                AND EXISTS (SELECT 1 FROM gateway_chat_deltas d WHERE d.request_id = :'complete')
            FROM gateway_provider_runs p WHERE p.request_id = :'partial';
        """) == "t", "only the interrupted stream's expired deltas to be removed")
        print("PASS interrupted streams retained their replay window and expired without deleting successful deltas")
        verify_buffered_replay(ingress, auth, other, supplier, psql, directory, pg_env, query)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    gateway, admin = args.gateway.resolve(strict=True), args.admin.resolve(strict=True)
    with TemporaryDirectory(prefix="tc-stream-") as directory:
        rehearse(gateway, admin, Path(directory), verification=run)
