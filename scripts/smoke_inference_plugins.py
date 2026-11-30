"""Route requests through the released inference plugins and synthetic loopback vendors."""

import argparse
from base64 import b64encode
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from datetime import datetime
from hashlib import sha256
import json
from pathlib import Path
import re
from secrets import token_hex
import struct
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import unquote, urlsplit
import wave
from zlib import crc32

from smoke_cell_faults import eventually
from smoke_connector_recovery import fixture_png, wait_for_status
from smoke_multimodal_chat import post_stream
from smoke_provider_credentials import credential_denial_while_waiting, credential_fixture_database
from postgres_tools import postgres_bin
from smoke_workflow_contract import (
    CALLER_CONTEXT, ROOT, assert_private_response, call, command, loopback_port, ready, rehearse, service, wait_for_run,
)


PLUGINS = ROOT / "plugins/providers/inference"
MEDIA_TOOLS = ROOT / "plugins/tools/media"
WORKLOAD = {"kind": "video", "duration_seconds": 5, "aspect_ratio": "16:9", "resolution": "720p"}
STYLED_ALTERNATE = "fal_pixverse_v6_styled_alternate"
IMAGE_SOURCE_LIMIT = 2 * 1024 * 1024
IMAGE_PROMPT_LIMIT = 4_000


def make_media_fixtures(directory, env):
    command("ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=black:s=1280x720:r=2:d=5",
            "-an", "-c:v", "mpeg4", "-threads", "1", "fixture.mp4", cwd=directory, env=env)
    (directory / "fixture.png").write_bytes(fixture_png((35, 95, 210), 1024, 1024))
    (directory / "mask.png").write_bytes(fixture_png((255, 255, 255), 1024, 1024))
    source = (ROOT / "frontend/public/cdn/samples/google_nano_banana_2/edit-season-in.png").read_bytes()
    assert len(b64encode(source)) > 65_536
    (directory / "edit-source.png").write_bytes(source)
    source = fixture_png((95, 35, 210), 1024, 1024)
    # Fill a valid ancillary PNG chunk so the source is exactly at the wire contract's byte limit.
    assert source[-8:-4] == b"IEND"
    chunk_size = IMAGE_SOURCE_LIMIT - len(source) - 12
    text = b"Fixture\0".ljust(chunk_size, b"x")
    chunk = struct.pack(">I", len(text)) + b"tEXt" + text + struct.pack(">I", crc32(b"tEXt" + text))
    source = source[:-12] + chunk + source[-12:]
    assert len(source) == IMAGE_SOURCE_LIMIT
    (directory / "legacy-edit-source.png").write_bytes(source)
    (directory / "edit-prompt.txt").write_text("Synthetic color edit", encoding="utf-8")
    # The studio audio tool emits 48 kHz PCM. Use a short reference so the
    # tool output stays under the chat adapter's 384 KiB per-asset bound.
    for name, seconds in (("fixture.wav", 5), ("workflow-reference.wav", 2)):
        with wave.open(str(directory / name), "wb") as audio:
            audio.setparams((1, 2, 8_000, 0, "NONE", "not compressed"))
            audio.writeframes(bytes(seconds * 8_000 * 2))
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


