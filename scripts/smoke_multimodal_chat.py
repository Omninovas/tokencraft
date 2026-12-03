"""Exercise durable multimodal tool calling against a disposable provider and database."""

import argparse
import base64
from contextlib import closing
from hashlib import sha256
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
from random import Random
import re
import struct
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit
from zlib import compress, crc32

from smoke_cell_faults import serve
from smoke_connector_recovery import fixture_png, wait_for_status
from postgres_tools import postgres_bin
from smoke_stream_failover import configure_chat, frames, MODEL
from smoke_workflow_contract import HOST, call, command, loopback_port, ready, rehearse, service


def large_fixture_png():
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", crc32(kind + data))

    width = height = 320
    rng = Random(82)
    scanlines = b"".join(b"\0" + rng.randbytes(width * 3) for _ in range(height))
    png = (b"\x89PNG\r\n\x1a\n"
           + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
           + chunk(b"IDAT", compress(scanlines))
           + chunk(b"IEND", b""))
    assert 256 * 1024 < len(png) < 384 * 1024
    return png


PNG = base64.b64encode(fixture_png((35, 95, 210), 32, 32)).decode()
IMAGE = f"data:image/png;base64,{PNG}"
TOOL = {
    "type": "function",
    "function": {
        "name": "sample_palette",
        "parameters": {"type": "object", "properties": {"x": {"type": "integer"}}},
    },
}
STRUCTURED_SCHEMA = {
    "name": "palette",
    "schema": {
        "type": "object",
        "properties": {"variant": {"type": "string"}},
        "required": ["variant"],
        "additionalProperties": False,
    },
    "strict": True,
}
STRUCTURED_FORMAT = {"type": "json_schema", "json_schema": STRUCTURED_SCHEMA}
STRUCTURED_RESULT = '{"variant":"blue"}'
USAGE = {"prompt_tokens": 14, "completion_tokens": 5}
UPLOADED_IMAGE = large_fixture_png()
NATIVE_DOCUMENT = ("Café fixture note. " * 300).encode()
NATIVE_PROMPT = "Compare the image and café note."
NATIVE_REPLY = "The image and note are available."
NATIVE_OUTPUT_LIMIT = 64
IMAGE_RESULT = {
    "type": "image_url",
    "image_url": {"url": f"data:image/png;base64,{base64.b64encode(UPLOADED_IMAGE).decode()}"},
}


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        assert self.path == "/v1/chat/completions" and request["model"] == MODEL
        structured = request.get("response_format") == STRUCTURED_FORMAT
        if request.get("modalities") or (request.get("response_format") and not structured):
            return self.result_with_controls(request)
        if not request.get("stream") and not structured:
            return self.result_for_native_quote(request)
        image, prompt = request["messages"][0]["content"]
        assert image["type"] == "image_url"
        text = prompt["text"]
        assert prompt["type"] == "text" and text in {"Inspect the image.", "Inspect the uploaded image."}
        expected = UPLOADED_IMAGE if text == "Inspect the uploaded image." else base64.b64decode(PNG)
        assert base64.b64decode(image["image_url"]["url"].partition(",")[2]) == expected
        assert request["tools"] == [TOOL]
        result = request["messages"][-1]
        has_tool_result = result["role"] == "tool"
        if structured:
            expected_choice = "none" if has_tool_result else {
                "type": "function", "function": {"name": TOOL["function"]["name"]},
            }
            assert request["tool_choice"] == expected_choice and not request["parallel_tool_calls"]
        if has_tool_result:
            assert result["content"] == "blue" and result["tool_call_id"] == "call_palette"
            assert request["messages"][-2]["tool_calls"][0]["function"]["arguments"] == '{"x":0}'
        if not request.get("stream"):
            assert structured and has_tool_result
            return self.buffered(STRUCTURED_RESULT)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if has_tool_result:
            self.frame({"content": STRUCTURED_RESULT if structured else "The sampled palette is blue."})
            self.frame({}, "stop")
        else:
            self.frame({"tool_calls": [{
                "index": 0, "id": "call_palette", "type": "function",
                "function": {"name": "sample_palette", "arguments": '{"x":'},
            }]})
            self.frame({"tool_calls": [{"index": 0, "function": {"arguments": "0}"}}]})
            self.frame({}, "tool_calls")
        if has_tool_result and not structured:
            self.frame({}, "stop", usage=USAGE)
        else:
            self.frame(None, usage=USAGE)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def result_for_native_quote(self, request):
        message, = request["messages"]
        image, document, prompt = message["content"]
        assert message["role"] == "user" and request["max_tokens"] == NATIVE_OUTPUT_LIMIT
        assert image["type"] == "image_url" and document["type"] == "file"
        assert base64.b64decode(image["image_url"]["url"].partition(",")[2]) == UPLOADED_IMAGE
        assert document["file"]["file_data"].startswith("data:text/plain;base64,")
        assert base64.b64decode(document["file"]["file_data"].partition(",")[2]) == NATIVE_DOCUMENT
        assert prompt == {"type": "text", "text": NATIVE_PROMPT}
        self.buffered(NATIVE_REPLY)

    def buffered(self, text):
        payload = json.dumps({
            "id": "buffered-multimodal-fixture", "model": MODEL, "usage": USAGE,
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": text}}],
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def result_with_controls(self, request):
        if request.get("response_format"):
            assert request["response_format"] == {"type": "json_object"}
            delta = {"content": '{"variant":"blue"}'}
            extra = None
        else:
            assert request["modalities"] == ["text", "image"]
            parts = request["messages"][0]["content"]
            assert next(part for part in parts if part["type"] == "video_url")["video_url"]["url"].startswith("data:video/mp4")
            assert next(part for part in parts if part["type"] == "input_audio")["input_audio"]["format"] == "wav"
            assert next(part for part in parts if part["type"] == "file")["file"]["file_data"].startswith("data:application/pdf")
            delta = {"content": "Generated a reference."}
            extra = {"images": [IMAGE_RESULT]}
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.frame(delta)
        if extra:
            self.frame(extra)
        self.frame({}, "stop")
        self.frame(None, usage=USAGE)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def frame(self, delta, finish=None, usage=None):
        choices = [{"index": 0, "delta": delta, "finish_reason": finish}] if delta is not None else []
        payload = {"id": "multimodal-fixture", "model": MODEL, "choices": choices, "usage": usage}
        self.wfile.write(b"data: " + json.dumps(payload).encode() + b"\n\n")
        self.wfile.flush()


def post_stream(port, auth, key, body, path="/v1/chat/completions"):
    headers = {**auth, "Content-Type": "application/json", "Idempotency-Key": key}
    with closing(HTTPConnection(HOST, port, timeout=8)) as connection:
        connection.request("POST", path, json.dumps(body), headers)
        response = connection.getresponse()
        if response.status != 200:
            raise AssertionError(f"{response.status}: {response.read()!r}")
        assert response.headers.get_content_type() == "text/event-stream"
        return response.getheader("TokenCraft-Request-Id"), list(frames(response))


def verify_responses(port, auth):
    user = {"role": "user", "content": [
        {"type": "input_image", "image_url": IMAGE},
        {"type": "input_text", "text": "Inspect the image."},
    ]}
    body = {
        "model": MODEL, "stream": True, "input": [user],
        "text": {"format": {"type": "json_schema", **STRUCTURED_SCHEMA}},
        "tools": [{"type": "function", **TOOL["function"]}],
        "tool_choice": {"type": "function", "name": TOOL["function"]["name"]},
        "parallel_tool_calls": False,
    }
    path = "/v1/responses"

    def verify_controls(response, source):
        for name in ("text", "tools", "tool_choice", "parallel_tool_calls"):
            assert response[name] == source[name], (name, response[name])
    request, events = post_stream(port, auth, "responses-first-tool", body, path)
    assert events[0]["type"] == "response.created"
    assert events[-1]["type"] == "response.completed"
    assert events[-1]["response"]["usage"]["total_tokens"] == 19
    for event in (events[0], events[1], events[-1]):
        verify_controls(event["response"], body)
    item, = events[-1]["response"]["output"]
    assert item["type"] == "function_call" and item["call_id"] == "call_palette"
    arguments = "".join(event["delta"] for event in events
                        if event["type"] == "response.function_call_arguments.delta")
    assert arguments == item["arguments"] and json.loads(arguments) == {"x": 0}
    assert post_stream(port, auth, "responses-first-tool", body, path) == (request, events)
    next_body = dict(body, tool_choice="none", input=[
        user, item, {"type": "function_call_output", "call_id": item["call_id"], "output": "blue"},
    ])
    followup, events = post_stream(port, auth, "responses-tool-result", next_body, path)
    assert followup != request
    verify_controls(events[0]["response"], next_body)
    verify_controls(events[-1]["response"], next_body)
    assert events[-1]["response"]["output"][0]["content"][0]["text"] == STRUCTURED_RESULT
    buffered, headers = call(port, path, 200, method="POST", body=dict(next_body, stream=False),
                             headers={**auth, "Idempotency-Key": "responses-tool-result-buffered"})
    verify_controls(buffered, next_body)
    assert buffered["output"][0]["content"][0]["text"] == STRUCTURED_RESULT
    return request, followup, headers["TokenCraft-Request-Id"]


def verify_messages(port, auth):
    auth = {"x-api-key": auth["Authorization"].removeprefix("Bearer "), "anthropic-version": "2023-06-01"}
    image = {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}
    user = {"role": "user", "content": [image, {"type": "text", "text": "Inspect the image."}]}
    function = TOOL["function"]
    body = {"model": MODEL, "max_tokens": 100, "stream": True, "messages": [user],
            "tools": [{"name": function["name"], "input_schema": function["parameters"]}]}
    path = "/v1/messages"
    request, events = post_stream(port, auth, "messages-first-tool", body, path)
    assert events[0]["type"] == "message_start" and events[-1]["type"] == "message_stop"
    assert events[-2]["delta"]["stop_reason"] == "tool_use"
    assert events[-2]["usage"] == {"input_tokens": 14, "output_tokens": 5}
    block = events[1]["content_block"]
    arguments = "".join(event["delta"]["partial_json"] for event in events
                        if event["type"] == "content_block_delta")
    tool = dict(block, input=json.loads(arguments))
    assert tool["id"] == "call_palette" and tool["input"] == {"x": 0}
    assert post_stream(port, auth, "messages-first-tool", body, path) == (request, events)
    next_body = dict(body, messages=[
        user, {"role": "assistant", "content": [tool]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tool["id"], "content": "blue"}]},
    ])
    followup, events = post_stream(port, auth, "messages-tool-result", next_body, path)
    assert followup != request
    assert events[2]["delta"]["text"] == "The sampled palette is blue."
    assert events[-2]["delta"]["stop_reason"] == "end_turn"
    return request, followup


