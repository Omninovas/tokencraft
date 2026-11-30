"""Verify tool choice enforcement after a provider returns a complete response."""

import argparse
from contextlib import ExitStack
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from smoke_cell_faults import serve
from smoke_connector_recovery import wait_for_status
from smoke_multimodal_chat import Fixture, configured_capabilities, post_stream, TOOL, USAGE
from smoke_provider_throttle import database_fixture
from smoke_stream_failover import MODEL
from smoke_workflow_contract import HOST, call, loopback_port, ready, rehearse, service


ALTERNATE = "fixture-tool-alternate"
NAMED = {"type": "function", "function": {"name": TOOL["function"]["name"]}}
TEXT = "The palette is blue."
MALFORMED_PROMPT = "Return a tool call with the fixture's invalid arguments."
REPORT = (USAGE["prompt_tokens"], USAGE["completion_tokens"])


class Supplier(Fixture):
    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        assert request["model"] == MODEL and request["tools"] == [TOOL]
        assert request["tool_choice"] in ["required", NAMED]
        prompt = request["messages"][0]["content"]
        reason = {"Stop at the token limit.": "length", "Refuse this response.": "content_filter"}.get(
            prompt, "stop",
        )
        self.send_response(200)
        if request["stream"]:
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if prompt == MALFORMED_PROMPT:
                reason = "tool_calls"
                self.frame({"tool_calls": [{"index": 0, "id": "call_invalid_fixture", "type": "function",
                                            "function": {"name": TOOL["function"]["name"], "arguments": "[]"}}]})
            else:
                self.frame({"content": TEXT})
            self.frame({}, reason)
            self.frame(None, usage=USAGE)
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        else:
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({
                "id": "forced-tool-buffered", "model": MODEL, "usage": USAGE,
                "choices": [{"index": 0, "finish_reason": reason,
                             "message": {"role": "assistant", "content": TEXT}}],
            }).encode())


def add_alternate(env, supplier_port):
    catalog = Path(env["TOKENCRAFT_CORE_CATALOG"])
    profile = json.loads(catalog.read_text())
    primary = next(offer for offer in profile["offers"] if offer["id"] == MODEL)
    profile["offers"].append(dict(primary, id=ALTERNATE, local_binding=ALTERNATE))
    catalog.write_text(json.dumps(profile))
    bindings = Path(env["TOKENCRAFT_LOCAL_CHAT_BINDINGS"])
    profile = json.loads(bindings.read_text())
    profile["bindings"].append({
        "name": ALTERNATE, "endpoint": f"http://{HOST}:{supplier_port}/v1/chat/completions",
    })
    bindings.write_text(json.dumps(profile))