def fixture_document():
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 40] >>",
    ]
    pdf = bytearray(b"%PDF-1.4\n")
    offsets = []
    for index, content in enumerate(objects, 1):
        offsets.append(len(pdf))
        pdf.extend(f"{index} 0 obj\n".encode() + content + b"\nendobj\n")
    xref = len(pdf)
    pdf.extend(b"xref\n0 4\n0000000000 65535 f \n")
    for offset in offsets:
        pdf.extend(f"{offset:010d} 00000 n \n".encode())
    pdf.extend(f"trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode())
    return pdf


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
            offers.append({**offer, "model": "fixture_workflow_video", "id": "fixture_workflow_video",
                           "pricing": {**offer["pricing"], "usd_nanos_per_second": 0}})
            offers.extend(row for row in catalog if row["id"] in {
                "fal_sample", "fal_stable_audio_25", "fal_meshy_v6_preview", "fal_image_edit_sample", "fal_flux_fill_masked_edit",
            })
            framed = next(row for row in catalog if row["id"] == "fal_pixverse_v6_image_to_video")
            offers.append({**framed, "model": "fixture_video"})
            capability, = framed["capabilities"]
            offers.append({
                **framed, "id": "fixture_workflow_sized_frame", "model": "fixture_workflow_sized_frame",
                "capabilities": [{**capability, "inputs": {
                    "first_frame": {**capability["inputs"]["first_frame"], "dimensions": [
                        {"width": 1024, "height": 1024},
                    ]},
                }}],
            })
            offers.append({
                **framed, "id": STYLED_ALTERNATE, "model": "fixture_video", "local_binding": "fal_styled_alternate",
                "pricing": {**framed["pricing"], "usd_nanos_per_second": 1},
            })
            transition = next(row for row in catalog if row["id"] == "fal_pixverse_v6_transition")
            offers.append({**transition, "model": "fixture_transition"})
            generation = next(row for row in catalog if row["id"] == "fal_sample")
            edit = next(row for row in catalog if row["id"] == "fal_image_edit_sample")
            fill = next(row for row in catalog if row["id"] == "fal_flux_fill_masked_edit")
            for row, tag, pricing in (
                (generation, "generate", {"aspect_ratios": ["4:3"]}),
                (edit, "edit", {"aspect_ratios": ["4:3"]}),
                (fill, "masked_edit", {}),
                (offer, "text_video", {"aspect_ratios": ["9:16"], "resolution": "1080p", "durations_seconds": [10]}),
                (framed, "image_video", {}),
            ):
                offers.append({
                    **row, "model": "fixture_operation_workloads", "id": f"fixture_workload_{tag}",
                    "pricing": {**row["pricing"], **pricing},
                })
        bindings.extend({**binding, "origin": sites[name] + "/"}
                        for binding in plugin_config(name, "bindings.example.json")["bindings"])
    frame_binding = next(binding for binding in bindings if binding["name"] == "fal_image_to_video")
    bindings.append({**frame_binding, "name": "fal_styled_alternate", "origin": sites["falAlternate"] + "/"})
    text, = plugin_config("openrouter", "catalog.example.json")["offers"]
    multimodal = {
        **text, "model": "fixture_workflow_chat", "id": "fixture_workflow_chat",
        "capabilities": [{
            "kind": "chat", "features": ["text_output"], "output": {"formats": ["json"]},
            "inputs": {
                kind: {"media_types": [mime], "min_count": 1, "max_count": 1, "max_bytes": 384 * 1024}
                for kind, mime in (
                    ("reference_image", "image/png"), ("reference_audio", "audio/wav"),
                    ("reference_video", "video/mp4"), ("document", "application/pdf"),
                )
            },
        }],
    }
    chat, = plugin_config("openrouter", "bindings.example.json")["bindings"]
    chat["endpoint"] = sites["openrouter"] + "/v1/chat/completions"
    return dict(settings, TOKENCRAFT_CORE_CATALOG=write("catalog.json", {"version": 1, "offers": [*offers, text, multimodal]}),
                TOKENCRAFT_CONNECTORS=write("bindings.json", {"version": 1, "bindings": bindings}),
                TOKENCRAFT_LOCAL_CHAT_BINDINGS=write("chat.json", {"version": 1, "bindings": [chat]}))


def verify_operation_workloads(port, shared):
    framed = {"aspect_ratios": ["16:9"], "resolution": "720p", "durations_seconds": [5]}
    text = {"aspect_ratios": ["9:16"], "resolution": "1080p", "durations_seconds": [10]}
    for url, headers in (("/v1/catalog/models", {}), ("/v1/catalog/models/scoped", shared)):
        catalog, _ = call(port, url, 200, headers=headers)
        entry = next(row for row in catalog["models"] if row["id"] == "fixture_operation_workloads")
        assert entry["operation_workloads"] == {
            "image_edit": [
                {"kind": "image", "aspect_ratios": ["4:3"]},
                {"kind": "image", "aspect_ratios": ["1:1"]},
            ],
            "image_to_video": [{"kind": "video", **framed}],
            "text_to_image": [{"kind": "image", "aspect_ratios": ["4:3"]}],
            "text_to_video": [{"kind": "video", **text}],
        }
        assert entry["aspect_ratios"] == ["4:3"]
        assert entry["image_edit_aspect_ratios"] == ["1:1", "4:3"]
        assert len(entry["video"]) == 2 and framed in entry["video"] and text in entry["video"]
        profiles = entry["operation_profiles"]
        plain, masked = profiles["image_edit"]
        assert plain["workload"] == {"kind": "image", "aspect_ratios": ["4:3"]}
        assert set(plain["capability"]["inputs"]) == {"source_image"}
        assert plain["capability"]["max_output_count"] == 4
        assert masked["workload"] == {"kind": "image", "aspect_ratios": ["1:1"]}
        assert set(masked["capability"]["inputs"]) == {"source_image", "mask"}
        assert masked["capability"]["inputs"]["mask"]["min_count"] == 1
        assert masked["capability"]["max_output_count"] == 1
        assert profiles["image_to_video"][0]["workload"] == {"kind": "video", **framed}
        assert profiles["image_to_video"][0]["capability"]["inputs"]["first_frame"]["media_types"] == ["image/png"]
    print("PASS public and scoped catalogs pair each image or video preset with that offer's input and output limits")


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
    source = (directory / "legacy-edit-source.png").read_bytes()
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
    scoped_source = (directory / "fixture.png").read_bytes()
    scoped, _ = call(port, "/v1/assets", 201, method="POST", body=scoped_source, headers={
        **headers, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(scoped_source).hexdigest(),
    })
    mixed = {**intent["input"], "operation": {"kind": "image_edit", "assets": [
        {"kind": "source_image", "source": {"type": "upload", "id": scoped["id"]}},
    ]}}
    for body, auth in (({**intent, "dry_run": True}, headers), (accepted, submit_headers)):
        rejected, _ = call(port, path, 400, method="POST", body={**body, "input": mixed}, headers=auth)
        assert rejected["error"]["message"] == "use /v1/requests for typed image edit operations"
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


def verify_locked_asset_reads(port, account, session, db, hold, table, reads, code):
    def waiting():
        return int(db("""
            SELECT count(*) FROM pg_locks WHERE relation = :'table'::regclass
              AND mode = 'AccessShareLock' AND NOT granted
        """, table=table))

    def request(read):
        method, path, payload, headers = read
        return call(port, path, 503, method=method, body=payload, headers=headers, timeout=4)

    with ThreadPoolExecutor(max_workers=10) as clients:
        with hold(f"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;"):
            pending = [clients.submit(request, reads[index % len(reads)]) for index in range(2)]
            eventually(lambda: waiting() >= 2, "both read slots to reach the asset table", timeout=2)
            pending.extend(clients.submit(request, reads[index % len(reads)]) for index in range(2, 10))
            for _ in range(5):
                assert waiting() == 2
                sleep(0.03)
            call(port, f"/v1/projects?account_id={account}", 200, headers=session, timeout=2)
            for response in pending:
                body, headers = response.result(timeout=4)
                assert body["error"]["code"] == code
                assert not {"id", "recorded", "current", "candidates", "sha256"} & body.keys()
                assert headers["Retry-After"] == "2"
                assert_private_response(headers)

def verify_input_read_budget(port, account, session, db, hold, table, reads):
    verify_locked_asset_reads(port, account, session, db, hold, table, reads, "routing_evidence_busy")
    for read in reads:
        method, path, payload, headers = read
        call(port, path, 200, method=method, body=payload, headers=headers, timeout=4)


def verify_asset_admission_budget(port, account, session, db, hold, table, payload, headers):
    def state():
        return db("""
            SELECT (SELECT count(*) FROM gateway_requests WHERE account_id = :'account'),
                   (SELECT credit FROM gateway_submission_limits WHERE account_id = :'account')
        """, account=account)

    before = state()
    request = ("POST", "/v1/requests", payload, headers)
    verify_locked_asset_reads(port, account, session, db, hold, table, (request,), "input_asset_capacity")
    assert state() == before
    call(port, "/v1/requests/receipt", 404, headers=headers)

    first, _ = call(port, "/v1/requests", 202, method="POST", body=payload, headers=headers)
    admitted = state()
    with hold(f"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;"):
        recovered, _ = call(port, "/v1/requests", 200, method="POST", body=payload, headers=headers, timeout=2)
        assert recovered == first
        assert call(port, "/v1/requests/receipt", 200, headers=headers, timeout=2)[0] == first
    assert state() == admitted
    return first


def verify_input_metadata_permissions(port, account, project, session, db, hold, sources):
    keys = f"/v1/projects/{project}"
    query = f"?account_id={account}"
    for table, marker, path in sources:
        key, _ = call(port, keys + "/service-principals" + query, 201, method="POST", headers=session,
                      body={"name": "Metadata reader", "client_ref": "studio_a",
                            "scopes": ["requests:read", "requests:submit"]})
        caller = {"Authorization": "Bearer " + key["token"]}
        call(port, path, 200, headers=caller)
        revoked = credential_denial_while_waiting(
            db, hold(f"LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;"), marker,
            lambda: call(port, path, 401, headers=caller, timeout=4),
            lambda: call(port, keys + f"/keys/{key['id']}" + query, 204, method="DELETE", headers=session),
            "unauthorized",
        )
        assert "sha256" not in revoked and "byte_length" not in revoked


def verify_asset_chain(port, directory, shared, client_b, session, account, project, settings):
    source = (directory / "edit-source.png").read_bytes()
    checksum = sha256(source).hexdigest()
    upload_headers = {
        **shared, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": checksum,
        "X-TokenCraft-Client-Ref": "studio_a",
    }
    upload, _ = call(port, "/v1/assets", 201, method="POST", body=source, headers=upload_headers)
    assert re.fullmatch(r"asset_[0-9a-z]{26}", upload["id"]) and upload["sha256"] == checksum
    assert upload["byte_length"] == len(source) and upload["content_type"] == "image/png"
    assert (upload["image_width"], upload["image_height"]) == (
        int.from_bytes(source[16:20], "big"), int.from_bytes(source[20:24], "big"),
    )
    repeated, _ = call(port, "/v1/assets", 201, method="POST", body=source, headers=upload_headers)
    assert repeated == upload
    metadata_path = f"/v1/assets/{upload['id']}"
    scoped_headers = {**shared, "X-TokenCraft-Client-Ref": "studio_a"}
    metadata, metadata_headers = call(port, metadata_path, 200, headers=scoped_headers)
    assert metadata == upload and metadata_headers["Cache-Control"] == "private, no-store"
    call(port, metadata_path, 401)
    call(port, metadata_path, 403, headers=client_b)
    call(port, metadata_path, 404, headers=shared)
    wrong_client, wrong_client_headers = call(
        port, metadata_path, 404, headers={**shared, "X-TokenCraft-Client-Ref": "studio_b"},
    )
    assert wrong_client_headers["Cache-Control"] == "private, no-store"
    sibling, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST",
                      body={"name": "Asset metadata scope fixture"}, headers=session)
    wrong_project, _ = call(
        port, f"{metadata_path}?account_id={account}&project_id={sibling['id']}", 404,
        headers={**session, "X-TokenCraft-Client-Ref": "studio_a"},
    )
    assert wrong_project == wrong_client
    call(port, "/v1/assets", 400, method="POST", body=source,
         headers={**upload_headers, "X-TokenCraft-Content-Sha256": "f" * 64})

    def quote(input, client="studio_a", status=200):
        return call(port, f"/v1/quotes/scoped?client_ref={client}", status, method="POST",
                    body=input, headers=shared)[0]

    def admission(quoted, prompt, key, field):
        return ({"quote_id": quoted["id"], "input": quoted["input"], "client_ref": "studio_a", field: prompt},
                {**shared, "Idempotency-Key": key})

    def submit(quoted, prompt, key, field, status=202):
        payload, headers = admission(quoted, prompt, key, field)
        return call(port, "/v1/requests", status, method="POST", headers=headers, body=payload)[0]

    edit = {"model": "flux_general_edit", "workload": {"kind": "image", "count": 1, "aspect_ratio": "1:1"},
            "operation": {"kind": "image_edit", "assets": [
                {"kind": "source_image", "source": {"type": "upload", "id": upload["id"]}}],
                "output": {"dimensions": {"width": 1024, "height": 1024}}}}
    quote(edit, "studio_b", status=404)
    image_quote = quote(edit)
    assert image_quote["selected_offer_id"] == "fal_image_edit_sample"
    assert image_quote["candidates"][0]["applied_output"] == {
        "format": "png", "dimensions": {"width": 1024, "height": 1024}}
    db, hold = credential_fixture_database(directory, settings)
    image = verify_asset_admission_budget(port, account, session, db, hold, "gateway_assets",
        *admission(image_quote, "Edit the uploaded reference", "asset-chain-image", "image_prompt"))
    preview_path = f"/v1/requests/{image['id']}/route-preview"
    media_dry_run = {
        "task": "image_edit", "model": edit["model"], "prompt": "Preview the edit", "dry_run": True,
        "count": 1, "aspect_ratio": "1:1", "operation": edit["operation"],
    }
    verify_input_read_budget(port, account, session, db, hold, "gateway_assets", (
        ("POST", "/v1/quotes/scoped?client_ref=studio_a", edit, shared),
        ("POST", "/v1/catalog/quotes/scoped?client_ref=studio_a", edit, shared),
        ("POST", "/v1/image", media_dry_run, scoped_headers),
        ("POST", preview_path, {}, shared),
        ("GET", metadata_path, None, scoped_headers),
    ))
    verify_input_metadata_permissions(port, account, project, session, db, hold, (
        ("gateway_assets", "FROM gateway_assets", metadata_path),
    ))
    receipt_url = "/v1/requests/receipt"
    receipt_headers = {**shared, "Idempotency-Key": "asset-chain-image"}
    recovered, recovered_headers = call(port, receipt_url, 200, headers=receipt_headers)
    assert recovered == image and recovered_headers["Location"] == image["status_url"]
    assert "no-store" in recovered_headers["Cache-Control"]
    call(port, receipt_url, 404, headers={**client_b, "Idempotency-Key": "asset-chain-image"})
    _, missing_headers = call(port, receipt_url, 404,
                              headers={**shared, "Idempotency-Key": "unknown-studio-request"})
    assert datetime.fromisoformat(missing_headers["TokenCraft-Receipt-Checked-At"]).utcoffset() is not None
    exposed = missing_headers["Access-Control-Expose-Headers"].lower().split(",")
    assert "tokencraft-receipt-checked-at" in {header.strip() for header in exposed}
    database = urlsplit(settings["DATABASE_URL"])
    assert database.hostname == "127.0.0.1"
    pg_env = {"PATH": settings["PATH"], "PGHOST": database.hostname, "PGPORT": str(database.port),
              "PGUSER": unquote(database.username), "PGPASSWORD": unquote(database.password)}
    command(postgres_bin() / "psql", "-XqAtw", "-d", "postgres", "-v", "ON_ERROR_STOP=1", "-c",
            f"UPDATE gateway_assets SET image_width = NULL, image_height = NULL WHERE id = '{upload['id']}'",
            cwd=directory, env=pg_env)
    legacy, _ = call(port, metadata_path, 200, headers=scoped_headers)
    assert {"image_width", "image_height"}.isdisjoint(legacy)
    repaired, _ = call(port, "/v1/assets", 201, method="POST", body=source, headers=upload_headers)
    assert repaired == upload == call(port, metadata_path, 200, headers=scoped_headers)[0]
    command(postgres_bin() / "psql", "-XqAtw", "-d", "postgres", "-v", "ON_ERROR_STOP=1", "-c",
            f"UPDATE gateway_assets SET expires_at = now() - interval '1 second' WHERE id = '{upload['id']}'",
            cwd=directory, env=pg_env)
    quote(edit, status=404)
    expired, expired_headers = call(port, metadata_path, 404, headers=scoped_headers)
    assert expired == wrong_client and expired_headers["Cache-Control"] == "private, no-store"
    preview, _ = call(port, preview_path, 200, method="POST", body={}, headers=shared)
    assert preview["current"] is None and preview["unavailable_reason"] == "workload_unavailable"
    assert preview["recorded"]["selected_offer_id"] == image_quote["selected_offer_id"]
    print("PASS scoped upload metadata verifies image dimensions, repairs an existing receipt and denies other scopes")
    wait_for_status(port, image, shared, "succeeded", 20)
    assert image == submit(image_quote, "Edit the uploaded reference", "asset-chain-image", "image_prompt", status=200)
    detail, _ = call(port, f"/v1/model-requests/{image['id']}", 200, headers=shared)
    assert detail["requested_output"] == {"dimensions": {"width": 1024, "height": 1024}}
    assert detail["applied_output"] == {"format": "png", **detail["requested_output"]}

    video = {"model": "fixture_video", "workload": WORKLOAD,
             "operation": {"kind": "image_to_video", "assets": [
                 {"kind": "first_frame", "source": {"type": "artifact", "request_id": image["id"], "slot": 0}}],
                 "output": {"style": "anime", "format": "mp4"}}}
    quote(video, "studio_b", status=404)
    artifact_metadata_path = f"/v1/requests/{image['id']}/artifacts/0/metadata"
    verify_input_read_budget(port, account, session, db, hold, "gateway_artifacts", (
        ("POST", "/v1/quotes/scoped?client_ref=studio_a", video, shared),
        ("POST", "/v1/catalog/quotes/scoped?client_ref=studio_a", video, shared),
        ("GET", artifact_metadata_path, None, scoped_headers),
    ))
    verify_input_metadata_permissions(port, account, project, session, db, hold, (
        ("gateway_artifacts", "FROM gateway_artifacts a JOIN gateway_requests r", artifact_metadata_path),
    ))
    print("PASS upload and artifact metadata reads rechecked project keys before delivery")
    print("PASS asset-backed quotes, saved previews, and metadata stayed within two slots and recovered after both table stalls")
    video_quote = quote(video)
    assert video_quote["selected_offer_id"] == "fal_pixverse_v6_image_to_video"
    selected = video_quote["candidates"][0]
    assert selected["applied_output"] == {"style": "anime", "format": "mp4"}
    assert [row["offer_id"] for row in video_quote["other_supported_offers"]] == [STYLED_ALTERNATE]
    assert all(candidate["reason"] == "operation_unsupported" for candidate in video_quote["candidates"][2:])
    animated = verify_asset_admission_budget(port, account, session, db, hold, "gateway_artifacts",
        *admission(video_quote, "Animate the edited image", "asset-chain-video", "video_prompt"))
    print("PASS busy asset submissions left credits intact and recovered the original receipts after admission")
    wait_for_status(port, animated, shared, "succeeded", 20)
    result, _ = call(port, animated["status_url"] + "/result", 200, headers=shared)
    output = result["result"]["video"]
    measured, _ = call(port, output["url"], 200, headers=shared)
    assert measured == (directory / "fixture.mp4").read_bytes()
    detail, _ = call(port, f"/v1/model-requests/{animated['id']}", 200, headers=shared)
    assert detail["requested_output"] == detail["applied_output"] == {"style": "anime", "format": "mp4"}
    print("PASS project upload and artifact reuse reached edit and animation under scoped quotes")
    return animated, image


