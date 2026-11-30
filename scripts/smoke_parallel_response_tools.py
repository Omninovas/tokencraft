"""Verify scoped media across parallel Responses tool calls and their continuation."""

import argparse
import base64
from contextlib import ExitStack
from hashlib import sha256
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from smoke_cell_faults import serve
from smoke_multimodal_chat import Fixture, configured_capabilities, PNG, post_stream, USAGE
from smoke_stream_failover import MODEL
from smoke_workflow_contract import HOST, call, loopback_port, ready, rehearse, service


IMAGE = base64.b64decode(PNG)
PROMPT = "Run two tools on the private frame."
SEPARATE_TURNS = "Use the tools in two turns on the private frame."
ANSWER = "Both tool results were received."
FNS = [
    {"name": "sample_palette", "parameters": {"type": "object", "properties": {"x": {"type": "integer"}}}},
    {"name": "classify_frame", "parameters": {"type": "object", "properties": {"frame": {"type": "integer"}}}},
]
CHAT_TOOLS = [{"type": "function", "function": function} for function in FNS]
IDS = ["call_palette", "call_frame"]
ARGUMENTS = [{"x": 0}, {"frame": 1}]
RESULTS = ["blue", "opening frame"]


class Provider(Fixture):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        assert self.path == "/v1/chat/completions" and request["model"] == MODEL
        assert request["tools"] == CHAT_TOOLS and request["stream"]
        user, *continuation = request["messages"]
        image, prompt = user["content"]
        assert user["role"] == "user" and image["type"] == "image_url"
        assert prompt["text"] in (PROMPT, SEPARATE_TURNS)
        assert image["image_url"]["url"] == "data:image/png;base64," + PNG
        if continuation:
            assert request["tool_choice"] == "none"
            shape = [(message["role"], [call["id"] for call in message.get("tool_calls", [])],
                      message.get("tool_call_id")) for message in continuation]
            if prompt["text"] == SEPARATE_TURNS:
                expected = [item for call_id in IDS
                            for item in [("assistant", [call_id], None), ("tool", [], call_id)]]
            else:
                expected = [("assistant", IDS, None), ("tool", [], IDS[0]), ("tool", [], IDS[1])]
            if shape != expected:
                message = {"error": {"message": "A single assistant tool-call turn must precede both tool results."}}
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps(message).encode())
                return
            assert [message["content"] for message in continuation if message["role"] == "tool"] == RESULTS
            assert [json.loads(call["function"]["arguments"]) for message in continuation
                    for call in message.get("tool_calls", [])] == ARGUMENTS
        else:
            assert request["tool_choice"] == "required" and request["parallel_tool_calls"]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if continuation:
            self.frame({"content": ANSWER})
            self.frame({}, "stop")
        else:
            self.frame({"tool_calls": [
                {"index": index, "id": call_id, "type": "function",
                 "function": {"name": FNS[index]["name"], "arguments": json.dumps(ARGUMENTS[index])}}
                for index, call_id in enumerate(IDS)
            ]})
            self.frame({}, "tool_calls")
        self.frame(None, usage=USAGE)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def verify(gateway, directory, settings, session, account, project):
    with ExitStack() as stack:
        supplier = stack.enter_context(serve(ThreadingHTTPServer((HOST, 0), Provider)))
        supplier.requests = []
        port = loopback_port()
        env = dict(settings, **configured_capabilities(directory, supplier.server_port),
                   TOKENCRAFT_PROCESS_ROLE="combined", API_GATEWAY_PORT=str(port))
        stack.enter_context(service("parallel-responses-tools", [gateway], directory, env, lambda: ready(port)))

        def api_key(name):
            key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201, headers=session,
                          method="POST", body={"name": name, "client_ref": name,
                                               "scopes": ["requests:submit", "requests:read"]})
            return {"Authorization": "Bearer " + key["token"]}

        auth, sibling = api_key("parallel-asset-owner"), api_key("parallel-asset-sibling")
        asset, _ = call(port, "/v1/assets", 201, method="POST", body=IMAGE,
                        headers={**auth, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(IMAGE).hexdigest()})
        response_user = {"role": "user", "content": [{"type": "input_image", "file_id": asset["id"]},
                                                       {"type": "input_text", "text": PROMPT}]}
        body = {"model": MODEL, "input": [response_user], "stream": True, "tool_choice": "required",
                "parallel_tool_calls": True, "tools": [{"type": "function", **function} for function in FNS]}
        path = "/v1/responses"
        call(port, path, 404, method="POST", headers=sibling, body=body)
        assert supplier.requests == []
        first_id, first = post_stream(port, auth, "parallel-first-turn", body, path)
        assert first[-1]["type"] == "response.completed"
        calls = first[-1]["response"]["output"]
        assert [item["call_id"] for item in calls] == IDS and [json.loads(item["arguments"]) for item in calls] == ARGUMENTS
        assert post_stream(port, auth, "parallel-first-turn", body, path) == (first_id, first)
        result_items = [{"type": "function_call_output", "call_id": call_id, "output": result}
                        for call_id, result in zip(IDS, RESULTS, strict=True)]
        followup = dict(body, input=[response_user, *calls, *result_items], tool_choice="none")
        call(port, path, 404, method="POST", headers=sibling, body=followup)
        assert len(supplier.requests) == 1
        second_id, second = post_stream(port, auth, "parallel-followup", followup, path)
        assert second_id != first_id
        assert second[-1]["type"] == "response.completed", second[-1]
        assert second[-1]["response"]["output"][0]["content"][0]["text"] == ANSWER
        assert post_stream(port, auth, "parallel-followup", followup, path) == (second_id, second)
        assert len(supplier.requests) == 2

        sequential_user = {"role": "user", "content": [response_user["content"][0],
                                                         {"type": "input_text", "text": SEPARATE_TURNS}]}
        interleaved = [item for pair in zip(calls, result_items, strict=True) for item in pair]
        sequential = dict(followup, input=[sequential_user, *interleaved])
        third_id, third = post_stream(port, auth, "intervening-tool-result", sequential, path)
        assert third[-1]["type"] == "response.completed", third[-1]
        assert third[-1]["response"]["output"][0]["content"][0]["text"] == ANSWER
        assert len(supplier.requests) == 3
        for request_id in [first_id, second_id, third_id]:
            record, _ = call(port, f"/v1/requests/{request_id}", 200, headers=auth)
            assert record["status"] == "succeeded"
        usage, _ = call(port, f"/v1/usage?account_id={account}&project_id={project}&client_ref=parallel-asset-owner",
                        200, headers=session)
        assert usage["totals"]["requests"] == 3
        print("PASS Responses grouped both returned calls with the scoped PNG, replayed original receipts, and denied sibling access")
        print("PASS an intervening tool result preserved separate assistant turns")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tc-parallel-responses-db-") as directory:
        rehearse(args.gateway.resolve(), args.admin.resolve(), Path(directory), verification=verify)
