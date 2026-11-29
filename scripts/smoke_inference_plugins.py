"""Route requests through the released inference plugins and synthetic loopback vendors."""

import argparse
from base64 import b64encode
from contextlib import ExitStack
from datetime import datetime
from hashlib import sha256
import json
from pathlib import Path
import re
from secrets import token_hex
import struct
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import unquote, urlsplit
import wave
from zlib import crc32

from smoke_connector_recovery import fixture_png, wait_for_status
from postgres_tools import postgres_bin
from smoke_workflow_contract import (
    CALLER_CONTEXT, ROOT, call, command, loopback_port, ready, rehearse, service,
)


PLUGINS = ROOT / "plugins/providers/inference"
WORKLOAD = {"kind": "video", "duration_seconds": 5, "aspect_ratio": "16:9", "resolution": "720p"}
IMAGE_SOURCE_LIMIT = 2 * 1024 * 1024
IMAGE_PROMPT_LIMIT = 4_000


def make_media_fixtures(directory, env):
    command("ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=black:s=1280x720:r=2:d=5",
            "-an", "-c:v", "mpeg4", "-threads", "1", "fixture.mp4", cwd=directory, env=env)
    (directory / "fixture.png").write_bytes(fixture_png((35, 95, 210), 1024, 1024))
    source = fixture_png((95, 35, 210), 1024, 1024)
    # Fill a valid ancillary PNG chunk so the source is exactly at the wire contract's byte limit.
    assert source[-8:-4] == b"IEND"
    chunk_size = IMAGE_SOURCE_LIMIT - len(source) - 12
    text = b"Fixture\0".ljust(chunk_size, b"x")
    chunk = struct.pack(">I", len(text)) + b"tEXt" + text + struct.pack(">I", crc32(b"tEXt" + text))
    source = source[:-12] + chunk + source[-12:]
    assert len(source) == IMAGE_SOURCE_LIMIT
    (directory / "edit-source.png").write_bytes(source)
    (directory / "edit-prompt.txt").write_text("Synthetic color edit", encoding="utf-8")
    with wave.open(str(directory / "fixture.wav"), "wb") as audio:
        audio.setparams((1, 2, 8_000, 0, "NONE", "not compressed"))
        audio.writeframes(bytes(5 * 8_000 * 2))
    positions = struct.pack("<9f", 0, 0, 0, 1, 0, 0, 0, 1, 0)
    document = {
        "asset": {"version": "2.0"},
        "buffers": [{"byteLength": len(positions)}],
        "bufferViews": [{"buffer": 0, "byteLength": len(positions), "target": 34962}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                       "min": [0, 0, 0], "max": [1, 1, 0]}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "mode": 4}]}],
        "nodes": [{"mesh": 0}], "scenes": [{"nodes": [0]}], "scene": 0,
    }
    encoded = json.dumps(document, separators=(",", ":")).encode()
    encoded += b" " * (-len(encoded) % 4)
    body = struct.pack("<I4s", len(encoded), b"JSON") + encoded
    body += struct.pack("<I4s", len(positions), b"BIN\0") + positions
    mesh = struct.pack("<4sII", b"glTF", 2, len(body) + 12) + body
    (directory / "fixture.glb").write_bytes(mesh)
    (directory / "broken.glb").write_bytes(mesh[:-1])


def plugin_config(name, file):
    return json.loads((PLUGINS / name / file).read_bytes())