def fixture_sql(directory, settings, sql, **bindings):
    db = urlsplit(settings["DATABASE_URL"])
    assert db.hostname == "127.0.0.1" and db.username == "tokencraft_runtime"
    script = directory / "inference-fixture.sql"
    script.write_text(sql, encoding="utf-8")
    variables = [flag for key, value in bindings.items() for flag in ("-v", f"{key}={value}")]
    return command(postgres_bin() / "psql", "-XAtw", "-d", db.path.lstrip("/"), "-v", "ON_ERROR_STOP=1",
                   *variables, "-f", script, cwd=directory,
                   env={"PATH": settings["PATH"], "LANG": "C", "PGHOST": db.hostname,
                        "PGPORT": str(db.port), "PGUSER": db.username, "PGPASSWORD": unquote(db.password)})


def verify_styled_fallback(port, directory, shared, settings, workers, start_worker):
    source = (directory / "fixture.png").read_bytes()
    headers = {**shared, "X-TokenCraft-Client-Ref": "studio_a"}
    upload, _ = call(port, "/v1/assets", 201, method="POST", body=source, headers={
        **headers, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(source).hexdigest(),
    })
    quote_path = "/v1/quotes/scoped?client_ref=studio_a"
    intent = {
        "model": "fixture_video", "workload": WORKLOAD, "fallback_offer_ids": [STYLED_ALTERNATE],
        "operation": {
            "kind": "image_to_video",
            "assets": [{"kind": "first_frame", "source": {"type": "upload", "id": upload["id"]}}],
            "output": {"style": "anime", "format": "mp4"},
        },
    }
    quote, _ = call(port, quote_path, 200, method="POST", headers=shared, body=intent)
    assert quote["selected_offer_id"] == "fal_pixverse_v6_image_to_video"
    assert quote["fallback_max_estimated_usd_nanos"] == 5
    assert quote["candidates"][0]["applied_output"] == {"style": "anime", "format": "mp4"}

    workers.close()
    path = "/v1/requests"
    payload = {
        "quote_id": quote["id"], "input": quote["input"], "client_ref": "studio_a",
        "video_prompt": "Fall back on the styled source",
    }
    submit_headers = {**shared, "Idempotency-Key": "asset-approved-fallback"}
    accepted, _ = call(port, path, 202, method="POST", headers=submit_headers, body=payload)

    assert fixture_sql(directory, settings,
                       "UPDATE gateway_assets SET expires_at = now() WHERE id = :'asset_id';",
                       asset_id=upload["id"]) == "UPDATE 1"
    call(port, quote_path, 404, method="POST", headers=shared, body=intent)
    start_worker()

    settled = wait_for_status(port, accepted, shared, "succeeded", 15)
    assert settled["active_estimated_usd_nanos"] == 5
    replay, _ = call(port, path, 200, method="POST", headers=submit_headers, body=payload)
    assert replay["id"] == accepted["id"]
    trace, _ = call(port, accepted["status_url"] + "/trace", 200, headers=shared)
    routing = trace["evidence"]["routing"]
    assert routing["admitted_offer_id"] == "fal_pixverse_v6_image_to_video"
    assert [(row["offer_id"], row["state"]) for row in routing["attempts"]] == [
        ("fal_pixverse_v6_image_to_video", "rate_limited"),
        ("fal_pixverse_v6_image_to_video", "failed"),
        (STYLED_ALTERNATE, "rate_limited"),
        (STYLED_ALTERNATE, "succeeded"),
    ]
    result, _ = call(port, accepted["status_url"] + "/result", 200, headers=shared)
    measured, _ = call(port, result["result"]["video"]["url"], 200, headers=shared)
    assert measured == (directory / "fixture.mp4").read_bytes()
    print("PASS the styled offers each retried once and reused the staged PNG after the original upload expired")
    return accepted