def verify_multimodal_outputs(port, auth):
    def uri(mime, data):
        return f"data:{mime};base64,{base64.b64encode(data).decode()}"

    body = {"model": MODEL, "stream": True, "modalities": ["text", "image"], "messages": [{
        "role": "user", "content": [
            {"type": "text", "text": "Create a reference image from these assets."},
            {"type": "video_url", "video_url": {"url": uri("video/mp4", b"\0\0\0\x08ftyp")}},
            {"type": "input_audio", "input_audio": {
                "format": "wav", "data": base64.b64encode(b"RIFF\0\0\0\0WAVE").decode(),
            }},
            {"type": "file", "file": {"filename": "reference.pdf", "file_data": uri("application/pdf", b"%PDF-1.7\n")}},
        ],
    }]}
    receipt, reply = post_stream(port, auth, "chat-mixed-output", body)
    assert reply[1]["choices"][0]["delta"] == {"content": "Generated a reference."}
    assert reply[2]["choices"][0]["delta"] == {"images": [IMAGE_RESULT]}
    assert reply[-1] == "[DONE]"
    assert post_stream(port, auth, "chat-mixed-output", body) == (receipt, reply)
    result, _ = call(port, f"/v1/requests/{receipt}/result", 200, headers=auth)
    assert result["result"]["images"] == [IMAGE_RESULT]
    assert len(IMAGE_RESULT["image_url"]["url"]) > 256 * 1024
    history, _ = call(port, f"/v1/requests/{receipt}/content", 200, headers=auth)
    assert history["result"]["images"] == [IMAGE_RESULT]
    structured = {"model": MODEL, "stream": True, "response_format": {"type": "json_object"},
                  "messages": [{"role": "user", "content": "Which palette was selected?"}]}
    request, reply = post_stream(port, auth, "chat-structured-output", structured)
    assert json.loads(reply[1]["choices"][0]["delta"]["content"]) == {"variant": "blue"}
    return receipt, request