def configure(directory, settings, sites):
    def write(file, data):
        output = directory / file
        output.write_text(json.dumps(data))
        return str(output)

    bindings = []
    offers = []
    for name, offer_id, rate in (("fal", "fal_pixverse_v6", 20_000_000), ("kinovi", "kinovi_sample", 10_000_000)):
        catalog = plugin_config(name, "catalog.example.json")["offers"]
        offer = next(row for row in catalog if row["id"] == offer_id)
        offer["model"] = "fixture_video"
        offer["pricing"]["usd_nanos_per_second"] = rate
        offers.append(offer)
        if name == "fal":
            offers.extend(row for row in catalog if row["id"] in {
                "fal_sample", "fal_stable_audio_25", "fal_meshy_v6_preview", "fal_image_edit_sample",
            })
        bindings.extend({**binding, "origin": sites[name] + "/"}
                        for binding in plugin_config(name, "bindings.example.json")["bindings"])
    text, = plugin_config("openrouter", "catalog.example.json")["offers"]
    chat, = plugin_config("openrouter", "bindings.example.json")["bindings"]
    chat["endpoint"] = sites["openrouter"] + "/v1/chat/completions"
    return dict(settings, TOKENCRAFT_CORE_CATALOG=write("catalog.json", {"version": 1, "offers": [*offers, text]}),
                TOKENCRAFT_CONNECTORS=write("bindings.json", {"version": 1, "bindings": bindings}),
                TOKENCRAFT_LOCAL_CHAT_BINDINGS=write("chat.json", {"version": 1, "bindings": [chat]}))


def verify_fal_media(port, directory, shared, other_client):
    def submit(path, body, key, prompt="Fixture media"):
        return call(port, path, 202, method="POST",
                    headers={**shared, **CALLER_CONTEXT, "x-tokencraft-client-ref": "studio_a", "Idempotency-Key": key},
                    body={**body, "prompt": prompt})[0]

    mesh_request = {"model": "meshy_v6_preview", "task": "text_to_3d"}
    media = [
        ("/v1/image", {"model": "fal_sample", "task": "text_to_image"}, "fixture.png", "image/png",
         "images", {"width": 1024, "height": 1024}),
        ("/v1/audio", {"model": "stable_audio_25", "task": "text_to_music", "duration_seconds": 5},
         "fixture.wav", "audio/wav", "audio", {"duration_ms": 5000, "sample_rate_hz": 8000, "channels": 1}),
        ("/v1/3d", mesh_request, "fixture.glb", "model/gltf-binary",
         "mesh", {"mesh_count": 1, "primitive_count": 1}),
    ]
    pending = [(submit(path, body, "inference-" + field), filename, content_type, field, metadata)
               for path, body, filename, content_type, field, metadata in media]
    for receipt, filename, content_type, field, metadata in pending:
        wait_for_status(port, receipt, shared, "succeeded", 15)
        result, _ = call(port, receipt["status_url"] + "/result", 200, headers=shared)
        output = result["result"][field]
        if field == "images":
            output, = output
        expected = (directory / filename).read_bytes()
        assert {name: output[name] for name in metadata} == metadata
        assert output["content_type"] == content_type
        assert output["artifact"] == {"slot": 0, "byte_length": len(expected), "sha256": sha256(expected).hexdigest()}
        body, headers = call(port, output["url"], 200, headers=shared)
        assert body == expected and headers.get_content_type() == content_type
        assert headers["X-TokenCraft-Content-Sha256"] == output["artifact"]["sha256"]
        call(port, output["url"], 404, headers=other_client)
        trace, _ = call(port, f"/v1/requests/{receipt['id']}/trace", 200, headers=shared)
        attempts = trace["evidence"]["routing"]["attempts"]
        assert [(attempt["provider"], attempt["state"]) for attempt in attempts] == [("fal", "succeeded")]
    print("PASS fal published scoped PNG, PCM WAV, and embedded GLB with the exact bytes and metadata")

    corrupt = submit("/v1/3d", mesh_request, "inference-broken-mesh", prompt="Corrupt mesh fixture")
    request = f"/v1/requests/{corrupt['id']}"
    failed = wait_for_status(port, {"status_url": request}, shared, "failed", 15)
    upstream = failed["upstream"]
    assert upstream["error_code"] == "provider_artifact_invalid"
    assert upstream["queue_state"] == "completed" and upstream["result_observed_at"]
    call(port, request + "/result", 404, headers=shared)
    call(port, request + "/artifacts/0", 404, headers=shared)
    print("PASS corrupted GLB failed validation before any artifact was published")