def verify_thresholded_fallback(port, directory, shared, settings, workers, start_worker, primary, alternate):
    fixture_sql(directory, settings, """
        WITH specimens AS MATERIALIZED (
            SELECT 'req_' || substr(md5(r.id || n), 1, 26) AS id, r.account_id, r.project_id, r.actor_id,
                   r.client_ref, r.model, r.provider, r.adapter, r.quote, p.binding_digest, p.upstream_model,
                   CASE r.id WHEN :'primary' THEN 'fal_pixverse_v6_image_to_video' ELSE :'alternate_offer' END AS offer_id,
                   statement_timestamp() - interval '1 day' + n * interval '1 second' AS created
            FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
            CROSS JOIN generate_series(1, 20) AS n
            WHERE r.id IN (:'primary', :'alternate')
        ), saved AS (
            INSERT INTO gateway_requests (
                id, account_id, project_id, actor_id, client_ref, model, provider, offer_id, adapter, quote,
                idempotency_digest, intent_digest, estimated_usd_nanos, created_at, dispatched_at, succeeded_at
            )
            SELECT id, account_id, project_id, actor_id, client_ref, model, provider, offer_id, adapter, quote,
                   md5(id) || md5('key-' || id), repeat('a', 64), 5, created, created + interval '10 ms',
                   created + interval '1100 ms'
            FROM specimens RETURNING id
        )
        INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, accepted_at, upstream_handle)
        SELECT s.id, s.binding_digest, s.upstream_model, s.created + interval '100 ms', 'seed-' || s.id
        FROM specimens s JOIN saved USING (id);
    """, primary=primary["id"], alternate=alternate["id"], alternate_offer=STYLED_ALTERNATE)
    recorded, _ = call(port, primary["status_url"], 200, headers=shared)
    intent = {**recorded["quote"]["input"], "fallback_offer_ids": [STYLED_ALTERNATE],
              "offer_thresholds": {"max_median_latency_ms": 2_000}}
    quote_path = "/v1/quotes/scoped?client_ref=studio_a"
    quote, _ = call(port, quote_path, 200, method="POST", headers=shared, body=intent)
    assert quote["selected_offer_id"] == "fal_pixverse_v6_image_to_video"
    assert quote["fallback_max_estimated_usd_nanos"] == 5

    workers.close()
    accepted, _ = call(port, "/v1/requests", 202, method="POST",
                       headers={**shared, "Idempotency-Key": "thresholded-asset-fallback"}, body={
                           "quote_id": quote["id"], "input": quote["input"], "client_ref": "studio_a",
                           "video_prompt": "Block the alternate by its threshold",
                       })
    assert fixture_sql(directory, settings, """
        UPDATE gateway_requests SET succeeded_at = succeeded_at + interval '4 seconds'
        WHERE offer_id = :'alternate_offer' AND created_at < now() - interval '23 hours';
    """, alternate_offer=STYLED_ALTERNATE) == "UPDATE 20"
    current, _ = call(port, quote_path, 200, method="POST", headers=shared, body=intent)
    assert current["selected_offer_id"] is None
    assert next(row for row in current["candidates"] if row["offer_id"] == STYLED_ALTERNATE)["reason"] == (
        "above_offer_median_latency"
    )
    start_worker()
    failed = wait_for_status(port, accepted, shared, "failed", 15)
    assert failed["upstream"]["error_code"] == "connector_rejected"
    trace, _ = call(port, accepted["status_url"] + "/trace", 200, headers=shared)
    assert [(row["offer_id"], row["state"]) for row in trace["evidence"]["routing"]["attempts"]] == [
        ("fal_pixverse_v6_image_to_video", "failed"),
    ]
    print("PASS the worker withheld a preapproved styled alternate after its measured latency crossed the cap")


