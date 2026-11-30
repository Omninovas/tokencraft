"""Verify empty and multipart text tool results against a scoped image conversation."""

import argparse
import base64
from contextlib import ExitStack
from hashlib import sha256
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from smoke_cell_faults import serve
from smoke_multimodal_chat import Fixture, configured_capabilities, PNG, post_stream, TOOL, USAGE
from smoke_stream_failover import MODEL
from smoke_workflow_contract import HOST, call, loopback_port, ready, rehearse, service


IMAGE = base64.b64decode(PNG)
PROMPT = "Inspect the image."
ANSWER = "The tool result arrived."
PARTS = [{"type": "text", "text": "palette"}, {"type": "text", "text": "blue"}]


class Supplier(Fixture):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        assert self.path == "/v1/chat/completions" and request["model"] == MODEL and request["stream"]
        assert request["tools"] == [TOOL]
        image, prompt = request["messages"][0]["content"]
        assert image == {"type": "image_url", "image_url": {"url": f"data:image/png;base64,{PNG}"}}
        assert prompt == {"type": "text", "text": PROMPT}
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if len(request["messages"]) == 1:
            self.frame({"tool_calls": [{
                "index": 0, "id": "call_palette", "type": "function",
                "function": {"name": TOOL["function"]["name"], "arguments": '{"x":'},
            }]})
            self.frame({"tool_calls": [{"index": 0, "function": {"arguments": "0}"}}]})
            self.frame({}, "tool_calls")
        else:
            assistant, result = request["messages"][1:]
            call, = assistant["tool_calls"]
            assert assistant["role"] == "assistant" and json.loads(call["function"]["arguments"]) == {"x": 0}
            assert result["role"] == "tool" and result["tool_call_id"] == call["id"] == "call_palette"
            self.frame({"content": ANSWER})
            self.frame({}, "stop")
        self.frame(None, usage=USAGE)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def verify(gateway, directory, settings, session, account, project):
    with ExitStack() as stack:
        supplier = stack.enter_context(serve(ThreadingHTTPServer((HOST, 0), Supplier)))
        supplier.requests = []
        port = loopback_port()
        env = dict(settings, **configured_capabilities(directory, supplier.server_port),
                   TOKENCRAFT_PROCESS_ROLE="combined", API_GATEWAY_PORT=str(port))
        stack.enter_context(service("empty-tool-result", [gateway], directory, env, lambda: ready(port)))
        key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                      headers=session, method="POST", body={"name": "empty-tool-result",
                      "client_ref": "empty-tool-result", "scopes": ["requests:submit", "requests:read"]})
        auth = {"Authorization": f"Bearer {key['token']}"}
        anthropic = {"x-api-key": key["token"], "anthropic-version": "2023-06-01"}
        uploaded, _ = call(port, "/v1/assets", 201, method="POST", body=IMAGE, headers={
            **auth, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(IMAGE).hexdigest(),
        })
        asset = uploaded["id"]

        receipts = set()

        def continued(path, auth, key, body, content, *, replay=None):
            before = len(supplier.requests)
            receipt, events = post_stream(port, auth, key, body, path)
            if replay is not None:
                assert (receipt, events) == replay
                assert len(supplier.requests) == before
                return replay
            assert receipt not in receipts
            receipts.add(receipt)
            assert len(supplier.requests) == before + 1
            assert supplier.requests[-1]["messages"][-1]["content"] == content
            if path == "/v1/messages":
                assert events[-1]["type"] == "message_stop"
                assert any(event.get("delta", {}).get("text") == ANSWER for event in events)
            elif path == "/v1/responses":
                assert events[-1]["type"] == "response.completed"
                assert events[-1]["response"]["output"][0]["content"][0]["text"] == ANSWER
            else:
                assert events[-1] == "[DONE]" and events[1]["choices"][0]["delta"]["content"] == ANSWER
            return receipt, events

        path = "/v1/messages"
        user = {"role": "user", "content": [
            {"type": "image", "source": {"type": "file", "file_id": asset}}, {"type": "text", "text": PROMPT},
        ]}
        function = TOOL["function"]
        start = {"model": MODEL, "max_tokens": 128, "stream": True, "messages": [user],
                 "tools": [{"name": function["name"], "input_schema": function["parameters"]}]}
        first_id, first = post_stream(port, anthropic, "empty-first-anthropic", start, path)
        receipts.add(first_id)
        block = next(event["content_block"] for event in first if event["type"] == "content_block_start")
        fragments = [event["delta"]["partial_json"] for event in first
                     if event.get("delta", {}).get("type") == "input_json_delta"]
        assert block["type"] == "tool_use" and json.loads("".join(fragments)) == {"x": 0}
        assistant = {"role": "assistant", "content": [dict(block, input={"x": 0})]}
        output = {"type": "tool_result", "tool_use_id": block["id"]}
        replay = None
        for content in [{}, {"content": ""}, {"content": []}]:
            followup = dict(start, messages=[user, assistant, {"role": "user", "content": [{**output, **content}]}])
            replay = continued(path, anthropic, "empty-messages-result", followup, "", replay=replay)
        failed = dict(start, messages=[user, assistant, {"role": "user", "content": [dict(output, is_error=True)]}])
        continued(path, anthropic, "messages-error-no-text", failed, "Tool execution failed.\n")
        positive = dict(start, messages=[user, assistant, {"role": "user", "content": [dict(output, content="blue")]}])
        continued(path, anthropic, "messages-string-control", positive, "blue")

        path = "/v1/responses"
        user = {"role": "user", "content": [{"type": "input_image", "file_id": asset},
                                               {"type": "input_text", "text": PROMPT}]}
        start = {"model": MODEL, "stream": True, "input": [user], "tools": [{"type": "function", **function}]}
        first_id, first = post_stream(port, auth, "empty-first-responses", start, path)
        receipts.add(first_id)
        tool, = first[-1]["response"]["output"]
        assert tool["type"] == "function_call" and json.loads(tool["arguments"]) == {"x": 0}
        output = {"type": "function_call_output", "call_id": tool["call_id"]}
        replay = None
        for payload in ["", []]:
            followup = dict(start, input=[user, tool, dict(output, output=payload)])
            replay = continued(path, auth, "empty-responses-result", followup, "", replay=replay)
        typed = [{"type": "input_text", "text": part["text"]} for part in PARTS]
        followup = dict(start, input=[user, tool, dict(output, output=typed)])
        continued(path, auth, "responses-text-blocks", followup, PARTS)
        positive = dict(start, input=[user, tool, dict(output, output="blue")])
        continued(path, auth, "responses-string-control", positive, "blue")

        sibling, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                          headers=session, method="POST", body={"name": "empty-tool-sibling",
                          "client_ref": "empty-tool-sibling", "scopes": ["requests:submit", "requests:read"]})
        before = len(supplier.requests)
        call(port, path, 404, method="POST", headers={"Authorization": f"Bearer {sibling['token']}"}, body=followup)
        media = dict(start, input=[user, tool, dict(output, output=[{"type": "input_image", "file_id": asset}])])
        call(port, path, 400, method="POST", headers=auth, body=media)
        assert len(supplier.requests) == before

        path = "/v1/chat/completions"
        user = {"role": "user", "content": [
            {"type": "asset", "asset": {"kind": "reference_image", "source": {"type": "upload", "id": asset}}},
            {"type": "text", "text": PROMPT},
        ]}
        start = {"model": MODEL, "stream": True, "messages": [user], "tools": [TOOL]}
        first_id, first = post_stream(port, auth, "empty-first-chat", start, path)
        receipts.add(first_id)
        calls = [call for event in first if isinstance(event, dict)
                 for choice in event["choices"] for call in choice["delta"].get("tool_calls", [])]
        assistant = {"role": "assistant", "content": None, "tool_calls": [{
            "type": calls[0]["type"], "id": calls[0]["id"],
            "function": {"name": calls[0]["function"]["name"],
                         "arguments": "".join(call["function"]["arguments"] for call in calls)},
        }]}
        followup = dict(start, messages=[user, assistant, {"role": "tool", "tool_call_id": calls[0]["id"], "content": ""}])
        continued(path, auth, "empty-chat-result", followup, "")
        followup["messages"][-1]["content"] = "blue"
        continued(path, auth, "chat-string-control", followup, "blue")
        assert len(supplier.requests) == len(receipts) == 11
        for receipt in receipts:
            detail, _ = call(port, f"/v1/requests/{receipt}", 200, headers=auth)
            assert detail["status"] == "succeeded"
        usage, _ = call(port, f"/v1/usage?account_id={account}&project_id={project}&client_ref=empty-tool-result",
                        200, headers=session)
        assert usage["totals"]["requests"] == 11
        print("PASS scoped PNG conversations continued with empty tool returns and retained the string result contract.")
        print("PASS Responses preserved ordered tool text blocks, rejected unsupported media results, and denied sibling scope.")
        print("PASS equivalent empty-result representations replayed the exact receipt and stream without redispatch.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tc-empty-tool-db-") as directory:
        rehearse(args.gateway.resolve(), args.admin.resolve(), Path(directory), verification=verify)