def query_fixture_database(directory, settings, statement):
    database = urlsplit(settings["DATABASE_URL"])
    assert database.hostname == "127.0.0.1" and database.path == "/postgres"
    env = {"PATH": settings["PATH"], "PGHOST": database.hostname, "PGPORT": str(database.port),
           "PGUSER": unquote(database.username), "PGPASSWORD": unquote(database.password)}
    return command(postgres_bin() / "psql", "-XqAtw", "-d", "postgres", "-v", "ON_ERROR_STOP=1",
                   "-c", statement, cwd=directory, env=env)


def verify_image_edit(port, directory, shared, other_client, session, account, settings, start_worker):
    path = "/v1/image/edits"
    source = (directory / "edit-source.png").read_bytes()
    # A valid JSON string can use six wire bytes for each escaped ASCII control character.
    prefix = "Synthetic color edit "
    prompt = prefix + "\x1f" * (IMAGE_PROMPT_LIMIT - len(prefix))
    (directory / "edit-prompt.txt").write_text(prompt, encoding="utf-8")
    headers = {**shared, "x-tokencraft-client-ref": "studio_a"}
    intent = {
        "input": {"model": "flux_general_edit", "workload": {"kind": "image", "count": 1, "aspect_ratio": "1:1"}},
        "prompt": prompt,
        "source_sha256": sha256(source).hexdigest(),
    }
    models, _ = call(port, "/v1/catalog/models/scoped", 200, headers=shared)
    model = next(row for row in models["models"] if row["id"] == "flux_general_edit")
    assert not model["image"] and "1:1" in model["image_edit_aspect_ratios"]
    call(port, "/v1/image", 404, method="POST", headers=headers, body={
        "model": "flux_general_edit", "task": "text_to_image", "prompt": "Synthetic color edit", "dry_run": True,
    })
    preview, _ = call(port, path, 200, method="POST", body={**intent, "dry_run": True}, headers=headers)
    assert preview["expires_at"] and preview["candidates"][0]["selected"]
    accepted = {**intent, "quote_id": preview["id"], "source_image_base64": b64encode(source).decode()}
    assert len(json.dumps(accepted).encode()) > len(accepted["source_image_base64"]) + 8192
    submit_headers = {**headers, "Idempotency-Key": "studio-image-edit-test"}
    call(port, path, 400, method="POST", body={**intent, "prompt": prompt + "x", "dry_run": True}, headers=headers)
    too_large = source + b"\0"
    call(port, path, 400, method="POST", headers=submit_headers, body={
        **accepted, "source_image_base64": b64encode(too_large).decode(),
        "source_sha256": sha256(too_large).hexdigest(),
    })

    different = (directory / "fixture.png").read_bytes()
    different_bytes = b64encode(different).decode()
    call(port, path, 400, method="POST", body={**accepted, "source_image_base64": different_bytes},
         headers=submit_headers)
    stale, _ = call(port, path, 409, method="POST", body={
        **accepted, "source_image_base64": different_bytes, "source_sha256": sha256(different).hexdigest(),
    }, headers=submit_headers)
    assert stale["error"]["code"] == "quote_stale"
    call(port, path, 409, method="POST", body=accepted,
         headers={**submit_headers, "x-tokencraft-client-ref": "studio_b"})
    sibling, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST",
                      body={"name": "Image edit scope fixture"}, headers=session)
    call(port, f"{path}?account_id={account}&project_id={sibling['id']}", 409, method="POST", body=accepted,
         headers={**session, "Idempotency-Key": "studio-image-edit-test", "x-tokencraft-client-ref": "studio_a"})

    malformed = b"synthetic non-image attachment"
    malformed_intent = {**intent, "source_sha256": sha256(malformed).hexdigest()}
    malformed_quote, _ = call(port, path, 200, method="POST",
                              body={**malformed_intent, "dry_run": True}, headers=headers)
    call(port, path, 400, method="POST", headers=submit_headers, body={
        **malformed_intent, "quote_id": malformed_quote["id"], "source_image_base64": b64encode(malformed).decode(),
    })

    receipt, headers = call(port, path, 202, method="POST", body=accepted, headers=submit_headers)
    replay, _ = call(port, path, 200, method="POST", body=accepted, headers=submit_headers)
    assert receipt == replay and receipt["status_url"] == headers["Location"]
    call(port, path, 409, method="POST", body={**accepted, "prompt": "Changed edit"}, headers=submit_headers)
    request_id = receipt["id"]
    assert re.fullmatch(r"req_[0-9a-z]{26}", request_id)
    encrypted = query_fixture_database(directory, settings, f"""
        SELECT octet_length(encrypted_png) > {len(source)}
            AND sha256(encrypted_png) <> decode('{intent["source_sha256"]}', 'hex')
        FROM gateway_provider_workflow_frames WHERE request_id = '{request_id}'
    """)
    assert encrypted == "t", "The queued source should exist as a sealed attachment"
    payload_fits = query_fixture_database(directory, settings, f"""
        SELECT octet_length(request_payload) BETWEEN 16385 AND 32768
        FROM gateway_provider_runs WHERE request_id = '{request_id}'
    """)
    assert payload_fits == "t", "The escaped prompt should exercise the expanded encrypted job limit"
    start_worker()
    wait_for_status(port, receipt, shared, "succeeded", 20)
    removed = query_fixture_database(directory, settings, f"""
        SELECT NOT EXISTS (SELECT 1 FROM gateway_provider_workflow_frames WHERE request_id = '{request_id}')
    """)
    assert removed == "t", "The source attachment should be removed after provider acknowledgement"
    replay, _ = call(port, path, 200, method="POST", body=accepted, headers=submit_headers)
    assert replay == receipt
    status_url = receipt["status_url"]
    result, _ = call(port, status_url + "/result", 200, headers=shared)
    output, = result["result"]["images"]
    assert call(port, output["url"], 200, headers=shared)[0] == different
    call(port, output["url"], 404, headers=other_client)
    trace, _ = call(port, f"/v1/requests/{receipt['id']}/trace", 200, headers=shared)
    assert trace["evidence"]["routing"]["admitted_offer_id"] == "fal_image_edit_sample"
    assert accepted["source_image_base64"] not in json.dumps(trace)
    current, _ = call(port, f"/v1/requests/{receipt['id']}/route-preview", 200, method="POST", body={}, headers=shared)
    assert current["recorded"]["image_edit"] and current["current"]["image_edit"]
    assert current["current"]["selected_offer_id"] == "fal_image_edit_sample"
    print("PASS maximum-size PNG and escaped prompt survive worker restart, scoped replay, and source cleanup")