def verify_additional_media(port, directory, shared):
    def upload(kind, bytes):
        receipt, _ = call(port, "/v1/assets", 201, method="POST", body=bytes, headers={
            **shared, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(bytes).hexdigest(),
            "X-TokenCraft-Client-Ref": "studio_a",
        })
        return {"kind": kind, "source": {"type": "upload", "id": receipt["id"]}}

    def quote(model, workload, kind, assets, output=None):
        operation = {"kind": kind, "assets": assets}
        if output:
            operation["output"] = output
        return call(port, "/v1/quotes/scoped?client_ref=studio_a", 200, method="POST", headers=shared,
                    body={"model": model, "workload": workload, "operation": operation})[0]

    def submit(quoted, prompt_field, key):
        accepted, _ = call(port, "/v1/requests", 202, method="POST",
                           headers={**shared, "Idempotency-Key": key},
                           body={"quote_id": quoted["id"], "input": quoted["input"], "client_ref": "studio_a",
                                 prompt_field: "Generate from two private assets"})
        wait_for_status(port, accepted, shared, "succeeded", 20)
        return accepted

    source_bytes = (directory / "fixture.png").read_bytes()
    mask_bytes = (directory / "mask.png").read_bytes()
    source = upload("source_image", source_bytes)
    mask = upload("mask", mask_bytes)
    small_mask = upload("mask", fixture_png((255, 255, 255), 16, 16))
    image_workload = {"kind": "image", "count": 1, "aspect_ratio": "1:1"}
    landscape = {**image_workload, "aspect_ratio": "4:3"}
    combined_model = "fixture_operation_workloads"
    plain = quote(combined_model, landscape, "image_edit", [source])
    assert plain["selected_offer_id"] == "fixture_workload_edit"
    with_mask = quote(combined_model, image_workload, "image_edit", [source, mask])
    assert with_mask["selected_offer_id"] == "fixture_workload_masked_edit"
    incompatible = quote(combined_model, landscape, "image_edit", [source, mask])
    assert not incompatible.get("selected_offer_id")
    reasons = {candidate["offer_id"]: candidate["reason"] for candidate in incompatible["candidates"]}
    assert reasons == {
        "fixture_workload_edit": "operation_unsupported",
        "fixture_workload_masked_edit": "aspect_ratio_unsupported",
    }
    for inputs in ([source], [source, small_mask]):
        unsuitable = quote("flux_fill", image_workload, "image_edit", inputs)
        assert not unsuitable.get("selected_offer_id")
        assert unsuitable["candidates"][0]["reason"] == "operation_unsupported"
    too_many = quote("flux_fill", {**image_workload, "count": 2}, "image_edit", [source, mask])
    assert not too_many.get("selected_offer_id")
    assert too_many["candidates"][0]["reason"] == "operation_unsupported"
    masked = quote("flux_fill", image_workload, "image_edit", [source, mask])
    assert masked["selected_offer_id"] == "fal_flux_fill_masked_edit"
    assert masked["candidates"][0]["capability"]["max_output_count"] == 1
    edited = submit(masked, "image_prompt", "asset-chain-masked")
    first = {"kind": "first_frame", "source": {"type": "artifact", "request_id": edited["id"], "slot": 0}}
    last = {"kind": "last_frame", "source": mask["source"]}
    missing_end = quote("fixture_transition", WORKLOAD, "image_to_video", [first])
    assert not missing_end.get("selected_offer_id")
    assert missing_end["candidates"][0]["reason"] == "operation_unsupported"
    transition = quote("fixture_transition", WORKLOAD, "image_to_video", [first, last], {"style": "comic"})
    assert transition["selected_offer_id"] == "fal_pixverse_v6_transition"
    submit(transition, "video_prompt", "asset-chain-transition")
    print("PASS source and mask dimensions were enforced and the edited artifact animated with a distinct last frame")