def configured_capabilities(directory, supplier_port):
    env = configure_chat(directory, supplier_port)
    path = Path(env["TOKENCRAFT_CORE_CATALOG"])
    catalog = json.loads(path.read_bytes())
    offer, = catalog["offers"]
    catalog["offers"].append(dict(offer, id="legacy-only", model="legacy-only"))
    offer["capabilities"] = [{
        "kind": "chat",
        "inputs": {
            kind: {"min_count": 0, "max_count": 3, "max_bytes": 384 * 1024, "media_types": types}
            for kind, types in (
                ("reference_image", ["image/png"]), ("reference_audio", ["audio/wav"]),
                ("reference_video", ["video/mp4"]), ("document", ["application/pdf", "text/plain"]),
            )
        },
        "features": ["text_output", "image_output", "tool_calls", "structured_output"],
        "output": {"formats": ["json"]},
    }]
    path.write_text(json.dumps(catalog))
    return env


def verify_scoped_chat_asset(port, auth, sibling):
    source = UPLOADED_IMAGE
    receipt, _ = call(port, "/v1/assets", 201, method="POST", body=source, headers={
        **auth, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(source).hexdigest(),
    })
    image = {"type": "asset", "asset": {
        "kind": "reference_image", "source": {"type": "upload", "id": receipt["id"]},
    }}
    body = {"model": MODEL, "stream": True, "tools": [TOOL], "messages": [{
        "role": "user", "content": [image, {"type": "text", "text": "Inspect the uploaded image."}],
    }]}
    call(port, "/v1/chat/completions", 404, method="POST", body=body, headers=sibling)
    call(port, "/v1/chat/completions", 400, method="POST", body=dict(body, model="legacy-only"), headers=auth)
    request, reply = post_stream(port, auth, "chat-scoped-asset", body)
    assert reply[-1] == "[DONE]" and reply[-2]["choices"][0]["finish_reason"] == "tool_calls"
    assert post_stream(port, auth, "chat-scoped-asset", body) == (request, reply)
    history, _ = call(port, f"/v1/requests/{request}/content", 200, headers=auth)
    assert history["input"]["messages"] == body["messages"]
    return request