def verify_escaped_inference(port, directory, shared, settings):
    def prompt_at_limit(prefix, limit, filename):
        value = prefix + "\x1f" * (limit - len(prefix))
        (directory / filename).write_text(value, encoding="utf-8")
        return value

    image_prompt = prompt_at_limit("Synthetic boundary image ", 4_000, "boundary-image.txt")
    image = {"model": "fal_sample", "task": "text_to_image", "prompt": image_prompt}
    path = "/v1/image"
    preview, _ = call(port, path, 200, method="POST", body={**image, "dry_run": True}, headers=shared)
    assert preview["candidates"][0]["selected"]
    flat, _ = call(port, path, 202, method="POST", body={**image, "quote_id": preview["id"]},
                   headers={**shared, "Idempotency-Key": "image-escaped-flat"})
    wait_for_status(port, flat, shared, "succeeded", 15)
    call(port, path, 400, method="POST", headers=shared,
         body={**image, "prompt": image_prompt + "x", "dry_run": True})

    quote, _ = call(port, "/v1/catalog/quotes/scoped", 200, method="POST", body=preview["input"], headers=shared)
    native = {"quote_id": quote["id"], "input": quote["input"], "image_prompt": image_prompt}
    native_headers = {**shared, "Idempotency-Key": "image-escaped-native"}
    accepted, _ = call(port, "/v1/requests", 202, method="POST", body=native, headers=native_headers)
    replay, _ = call(port, "/v1/model-requests", 200, method="POST", body=native, headers=native_headers)
    assert replay["id"] == accepted["id"] and replay["status_url"].startswith("/v1/model-requests/")
    wait_for_status(port, accepted, shared, "succeeded", 15)
    print("PASS flat and native image submissions preserved the 4,000-byte escaped prompt and the native replay")

    # The existing chat bound counts eight bytes of overhead for each message.
    prompt = prompt_at_limit("Synthetic boundary chat ", 5_992, "boundary-chat.txt")
    chat = {"model": "openrouter_sample", "max_tokens": 32, "messages": [{"role": "user", "content": prompt}]}
    response, headers = call(port, "/v1/chat/completions", 200, method="POST", body=chat,
                             headers={**shared, "Idempotency-Key": "chat-escaped-completion"})
    assert response["choices"][0]["message"]["content"] == "Synthetic chat result"
    chat_id = headers["TokenCraft-Request-Id"]
    response, _ = call(port, "/v1/responses", 200, method="POST", headers={
        **shared, "Idempotency-Key": "chat-escaped-responses",
    }, body={"model": chat["model"], "max_output_tokens": 32, "input": prompt, "store": False})
    assert response["status"] == "completed"
    assert response["output"][0]["content"][0]["text"] == "Synthetic chat result"
    call(port, "/v1/chat/completions", 400, method="POST", body={
        **chat, "messages": [{"role": "user", "content": prompt + "x"}],
    }, headers={**shared, "Idempotency-Key": "chat-escaped-above-limit"})

    # Still reject overlarge serialized bodies, even when the trailing bytes are JSON whitespace.
    beyond_limit = json.dumps(chat).encode().ljust(48 * 1024 + 1)
    call(port, "/v1/chat/completions", 413, method="POST", body=beyond_limit,
         headers={**shared, "Content-Type": "application/json"})
    print("PASS Chat Completions and Responses preserved the escaped input and rejected input and JSON overflow")

    history = f"/v1/requests/{chat_id}/content"
    warm, _ = call(port, history, 200, headers=shared)
    assert warm["phase"] == "available" and warm["input"]["messages"] == chat["messages"]
    assert re.fullmatch(r"req_[0-9a-z]{26}", chat_id)
    query_fixture_database(directory, settings, f"""
        UPDATE gateway_content_history SET archive_at = clock_timestamp() - interval '1 second'
        WHERE request_id = '{chat_id}'
    """)
    deadline = monotonic() + 15
    while monotonic() < deadline:
        record, _ = call(port, history, 200, headers=shared)
        if record["phase"] == "archived":
            break
        sleep(0.1)
    else:
        raise AssertionError("The expanded chat input was not archived")
    restored, _ = call(port, history + "/retrieve", 200, method="POST", headers=shared)
    assert restored["input"]["messages"] == chat["messages"]
    assert restored["result"] == warm["result"]
    print("PASS the same large chat input and result were readable before and after archival")