def verify_workflow_asset_chain(port, directory, session, account, project, supplier_port, source_image):
    endpoint = f"/v1/projects/{project}/workflows"
    scope = f"?account_id={account}"
    project_scope = scope + f"&project_id={project}"
    fixed = lambda value: {"source": "fixed", "value": value}
    request = lambda field: {"source": "request", "field": field}
    first_frame = {
        "aspect_ratio": fixed("16:9"), "resolution": fixed("720p"),
        "duration_seconds": fixed(5), "first_frame": {"source": "step", "step": "edit"},
    }
    graph = {
        "schema": 1, "title": "Asset chaining fixture",
        "max_usd_nanos": 0,
        "inputs": {"source": {"title": "Source", "kind": "image"}, "mask": {"title": "Mask", "kind": "image"}},
        "outputs": {"video": "animate", "single": "first_only"},
        "nodes": [
            {"id": "edit", "title": "Edit with mask", "kind": "image", "model": "flux_fill", "max_usd_nanos": 0,
             "settings": {"prompt": fixed("Edit with a private mask"), "aspect_ratio": fixed("1:1"),
                          "source_image": request("source"), "mask": request("mask")}},
            {"id": "animate", "title": "Animate the edited image", "kind": "video", "model": "fixture_transition",
             "max_usd_nanos": 0, "settings": {**first_frame, "prompt": fixed("Animate workflow result"),
                                              "last_frame": request("mask")},
             "output": {"style": "comic"}},
            {"id": "first_only", "title": "Animate one private frame", "kind": "video",
             "model": "fixture_workflow_sized_frame",
             "max_usd_nanos": 0, "settings": {**first_frame, "prompt": fixed("Animate one workflow frame")},
             "output": {"style": "anime"}},
        ],
    }
    draft, _ = call(port, endpoint + scope, 201, method="POST", headers=session, body=graph)
    assert "output" not in draft["draft"]["nodes"][0]
    assert draft["draft"]["nodes"][1]["output"] == {"style": "comic"}
    workflow_url = f"{endpoint}/{draft['id']}"

    uploads = f"/v1/projects/{project}/workflow-endpoints/{draft['id']}/uploads" + scope
    inputs = {}
    for field, filename in (("source", "fixture.png"), ("mask", "mask.png")):
        payload = (directory / filename).read_bytes()
        receipt, _ = call(port, uploads, 201, method="POST", body=payload, headers={
            **session, "Content-Type": "image/png", "X-TokenCraft-Content-Sha256": sha256(payload).hexdigest(),
        })
        inputs[field] = {"upload_id": receipt["upload_id"]}

    test = workflow_url + "/test-runs" + scope
    policy_url = "/v1/routing-policy" + project_scope
    prior, _ = call(port, policy_url, 200, headers=session)
    saved, _ = call(port, policy_url, 200, method="PUT", headers=session, body={
        "expected_revision": prior["revision"],
        "policy": {**prior["policy"], "output_defaults": {"image_to_video": {"style": "clay", "format": "mp4"}}},
    })
    invalid_graph = {**graph, "nodes": [
        {**node, "output": {"style": "unavailable"}} if node["id"] == "animate" else node for node in graph["nodes"]
    ]}
    invalid, _ = call(port, workflow_url + scope, 200, method="PUT", headers=session,
                      body={"revision": draft["revision"], "graph": invalid_graph})
    initial_fal = call(supplier_port, "/counts", 200)[0]["fal"]
    error, _ = call(port, test, 400, method="POST", headers={**session, "Idempotency-Key": "invalid-workflow-style"},
                    body={"revision": invalid["revision"], "inputs": inputs})
    assert error["error"]["message"] == "Animate the edited image has no offer for its output settings and workload."
    assert call(supplier_port, "/counts", 200)[0]["fal"] == initial_fal

    restored, _ = call(port, workflow_url + scope, 200, method="PUT", headers=session,
                       body={"revision": invalid["revision"], "graph": graph})
    body = {"revision": restored["revision"], "client_ref": "studio_a", "inputs": {
        **inputs, "source": {"type": "artifact", "request_id": source_image["id"], "slot": 0},
    }}
    headers = {**session, "Idempotency-Key": "workflow-asset-chain"}
    call(port, test, 404, method="POST", body={**body, "client_ref": "studio_b"}, headers=headers)
    receipt, _ = call(port, test, 202, method="POST", body=body, headers=headers)
    state, _ = wait_for_run(port, receipt, session)
    assert state["client_ref"] == "studio_a"
    for name in ("video", "single"):
        output, _ = call(port, state["outputs"][name]["download_url"], 200, headers=session)
        assert output == (directory / "fixture.mp4").read_bytes()

    children = {step["node"]: step["request"] for step in state["steps"]}
    history, _ = call(port, "/v1/requests" + project_scope + "&client_ref=studio_a", 200, headers=session)
    assert set(children.values()) <= {request["id"] for request in history["requests"]}
    for node, style, offer_id in (
        ("animate", "comic", "fal_pixverse_v6_transition"),
        ("first_only", "anime", "fixture_workflow_sized_frame"),
    ):
        child, _ = call(port, f"/v1/requests/{children[node]}" + project_scope, 200, headers=session)
        quote = child["quote"]
        assert quote["selected_offer_id"] == offer_id
        assert quote["input"]["operation"]["output"] == {"style": style}
        selected = next(candidate for candidate in quote["candidates"] if candidate["offer_id"] == offer_id)
        assert selected["applied_output"] == {"style": style, "format": "mp4"}

    replay, _ = call(port, test, 200, method="POST", body=body, headers=headers)
    assert replay["id"] == receipt["id"]
    replayed_state, _ = wait_for_run(port, replay, session)
    assert {step["node"]: step["request"] for step in replayed_state["steps"]} == children
    assert call(supplier_port, "/counts", 200)[0]["fal"] == initial_fal + 3
    call(port, policy_url, 200, method="PUT", headers=session, body={
        "expected_revision": saved["revision"], "policy": prior["policy"],
    })
    print("PASS an attributed draft reused its client's artifact, preserved child attribution, and replayed the same receipt")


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

    # Authenticated compatibility requests allow a bounded media envelope of 1 MiB.
    beyond_limit = json.dumps(chat).encode().ljust(1024 * 1024 + 1)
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


def verify_workflow_chat_assets(port, directory, session, account, project):
    query = f"?account_id={account}"
    project_path = f"/v1/projects/{project}"
    endpoint = project_path + "/workflows"

    def fixed(value):
        return {"source": "fixed", "value": value}

    def request(field):
        return {"source": "request", "field": field}

    def step(node):
        return {"source": "step", "step": node}

    tools, _ = call(port, project_path + "/workflow-tools" + query, 200, headers=session)
    tool = next(binding for binding in tools if binding["name"] == "workflow-chat-audio")
    graph = {
        "schema": 1, "title": "Multimodal workflow fixture", "max_usd_nanos": 0,
        "inputs": {field: {"kind": field, "title": field.title()} for field in ("audio", "document", "image")},
        "outputs": {"text": "inspect", "audio": "normalize"},
        "nodes": [
            {"id": "render", "title": "Render reference video", "kind": "video", "model": "fixture_workflow_video",
             "max_usd_nanos": 0, "settings": {
                 "prompt": fixed("Render the workflow reference"), "aspect_ratio": fixed("16:9"),
                 "duration_seconds": fixed(5), "resolution": fixed("720p"),
             }},
            {"id": "normalize", "title": "Set reference audio gain", "kind": "tool", "model": "audio.gain",
             "max_usd_nanos": 0, "settings": {"audio": request("audio")},
             "tool": {"binding_revision": tool["revision"], "revision": 1, "inputs": {"audio": "audio"},
                      "output": "audio", "parameters": {"db": 0}}},
            {"id": "inspect", "title": "Inspect references", "kind": "text", "model": "fixture_workflow_chat",
             "max_usd_nanos": 0, "settings": {
                 "prompt": fixed("Inspect the workflow media."), "max_output_tokens": fixed(128),
                 "reference_image": request("image"), "reference_audio": step("normalize"),
                 "reference_video": step("render"), "document": request("document"),
             }},
        ],
    }
    wrong = {**graph, "nodes": [*graph["nodes"][:-1], {**graph["nodes"][-1], "model": "openrouter_sample"}]}
    unsuitable, _ = call(port, endpoint + query, 201, method="POST", headers=session, body=wrong)
    rejected, _ = call(port, f"{endpoint}/{unsuitable['id']}/versions" + query, 400, method="POST",
                       headers=session, body={"revision": unsuitable["revision"], "active_version": None})
    assert "compatible" in rejected["error"]["message"] or "configured" in rejected["error"]["message"]
    draft, _ = call(port, endpoint + query, 201, method="POST", headers=session, body=graph)
    upload_path = project_path + f"/workflow-endpoints/{draft['id']}/uploads" + query
    inputs = {}
    for field, filename, mime in (
        ("image", "fixture.png", "image/png"),
        ("audio", "workflow-reference.wav", "audio/wav"),
        ("document", "workflow.pdf", "application/pdf"),
    ):
        bytes = (directory / filename).read_bytes()
        uploaded, _ = call(port, upload_path, 201, method="POST", body=bytes, headers={
            **session, "Content-Type": mime, "X-TokenCraft-Content-Sha256": sha256(bytes).hexdigest(),
        })
        inputs[field] = {"upload_id": uploaded["upload_id"]}
    path = f"{endpoint}/{draft['id']}/test-runs" + query
    submission = {"revision": draft["revision"], "inputs": inputs}
    headers = {**session, "Idempotency-Key": "workflow-chat-assets"}
    receipt, _ = call(port, path, 202, method="POST", headers=headers, body=submission)
    state, _ = wait_for_run(port, receipt, session)
    assert state["outputs"]["text"] == {"type": "text", "text": "Inspected four workflow references."}
    tool_audio, _ = call(port, state["outputs"]["audio"]["download_url"], 200, headers=session)
    assert sha256(tool_audio).hexdigest() == (directory / "workflow-chat-audio.sha256").read_text()
    children = {step["node"]: step["request"] for step in state["steps"]}
    archived, _ = call(port, f"/v1/requests/{children['inspect']}/content{query}&project_id={project}",
                       200, headers=session)
    assert archived["input"]["messages"] == [{"role": "user", "content": "Inspect the workflow media."}]
    assert archived["input"]["workflow_assets"] == [
        {"kind": "reference_image", "source": {"type": "upload", **inputs["image"]}},
        {"kind": "reference_audio", "source": {"type": "tool_output", "run_id": receipt["id"], "node": "normalize"}},
        {"kind": "reference_video", "source": {"type": "artifact", "request_id": children["render"], "slot": 0}},
        {"kind": "document", "source": {"type": "upload", **inputs["document"]}},
    ]
    replayed, _ = call(port, path, 200, method="POST", headers=headers, body=submission)
    assert replayed["id"] == receipt["id"]
    print("PASS workflow chat used private PDF/PNG uploads, a native video result, and a WAV tool result")