def verify_native_quoted_assets(port, auth, sibling, directory, settings):
    def upload(kind, content_type, content):
        asset, _ = call(port, "/v1/assets", 201, method="POST", body=content, headers={
            **auth, "Content-Type": content_type, "X-TokenCraft-Content-Sha256": sha256(content).hexdigest(),
        })
        return {"kind": kind, "source": {"type": "upload", "id": asset["id"]}}

    image = upload("reference_image", "image/png", UPLOADED_IMAGE)
    document = upload("document", "text/plain", NATIVE_DOCUMENT)
    assets = [image, document]
    minimum = 8 + 4096 + len(NATIVE_DOCUMENT)
    exact = minimum + len(NATIVE_PROMPT.encode())
    workload = {"kind": "text", "max_input_tokens": exact, "max_output_tokens": NATIVE_OUTPUT_LIMIT}
    quote_input = {"model": MODEL, "workload": workload,
                   "operation": {"kind": "chat", "assets": assets, "features": ["text_output"]}}

    quotes = {}
    for endpoint in ("/v1/quotes/scoped", "/v1/catalog/quotes/scoped"):
        too_small = dict(quote_input, workload=dict(workload, max_input_tokens=minimum - 1))
        problem, _ = call(port, endpoint, 400, method="POST", body=too_small, headers=auth)
        assert str(minimum) in problem["error"]["message"]
        call(port, endpoint, 404, method="POST", body=quote_input, headers=sibling)
        quote, _ = call(port, endpoint, 200, method="POST", body=quote_input, headers=auth)
        assert quote["id"].startswith("quo_s1_")
        assert quote["input"]["workload"] == workload
        assert quote["input"]["operation"]["assets"] == assets
        quotes[endpoint] = quote

    path = "/v1/quotes/scoped"
    quote = quotes["/v1/catalog/quotes/scoped"]
    selected_offer = quotes[path]["selected_offer_id"]
    messages = [{"role": "user", "content": [
        {"type": "asset", "asset": image}, {"type": "asset", "asset": document},
        {"type": "text", "text": NATIVE_PROMPT},
    ]}]
    submission = {"quote_id": quote["id"], "input": quote["input"], "messages": messages}
    headers = {**auth, "Idempotency-Key": "native-scoped-quoted-chat"}

    altered = dict(submission, input=dict(quote["input"], workload=dict(workload, max_input_tokens=exact + 1)))
    call(port, "/v1/requests", 409, method="POST", body=altered, headers=headers)
    shorter = dict(quote_input, workload=dict(workload, max_input_tokens=exact - 1))
    short, _ = call(port, path, 200, method="POST", body=shorter, headers=auth)
    refused, _ = call(port, "/v1/requests", 400, method="POST", headers=headers,
                      body=dict(submission, quote_id=short["id"], input=short["input"]))
    assert "quoted input limit" in refused["error"]["message"]

    receipt, received = call(port, "/v1/requests", 202, method="POST", body=submission, headers=headers)
    assert received["TokenCraft-Request-Id"] == receipt["id"]
    wait_for_status(port, receipt, auth, "succeeded", timeout=10)
    path = receipt["status_url"]
    request, _ = call(port, path, 200, headers=auth)
    assert request["quote"]["id"] == quote["id"]
    assert request["quote"]["input"]["workload"] == workload
    assert request["quote"]["input"]["operation"]["assets"] == assets
    result, _ = call(port, path + "/result", 200, headers=auth)
    assert result["result"]["text"] == NATIVE_REPLY
    trace, _ = call(port, path + "/trace", 200, headers=auth)
    assert trace["evidence"]["routing"]["admitted_offer_id"] == selected_offer
    attempt, = trace["evidence"]["routing"]["attempts"]
    assert attempt["state"] == "succeeded"
    history, _ = call(port, path + "/content", 200, headers=auth)
    assert history["input"]["messages"] == messages
    call(port, path + "/result", 404, headers=sibling)

    upload_id = document["source"]["id"]
    assert re.fullmatch(r"asset_[0-9a-hjkmnp-tv-z]{26}", upload_id)
    connection = urlsplit(settings["DATABASE_URL"])
    assert connection.hostname == HOST and connection.path == "/postgres"
    pg = {"PATH": settings["PATH"], "PGHOST": connection.hostname, "PGPORT": str(connection.port),
          "PGUSER": connection.username, "PGPASSWORD": connection.password}
    statement = f"UPDATE gateway_assets SET expires_at = clock_timestamp() - interval '1 second' WHERE id = '{upload_id}'"
    command(postgres_bin() / "psql", "-XAtw", "-d", "postgres", "-v", "ON_ERROR_STOP=1", "-c", statement,
            cwd=directory, env=pg)
    call(port, "/v1/quotes/scoped", 404, method="POST", body=quote_input, headers=auth)
    replay, _ = call(port, "/v1/requests", 200, method="POST", body=submission, headers=headers)
    assert replay == receipt
    recovered, _ = call(port, "/v1/requests/receipt", 200, headers=headers)
    assert recovered == receipt
    print("PASS native scoped chat enforces exact sealed budgets, preserves provenance and recovers the receipt after input expiry")
    return receipt["id"]