def verify(gateway, directory, settings, session, account, project):
    _, _, query = database_fixture(directory, settings)
    with ExitStack() as stack:
        primary = stack.enter_context(serve(ThreadingHTTPServer((HOST, 0), Supplier)))
        alternate = stack.enter_context(serve(ThreadingHTTPServer((HOST, 0), Supplier)))
        primary.requests, alternate.requests = [], []
        port = loopback_port()
        env = dict(settings, **configured_capabilities(directory, primary.server_port),
                   TOKENCRAFT_PROCESS_ROLE="combined", API_GATEWAY_PORT=str(port))
        add_alternate(env, alternate.server_port)
        stack.enter_context(service("forced-chat-tool", [gateway], directory, env, lambda: ready(port)))
        key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                      headers=session, method="POST", body={
                          "name": "forced-chat-tool", "client_ref": "forced-chat-tool",
                          "scopes": ["requests:submit", "requests:read"],
                      })
        auth = {"Authorization": "Bearer " + key["token"]}
        response_tool = {"type": "function", **TOOL["function"]}
        response_choice = {"type": "function", "name": TOOL["function"]["name"]}
        prompt = "Use the required palette tool."

        responses = {"model": MODEL, "input": prompt, "stream": True,
                     "tools": [response_tool], "tool_choice": response_choice}
        path = "/v1/responses"
        stream_id, events = post_stream(port, auth, "forced-response-stream", responses, path)
        assert events[-1]["type"] == "error" and events[-1]["code"] == "provider_failed"
        assert not any(event["type"] == "response.completed" for event in events)
        assert post_stream(port, auth, "forced-response-stream", responses, path) == (stream_id, events)

        messages = [{"role": "user", "content": prompt}]
        chat = {"model": MODEL, "messages": messages, "tools": [TOOL], "tool_choice": "required"}
        headers = {**auth, "Idempotency-Key": "forced-chat-buffered"}
        error, receipt = call(port, "/v1/chat/completions", 502, method="POST", headers=headers, body=chat)
        assert error["error"]["code"] == "provider_failed"
        assert receipt["Location"].endswith(receipt["TokenCraft-Request-Id"])
        again, replay = call(port, "/v1/chat/completions", 502, method="POST", headers=headers, body=chat)
        assert again == error and replay["Location"] == receipt["Location"]
        before_signed = (len(primary.requests), len(alternate.requests))
        assert sum(before_signed) == 2

        quote, _ = call(port, f"/v1/quotes/scoped?pinned_offer_id={MODEL}", 200, method="POST",
                        headers=auth, body={
                            "model": MODEL, "fallback_offer_ids": [ALTERNATE],
                            "operation": {"kind": "chat", "features": ["text_output", "tool_calls"]},
                            "workload": {"kind": "text", "max_input_tokens": 1024, "max_output_tokens": 64},
                        })
        assert quote["input"]["fallback_offer_ids"] == [ALTERNATE]
        native = {"quote_id": quote["id"], "input": quote["input"], "pinned_offer_id": MODEL, "messages": messages,
                  "chat_parameters": {"tools": [TOOL], "tool_choice": "required"}}
        headers = {**auth, "Idempotency-Key": "forced-chat-signed-fallback"}
        accepted, _ = call(port, "/v1/requests", 202, method="POST", headers=headers, body=native)
        wait_for_status(port, accepted, auth, "failed", 8)
        again, _ = call(port, "/v1/requests", 200, method="POST", headers=headers, body=native)
        assert again["id"] == accepted["id"]
        trace, _ = call(port, accepted["status_url"] + "/trace", 200, headers=auth)
        attempt, = trace["evidence"]["routing"]["attempts"]
        assert attempt["offer_id"] == MODEL and attempt["state"] == "failed"
        assert (len(primary.requests), len(alternate.requests)) == (before_signed[0] + 1, before_signed[1])

        for request_id in [stream_id, receipt["TokenCraft-Request-Id"], accepted["id"]]:
            assert query(
                "SELECT p.error_code, p.finish_reason, p.upstream_handle IS NOT NULL, "
                "u.source, u.input_tokens, u.output_tokens, u.output_count, p.response_payload IS NULL "
                "FROM gateway_provider_runs p JOIN gateway_usage_observations u USING (request_id) "
                "WHERE p.request_id = :'request_id'", request_id=request_id,
            ) == f"provider_required_tool_missing|stop|t|local_chat_report|{REPORT[0]}|{REPORT[1]}|0|t"

        totals, _ = call(
            port, f"/v1/usage?account_id={account}&project_id={project}&client_ref=forced-chat-tool",
            200, headers=session,
        )
        totals = totals["totals"]
        assert (totals["requests"], totals["failed"], totals["completed_outputs"]) == (3, 3, 0)
        assert (totals["provider_input_tokens"], totals["provider_output_tokens"]) == (
            3 * REPORT[0], 3 * REPORT[1],
        )

        for output_count, input_tokens in [(0, None), (-1, REPORT[0])]:
            try:
                query(
                    "BEGIN; "
                    "INSERT INTO gateway_usage_observations "
                    "(account_id, request_id, attempt_number, source, output_count, reported_at, input_tokens) "
                    "VALUES (:'account', :'request_id', 2, 'local_chat_report', :'count'::smallint, "
                    "clock_timestamp(), NULLIF(:'tokens', '')::integer); "
                    "ROLLBACK",
                    account=account, request_id=accepted["id"], count=output_count,
                    tokens=input_tokens if input_tokens is not None else "",
                )
            except RuntimeError as error:
                assert "gateway_usage_observations_output_count_check" in str(error)
            else:
                raise AssertionError("Invalid supplier observation passed the output count constraint")

        incomplete_id, events = post_stream(port, auth, "forced-tool-length",
                                            dict(responses, input="Stop at the token limit."), path)
        assert events[-1]["type"] == "response.incomplete"
        assert events[-1]["response"]["incomplete_details"]["reason"] == "max_output_tokens"
        length, _ = call(port, f"/v1/requests/{incomplete_id}", 200, headers=auth)
        assert length["status"] == "succeeded"
        anthropic = {"x-api-key": key["token"], "anthropic-version": "2023-06-01"}
        message_request = {
            "model": MODEL, "max_tokens": 64, "tool_choice": {"type": "any"},
            "messages": [{"role": "user", "content": "Refuse this response."}],
            "tools": [{"name": TOOL["function"]["name"], "input_schema": TOOL["function"]["parameters"]}],
        }
        refusal, _ = call(port, "/v1/messages", 200, method="POST",
                         headers={**anthropic, "Idempotency-Key": "forced-tool-filter"}, body=message_request)
        assert refusal["stop_reason"] == "refusal"

        malformed_key = "forced-tool-invalid-arguments"
        malformed_messages = [{"role": "user", "content": MALFORMED_PROMPT}]
        malformed_request = dict(message_request, messages=malformed_messages, stream=True)
        malformed_id, events = post_stream(port, anthropic, malformed_key, malformed_request, "/v1/messages")
        assert events[-1] == {
            "type": "error",
            "request_id": malformed_id,
            "error": {"type": "api_error", "message": "The provider returned invalid tool arguments."},
        }
        assert not any(event["type"] == "message_stop" for event in events)
        assert post_stream(port, anthropic, malformed_key, malformed_request, "/v1/messages") == (malformed_id, events)
        chat_id, chat_events = post_stream(port, auth, malformed_key, dict(
            chat, messages=malformed_messages, stream=True, max_tokens=64,
        ))
        assert chat_id == malformed_id and chat_events[-1] == "[DONE]"
        assert any(choice["delta"]["tool_calls"][0]["function"]["arguments"] == "[]"
                   for event in chat_events[:-1] for choice in event["choices"] if "tool_calls" in choice["delta"])
        assert len(primary.requests) + len(alternate.requests) == 6
        print("PASS missing forced calls failed with original receipts and observed usage, without fallback")
        print("PASS usage preserved reported tokens with zero completed outputs and rejected invalid counts")
        print("PASS forced-tool truncation and refusal kept their compatible terminal shapes")
        print("PASS malformed tool output preserved the receipt in Messages and raw arguments on Chat replay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-forced-tool-") as directory:
        rehearse(args.gateway.resolve(), args.admin.resolve(), Path(directory), verification=verify)