def verify_compat_asset_reuse(port, directory, shared, video, settings):
    auth = {**shared, "X-TokenCraft-Client-Ref": "studio_a"}
    sibling = {**shared, "X-TokenCraft-Client-Ref": "studio_b"}

    def upload(filename, mime):
        data = (directory / filename).read_bytes()
        uploaded, _ = call(port, "/v1/assets", 201, method="POST", body=data, headers={
            **auth, "Content-Type": mime, "X-TokenCraft-Content-Sha256": sha256(data).hexdigest(),
        })
        return {"type": "upload", "id": uploaded["id"]}

    sources = {
        "reference_image": upload("fixture.png", "image/png"),
        "reference_audio": upload("fixture.wav", "audio/wav"),
        "reference_video": {"type": "artifact", "request_id": video["id"], "slot": 0},
        "document": upload("workflow.pdf", "application/pdf"),
    }
    parts = [{"type": "asset", "asset": {"kind": kind, "source": source}} for kind, source in sources.items()]
    prompt = {"type": "text", "text": "Inspect the scoped compatibility media."}
    model = {"model": "fixture_workflow_chat", "stream": True}
    requests = [
        ("/v1/responses", "compat-asset-responses", {**model, "input": [
            {"role": "user", "content": [{**prompt, "type": "input_text"}, *parts]},
        ]}, "response.completed"),
        ("/v1/messages", "compat-asset-messages", {**model, "max_tokens": 128, "messages": [
            {"role": "user", "content": [prompt, *parts]},
        ]}, "message_stop"),
    ]
    _, hold = credential_fixture_database(directory, settings)
    with ThreadPoolExecutor(max_workers=2) as clients:
        with hold("LOCK TABLE gateway_assets IN ACCESS EXCLUSIVE MODE;"):
            busy = [
                clients.submit(call, port, path, 503, method="POST", body=body,
                               headers={**auth, "Idempotency-Key": key}, timeout=4)
                for path, key, body, _ in requests
            ]
            for path, pending in zip((request[0] for request in requests), busy):
                error, headers = pending.result(timeout=4)
                if path == "/v1/messages":
                    assert error["error"]["type"] == "overloaded_error"
                else:
                    assert error["error"]["code"] == "input_asset_capacity"
                assert headers["Retry-After"] == "2"
                assert "Location" not in headers
                assert_private_response(headers)
    for path, key, body, final_event in requests:
        call(port, path, 404, method="POST", body=body, headers=sibling)
        request, events = post_stream(port, auth, key, body, path)
        assert events[-1]["type"] == final_event and "Synthetic chat result" in json.dumps(events)
        assert post_stream(port, auth, key, body, path) == (request, events)
        history, _ = call(port, f"/v1/requests/{request}/content", 200, headers=auth)
        assert history["input"]["messages"] == [{"role": "user", "content": [prompt, *parts]}]
    print("PASS Responses and Messages retried busy asset reads and replayed the same accepted stream")