def run(gateway, directory, settings, session, account, project):
    with serve(ThreadingHTTPServer((HOST, 0), Fixture)) as supplier:
        supplier.requests = []
        port = loopback_port()
        archive = directory / "chat-archive"
        archive.mkdir(mode=0o700)
        env = dict(settings, **configured_capabilities(directory, supplier.server_port),
                   TOKENCRAFT_PROCESS_ROLE="combined", API_GATEWAY_PORT=str(port),
                   TOKENCRAFT_CHAT_ARCHIVE_DIR=str(archive))
        with service("multimodal-chat", [gateway], directory, env, lambda: ready(port)):
            def credential(client_ref):
                grant, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}",
                            201, headers=session, method="POST", body={
                                "name": client_ref, "client_ref": client_ref,
                                "scopes": ["requests:submit", "requests:read"],
                            })
                return {"Authorization": f"Bearer {grant['token']}"}
            auth = credential("multimodal-client")
            sibling = credential("sibling-client")
            user = {"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": IMAGE}},
                {"type": "text", "text": "Inspect the image."},
            ]}
            body = {
                "model": MODEL, "stream": True, "stream_options": {"include_usage": True},
                "tools": [TOOL], "messages": [user],
            }
            receipt, reply = post_stream(port, auth, "chat-first-tool", body)
            assert reply[-1] == "[DONE]" and reply[-2]["usage"]["total_tokens"] == 19
            assert reply[-3]["choices"][0]["finish_reason"] == "tool_calls"
            call_frames = [choice["delta"]["tool_calls"][0]
                           for frame in reply[:-1] for choice in frame["choices"]
                           if "tool_calls" in choice["delta"]]
            first = call_frames[0]
            assert len(call_frames) == 2 and first["id"] == "call_palette"
            arguments = "".join(part["function"]["arguments"] for part in call_frames)
            assert json.loads(arguments) == {"x": 0}
            assert post_stream(port, auth, "chat-first-tool", body) == (receipt, reply)
            assert len(supplier.requests) == 1
            followup = dict(body, messages=[
                user, {"role": "assistant", "content": None, "tool_calls": [{
                    "id": first["id"], "type": first["type"],
                    "function": {"name": first["function"]["name"], "arguments": arguments},
                }]},
                {"role": "tool", "tool_call_id": first["id"], "content": "blue"},
            ])
            second, answer = post_stream(port, auth, "chat-tool-result", followup)
            assert second != receipt and len(supplier.requests) == 2
            assert answer[1]["choices"][0]["delta"]["content"] == "The sampled palette is blue."
            responses = verify_responses(port, auth)
            messages = verify_messages(port, auth)
            mixed = verify_multimodal_outputs(port, auth)
            scoped = verify_scoped_chat_asset(port, auth, sibling)
            native = verify_native_quoted_assets(port, auth, sibling, directory, settings)
            for request_id in (receipt, second, *responses, *messages, *mixed, scoped, native):
                path = f"/v1/requests/{request_id}"
                request, _ = call(port, path, 200, headers=auth)
                trace, _ = call(port, path + "/trace", 200, headers=auth)
                assert request["status"] == "succeeded"
                assert trace
            usage, _ = call(port, f"/v1/usage?account_id={account}&project_id={project}"
                                  "&client_ref=multimodal-client", 200, headers=session)
            assert usage["totals"]["requests"] == 11
            assert len(supplier.requests) == 11
            print("PASS Chat Completions, Responses, and Messages share multimodal tools, "
                  "large image output replay, staged scoped inputs, trace, and usage", flush=True)
            print("PASS Responses reports actual structured format and tool controls in streamed, replayed, and buffered envelopes",
                  flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-multimodal.") as tmp:
        rehearse(args.gateway.resolve(), args.admin.resolve(), Path(tmp), verification=run)