def verify(gateway, directory, settings, session, account, project):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    plugin_env = {key: settings[key] for key in ("PATH", "LANG")}
    tokens = {name: token_hex(32) for name in (
        "TOKENCRAFT_CONNECTOR_TOKEN_FAL", "TOKENCRAFT_CONNECTOR_TOKEN_KINOVI", "TOKENCRAFT_LOCAL_CHAT_KEY_OPENROUTER",
    )}
    make_media_fixtures(directory, plugin_env)
    video = (directory / "fixture.mp4").read_bytes()
    addresses = directory / "addresses.json"
    with ExitStack() as apps:
        apps.enter_context(service("plugins", ["node", ROOT / "scripts/inference_plugin_fixture.mjs"],
                                   directory, {**plugin_env, **tokens}, addresses.is_file))
        sites = json.loads(addresses.read_bytes())
        supplier_port = urlsplit(sites["supplier"]).port
        content_archive = directory / "content-archive"
        content_archive.mkdir(mode=0o700)
        settings = configure(directory, {**settings, **tokens, "TOKENCRAFT_CONTENT_ARCHIVE_DIR": str(content_archive)}, sites)
        worker = dict(settings, API_GATEWAY_PORT=str(worker_port), TOKENCRAFT_PROCESS_ROLE="worker")
        apps.enter_context(service("plugin-api", [gateway], directory, settings, lambda: ready(port)))
        workers = apps.enter_context(ExitStack())

        def start_worker():
            workers.enter_context(service("plugin-worker", [gateway], directory, worker, lambda: ready(worker_port)))

        start_worker()

        def create_key(client=None):
            body = {"name": "Inference fixture", "scopes": ["requests:read", "usage:read"]}
            if client is None:
                body["scopes"].append("requests:submit")
            else:
                body["client_ref"] = client
            key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                          headers=session, method="POST", body=body)
            return {"Authorization": "Bearer " + key["token"]}

        shared, client_b = create_key(), create_key("studio_b")

        def quote(client, providers=None):
            body = {"model": "fixture_video", "workload": WORKLOAD}
            if providers is not None:
                body["preferred_providers"] = providers
            return call(port, f"/v1/quotes/scoped?client_ref={client}", 200, method="POST",
                        body=body, headers=shared)[0]

        def submit(quoted, client, key, *, prompt="Synthetic provider selection", expected=202):
            return call(port, "/v1/requests", expected, method="POST",
                        headers={**shared, **CALLER_CONTEXT, "Idempotency-Key": key},
                        body={"quote_id": quoted["id"], "input": quoted["input"],
                              "client_ref": client, "video_prompt": prompt})[0]

        def read_routing(status_url):
            trace, _ = call(port, status_url + "/trace", 200, headers=shared)
            return trace["evidence"]["routing"]

        def check_video(receipt, provider, offer):
            wait_for_status(port, receipt, shared, "succeeded", 15)
            status_url = receipt["status_url"]
            result, _ = call(port, status_url + "/result", 200, headers=shared)
            output = result["result"].get("video") or result["result"]["videos"][0]
            assert call(port, output["url"], 200, headers=shared)[0] == video
            routing = read_routing(status_url)
            assert routing["admitted_offer_id"] == offer
            assert [(entry["provider"], entry["state"]) for entry in routing["attempts"]] == [(provider, "succeeded")]

        lowest = quote("studio_a")
        assert lowest["selected_offer_id"] == "kinovi_sample"
        assert {row["provider"]: row["estimated_usd_nanos"] for row in lowest["candidates"]} == {
            "kinovi": 50_000_000, "fal": 100_000_000,
        }
        first = submit(lowest, "studio_a", "inference-kinovi")
        check_video(first, "kinovi", "kinovi_sample")
        preferred = quote("studio_b", ["fal"])
        assert preferred["selected_offer_id"] == "fal_pixverse_v6"
        second = submit(preferred, "studio_b", "inference-fal")
        check_video(second, "fal", "fal_pixverse_v6")
        backoffs, _ = call(supplier_port, "/read-backoff", 200)
        assert set(backoffs) == {"fal_artifact", "kinovi_status"}
        for operation, timing in backoffs.items():
            assert timing["retriedAt"] + 50 >= timing["retryAt"], f"{operation} retried before the vendor's hint"
        print("PASS the fal artifact and Kinovi status delays propagated through their plugins and the gateway")
        assert submit(lowest, "studio_a", "inference-kinovi", expected=200)["id"] == first["id"]
        print("PASS lowest price, provider preference, receipt replay, exact video bytes, and pinned traces")

        page, _ = call(port, "/v1/requests?client_ref=studio_a", 200, headers=shared)
        assert [request["id"] for request in page["requests"]] == [first["id"]]
        call(port, first["status_url"] + "/trace", 404, headers=client_b)
        call(port, second["status_url"] + "/trace", 200, headers=client_b)
        usage, _ = call(port, "/v1/usage?client_ref=studio_a", 200, headers=shared)
        assert usage["totals"]["estimated_usd_nanos"] == "50000000"
        assert usage["totals"]["provider_charges"] == [
            {"provider": "kinovi", "unit": "credit", "quantity": "2.17", "observations": 1},
        ]
        def chat(message, key, *, stream=False):
            return call(port, "/v1/chat/completions", 200, method="POST",
                        headers={**shared, **CALLER_CONTEXT, "Idempotency-Key": key},
                        body={"model": "openrouter_sample", "max_tokens": 32, "stream": stream,
                              "messages": [{"role": "user", "content": message}]})

        reply, headers = chat("Fixture text", "inference-openrouter")
        assert reply["choices"][0]["message"]["content"] == "Synthetic chat result"
        assert (reply["usage"]["prompt_tokens"], reply["usage"]["completion_tokens"]) == (12, 5)
        routing = read_routing(f"/v1/requests/{headers['TokenCraft-Request-Id']}")
        assert routing["admitted_offer_id"] == "openrouter_sample"
        assert routing["downstream"] == {"status": "reported", "provider": "fixture upstream"}
        reply, headers = chat("Unstructured supplier metadata", "inference-openrouter-metadata")
        assert reply["choices"][0]["message"]["content"] == "Synthetic chat result"
        assert "downstream" not in read_routing(f"/v1/requests/{headers['TokenCraft-Request-Id']}")
        stream, headers = chat("Fixture stream", "inference-openrouter-stream", stream=True)
        assert b"Synthetic chat result" in stream and b"data: [DONE]" in stream
        status_url = f"/v1/requests/{headers['TokenCraft-Request-Id']}"
        result = wait_for_status(port, {"status_url": status_url}, shared, "succeeded", 10)
        assert result["upstream"]["reported_provider"] == "fixture upstream"
        assert read_routing(status_url)["downstream"] == routing["downstream"]
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 1, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 0}
        print("PASS client-scoped usage, Kinovi credits, and validated OpenRouter provider lineage and chat usage")

        throttled = submit(quote("studio_b"), "studio_b", "inference-throttle", prompt="Throttle fixture")
        failed = wait_for_status(port, throttled, shared, "failed", 15)
        assert failed["upstream"]["error_code"] == "provider_rate_limited"
        available = quote("studio_b")
        assert available["selected_offer_id"] == "fal_pixverse_v6"
        timing = call(supplier_port, "/read-backoff", 200)[0]["kinovi_submit"]
        assert timing["retriedAt"] + 50 >= timing["retryAt"], "Kinovi retried before the supplier's submit delay"
        cooling = next(row for row in available["candidates"] if row["provider"] == "kinovi")
        assert cooling["reason"] == "queue_cooling_down"
        assert datetime.fromisoformat(cooling["available_after"]).timestamp() * 1000 >= timing["cooldownUntil"] - 50
        attempts = read_routing(throttled["status_url"])["attempts"]
        assert [(entry["offer_id"], entry["state"]) for entry in attempts] == [
            ("kinovi_sample", "rate_limited"), ("kinovi_sample", "failed"),
        ]
        check_video(submit(available, "studio_b", "inference-failover"), "fal", "fal_pixverse_v6")
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 2, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2}
        print("PASS Kinovi waited for the submit hint, retried once, and a fresh quote used fal during the longer cooldown")
        verify_fal_media(port, directory, shared, client_b)
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 6, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2}
        workers.close()
        verify_image_edit(port, directory, shared, client_b, session, account, settings, start_worker)
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 7, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2}
        verify_escaped_inference(port, directory, shared, settings)
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 9, "kinovi": 1, "openrouter": 5, "kinovi_throttles": 2}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-inference-plugins-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)


if __name__ == "__main__":
    main()