def verify(gateway, directory, settings, session, account, project, *, asset_chain_sdk=None):
    port, worker_port = int(settings["API_GATEWAY_PORT"]), loopback_port()
    plugin_env = {key: settings[key] for key in ("PATH", "LANG")}
    tokens = {name: token_hex(32) for name in (
        "TOKENCRAFT_CONNECTOR_TOKEN_FAL", "TOKENCRAFT_CONNECTOR_TOKEN_KINOVI", "TOKENCRAFT_LOCAL_CHAT_KEY_OPENROUTER",
    )}
    make_media_fixtures(directory, plugin_env)
    video = (directory / "fixture.mp4").read_bytes()
    (directory / "workflow.pdf").write_bytes(fixture_document())
    addresses = directory / "addresses.json"
    with ExitStack() as apps:
        media_port, media_key = loopback_port(), token_hex(32)
        apps.enter_context(service("workflow-chat-audio",
            [sys.executable, "-B", MEDIA_TOOLS / "server.py", "--pack", "studio",
             "--host", "127.0.0.1", "--port", str(media_port), "--state", directory / "workflow-chat-tools"],
            directory, {**plugin_env, "TOKENCRAFT_MEDIA_SERVICE_TOKEN": media_key}, lambda: ready(media_port)))
        tool_registry = directory / "workflow-chat-tools.json"
        tool_registry.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "workflow-chat-audio", "revision": "v1", "origin": f"http://127.0.0.1:{media_port}/",
            "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_WORKFLOW_CHAT", "manifest": str(MEDIA_TOOLS / "studio.manifest.json"),
            "account": account, "projects": [project],
        }]}))
        settings = dict(settings, TOKENCRAFT_WORKFLOW_TOOL_BINDINGS=str(tool_registry),
                        TOKENCRAFT_CONNECTOR_TOKEN_WORKFLOW_CHAT=media_key)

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
        verify_operation_workloads(port, shared)

        def quote(client, providers=None):
            body = {"model": "fixture_video", "workload": WORKLOAD}
            if providers is not None:
                body["preferred_providers"] = providers
            return call(port, f"/v1/quotes/scoped?client_ref={client}", 200, method="POST",
                        body=body, headers=shared)[0]

        def submit(quoted, client, key, *, prompt="Synthetic provider selection", expected=202):
            pin = {"pinned_offer_id": quoted["pinned_offer_id"]} if "pinned_offer_id" in quoted else {}
            return call(port, "/v1/requests", expected, method="POST",
                        headers={**shared, **CALLER_CONTEXT, "Idempotency-Key": key},
                        body={"quote_id": quoted["id"], "input": quoted["input"],
                              "client_ref": client, "video_prompt": prompt, **pin})[0]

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

        alternatives = lowest["other_supported_offers"]
        assert [(row["offer_id"], row["estimated_usd_nanos"]) for row in alternatives] == [
            ("fal_pixverse_v6", 100_000_000),
        ]
        public_quote, _ = call(port, "/v1/catalog/quotes", 200, method="POST", body={
            "model": "fixture_video", "workload": WORKLOAD,
        })
        assert len(public_quote["other_supported_offers"]) == 1
        assert "offer_id" not in public_quote["other_supported_offers"][0]
        assert "provider" not in public_quote["other_supported_offers"][0]
        request_quote = "/v1/quotes/scoped?client_ref=studio_b&pinned_offer_id=kinovi_sample"
        approvals = {"model": "fixture_video", "workload": WORKLOAD, "fallback_offer_ids": ["fal_pixverse_v6"]}
        call(port, request_quote, 400, method="POST", headers=shared,
             body={**approvals, "max_total_usd_nanos": 99_999_999})
        approved, _ = call(port, request_quote, 200, method="POST", headers=shared, body=approvals)
        assert approved["fallback_max_estimated_usd_nanos"] == 100_000_000
        assert approved["selected_offer_id"] == approved["pinned_offer_id"] == "kinovi_sample"
        assert approved["input"]["fallback_offer_ids"] == ["fal_pixverse_v6"]
        rejected = submit(approved, "studio_b", "approved-fallback", prompt="Reject before acceptance")
        settled = wait_for_status(port, rejected, shared, "succeeded", 15)
        assert settled["provider"] == "fal" and settled["active_estimated_usd_nanos"] == 100_000_000
        replay = submit(approved, "studio_b", "approved-fallback", prompt="Reject before acceptance", expected=200)
        assert replay["id"] == rejected["id"]
        routing = read_routing(rejected["status_url"])
        assert routing["admitted_offer_id"] == "kinovi_sample"
        assert [(row["offer_id"], row["state"]) for row in routing["attempts"]] == [
            ("kinovi_sample", "failed"), ("fal_pixverse_v6", "succeeded"),
        ]
        fallback_events = json.loads(fixture_sql(directory, settings, """
            SELECT json_agg(json_build_array(event_type, data->>'offer_id', data->>'provider',
                                            data->>'estimated_usd_nanos', data->>'dispatch_evidence') ORDER BY sid)
            FROM gateway_export_events
            WHERE request_id = :'request' AND event_type IN (
                'request.accepted', 'request.dispatched', 'request.requeued', 'request.succeeded'
            )
        """, request=rejected["id"]))
        assert [event[0] for event in fallback_events] == [
            "request.accepted", "request.dispatched", "request.requeued", "request.dispatched", "request.succeeded",
        ]
        assert {event[1] for event in fallback_events} == {"kinovi_sample"}
        assert [event[2:] for event in fallback_events if event[0] == "request.dispatched"] == [
            ["kinovi", "50000000", "submission_authorized"],
            ["fal", "100000000", "submission_authorized"],
        ]
        uncertain = submit(approved, "studio_b", "uncertain-fallback", prompt="Uncertain acceptance")
        wait_for_status(port, uncertain, shared, "awaiting_reconciliation", 15)
        assert [(row["offer_id"], row["state"]) for row in read_routing(uncertain["status_url"])["attempts"]] == [
            ("kinovi_sample", "outcome_unconfirmed"),
        ]
        assert call(supplier_port, "/counts", 200)[0]["fal"] == 2
        print("PASS signed fallback preserved one receipt, exported each authorized attempt, and stopped on uncertain acceptance")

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
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 3, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2}
        print("PASS Kinovi waited for the submit hint, retried once, and a fresh quote used fal during cooldown")
        verify_fal_media(port, directory, shared, client_b)
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 7, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2}
        workers.close()
        verify_image_edit(port, directory, shared, client_b, session, account, settings, start_worker)
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 8, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2}
        primary_source, image_source = verify_asset_chain(
            port, directory, shared, client_b, session, account, project, settings,
        )
        assert call(supplier_port, "/counts", 200)[0] == {"fal": 10, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2}
        if asset_chain_sdk is not None:
            command(
                asset_chain_sdk, cwd=directory,
                env=dict(
                    plugin_env,
                    TOKENCRAFT_BASE_URL=f"http://127.0.0.1:{port}",
                    TOKENCRAFT_API_KEY=shared["Authorization"].removeprefix("Bearer "),
                    TOKENCRAFT_SOURCE_PNG=str(directory / "edit-source.png"),
                    TOKENCRAFT_IMAGE_MODEL="flux_general_edit",
                    TOKENCRAFT_VIDEO_MODEL="fixture_video",
                    TOKENCRAFT_VIDEO_STYLE="anime",
                    TOKENCRAFT_VERIFICATION_KEY="sdk-asset-chain",
                    TOKENCRAFT_VERIFICATION_CLIENT_REF="studio_a",
                ),
            )
            assert call(supplier_port, "/counts", 200)[0] == {
                "fal": 12, "kinovi": 1, "openrouter": 3, "kinovi_throttles": 2,
            }
            print("PASS Rust SDK uploaded, quoted, replayed, and chained assets with two supplier submissions")
        preceding_count = call(supplier_port, "/counts", 200)[0]["fal"]
        alternate_source = verify_styled_fallback(port, directory, shared, settings, workers, start_worker)
        verify_thresholded_fallback(port, directory, shared, settings, workers, start_worker,
                                    primary_source, alternate_source)
        assert call(supplier_port, "/counts", 200)[0]["fal"] == preceding_count + 1
        before = call(supplier_port, "/counts", 200)[0]
        verify_additional_media(port, directory, shared)
        assert call(supplier_port, "/counts", 200)[0] == {**before, "fal": before["fal"] + 2}
        verify_workflow_asset_chain(port, directory, session, account, project, supplier_port, image_source)
        assert call(supplier_port, "/counts", 200)[0] == {**before, "fal": before["fal"] + 5}
        before = call(supplier_port, "/counts", 200)[0]
        verify_escaped_inference(port, directory, shared, settings)
        assert call(supplier_port, "/counts", 200)[0] == {**before, "fal": before["fal"] + 2,
                                                          "openrouter": before["openrouter"] + 2}
        before = call(supplier_port, "/counts", 200)[0]
        verify_workflow_chat_assets(port, directory, session, account, project)
        assert call(supplier_port, "/counts", 200)[0] == {**before, "fal": before["fal"] + 1,
                                                          "openrouter": before["openrouter"] + 1}
        before = call(supplier_port, "/counts", 200)[0]
        verify_compat_asset_reuse(port, directory, shared, primary_source, settings)
        assert call(supplier_port, "/counts", 200)[0] == {**before, "openrouter": before["openrouter"] + 2}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--asset-chain-sdk", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-inference-plugins-") as directory:
        sdk = args.asset_chain_sdk.resolve(strict=True) if args.asset_chain_sdk else None
        def verify_with_sdk(gateway, working, settings, session, account, project):
            verify(gateway, working, settings, session, account, project, asset_chain_sdk=sdk)
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory),
                 verification=verify_with_sdk)


if __name__ == "__main__":
    main()
