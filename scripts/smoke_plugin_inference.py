"""Verify typed inference plugin operations through the durable connector worker."""

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from functools import partial
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
from math import isclose
from pathlib import Path
import re
from secrets import token_hex
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlsplit
import wave

from smoke_cell_faults import eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_workflow_contract import HOST, ROOT, call, command, loopback_port, postgres_bin, ready, rehearse, service, wait_for_run


OPERATIONS = {
    "speech_synthesis": "characters",
    "transcription": "audio_bytes",
    "embeddings": "text_bytes",
    "rerank": "documents",
}
TOKEN = "synthetic-gateway-plugin-binding-token"
MEDIA_TOOLS = ROOT / "plugins/tools/media"


def fixture_speech(seconds=20):
    output = BytesIO()
    with wave.open(output, "wb") as sound:
        sound.setnchannels(1)
        sound.setsampwidth(2)
        sound.setframerate(16000)
        sound.writeframes(b"\0\0" * (16_000 * seconds))
    return output.getvalue()


SPEECH = fixture_speech()
CONNECTOR_JSON_LIMIT = 4 * 1024 * 1024


def fixture_vector(dimensions):
    return [(index + 1) / 100_003 for index in range(dimensions)]


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def respond(self, status, body, content_type="application/json"):
        if content_type == "application/json" and not isinstance(body, bytes):
            body = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            if len(body) <= CONNECTOR_JSON_LIMIT:
                raise

    def authorize(self):
        if self.headers.get("Authorization") != f"Bearer {TOKEN}":
            self.respond(401, {"error": "fixture token required"})
            return False
        return True

    def do_POST(self):
        if not self.authorize():
            return
        if self.path != "/v1/jobs":
            return self.respond(404, {"error": "unknown route"})
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        request_id = body["request_id"]
        assert self.headers["Idempotency-Key"] == request_id
        assert body["version"] == 1 and body["input"]["kind"] == "inference"
        operation = body["input"]["operation"]
        name = operation["type"]
        assert body["model"] == name
        assert request_id not in self.server.jobs
        if name == "transcription":
            assert self.server.staged_count(large=True) == 1
        self.server.jobs[request_id] = operation
        self.respond(200, {"version": 1, "request_id": request_id,
                           "outcome": {"status": "accepted", "handle": request_id}})

    def do_GET(self):
        if not self.authorize():
            return
        parts = self.path.split("/")
        request_id = parts[3] if len(parts) > 3 else ""
        operation = self.server.jobs.get(request_id)
        if operation is None:
            return self.respond(404, {"error": "unknown job"})
        if len(parts) == 4:
            return self.respond(200, {"version": 1, "handle": request_id, "status": "succeeded",
                                      "provider_charge": {"unit": "usd", "quantity": "0"}})
        assert parts[4:] == ["artifacts", "0"]
        kind = operation["type"]
        if kind == "speech_synthesis":
            assert operation["text"] == "Scope fixture." and operation["voice"] == "studio"
            return self.respond(200, getattr(self.server, "speech", SPEECH), "audio/wav")
        if kind == "transcription":
            assert operation["audio"]["media_type"] == "audio/wav"
            audio = base64.b64decode(operation["audio"]["data_base64"], validate=True)
            if operation["language"] == "en":
                assert audio == SPEECH
                return self.respond(200, {"type": kind, "text": "Scope fixture."})
            assert operation["language"] == "es"
            with wave.open(BytesIO(audio)) as sound:
                assert sound.getframerate() == 48000 and sound.getnframes() == 20 * 48000
            return self.respond(200, {"type": kind, "text": "Normalized fixture."})
        if kind == "embeddings":
            dimensions = operation["dimensions"]
            if dimensions == 2:
                return self.respond(200, {"type": kind, "embeddings": [[1.0, 0.0], [0.0, 1.0]]})
            assert dimensions in {1536, 4096}
            vector = fixture_vector(dimensions)
            body = json.dumps({"type": kind, "embeddings": [vector] * len(operation["input"])}).encode()
            assert (len(body) > CONNECTOR_JSON_LIMIT) == (dimensions == 4096)
            return self.respond(200, body)
        if kind == "rerank":
            assert operation["query"] == "blue" and operation["top_n"] == 2
            return self.respond(200, {"type": kind, "ranking": [{"index": 1, "score": 0.99}, {"index": 0, "score": 0.7}]})
        raise AssertionError(operation)


def config(directory, supplier_port, settings):
    catalog = directory / "parity-inference-catalog.json"
    catalog.write_text(json.dumps({"version": 1, "offers": [{
        "id": name, "provider": "self_hosted", "model": name, "upstream_model": name,
        "adapter": "connector_queue", "local_binding": "inference",
        "pricing": {"kind": "inference", "operation": name, "unit": unit,
                    "usd_nanos_per_unit": 100, "max_units": 3 * 1024 * 1024},
        "capabilities": [{
            "kind": name,
            "inputs": {"reference_audio": {"media_types": ["audio/wav"], "min_count": 1,
                                            "max_count": 1, "max_bytes": 3 * 1024 * 1024}}
                      if name == "transcription" else {},
            "output": {"formats": ["wav" if name == "speech_synthesis" else "json"]},
        }],
    } for name, unit in OPERATIONS.items()]}))
    bindings = directory / "parity-inference-bindings.json"
    bindings.write_text(json.dumps({"version": 1, "bindings": [{
        "name": "inference", "revision": "fixture-v1", "origin": f"http://{HOST}:{supplier_port}",
        "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_PARITY_INFERENCE",
    }]}))
    archive = directory / "inference-archive"
    archive.mkdir(mode=0o700)
    env = dict(settings, TOKENCRAFT_PROCESS_ROLE="combined", TOKENCRAFT_CORE_CATALOG=str(catalog),
               TOKENCRAFT_CONNECTORS=str(bindings), TOKENCRAFT_CONNECTOR_TOKEN_PARITY_INFERENCE=TOKEN,
               TOKENCRAFT_CONTENT_ARCHIVE_DIR=str(archive))
    env.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
    return env


def verify_operations(port, auth):
    def enqueue(operation, **quote_terms):
        kind = operation["type"]
        body = {"model": kind, "input": operation, **quote_terms}
        headers = dict(auth, **{"Idempotency-Key": f"plugin-{kind}-first"})
        receipt, _ = call(port, "/v1/inference", 202, method="POST", body=body, headers=headers)
        again, _ = call(port, "/v1/inference", 200, method="POST", body=body, headers=headers)
        assert again["id"] == receipt["id"]
        try:
            wait_for_status(port, receipt, auth, "succeeded", timeout=10)
        except AssertionError as error:
            trace, _ = call(port, f"/v1/requests/{receipt['id']}/trace", 200, headers=auth)
            raise AssertionError(f"{kind}: {error}; trace: {trace}") from error
        value, _ = call(port, f"/v1/requests/{receipt['id']}/result", 200, headers=auth)
        trace, _ = call(port, f"/v1/requests/{receipt['id']}/trace", 200, headers=auth)
        assert trace
        return receipt["id"], value["result"]

    speech, result = enqueue({"type": "speech_synthesis", "text": "Scope fixture.", "voice": "studio"})
    assert result["audio"]["duration_ms"] == 20_000
    assert result["audio"]["artifact"]["sha256"] == sha256(SPEECH).hexdigest()
    downloaded, _ = call(port, result["audio"]["url"], 200, headers=auth)
    assert downloaded == SPEECH

    recording = {"language": "en", "type": "transcription", "byte_length": len(SPEECH),
                 "audio": {"type": "artifact", "request_id": speech, "slot": 0}}
    transcription, result = enqueue(recording)
    assert result["inference"] == {"type": "transcription", "text": "Scope fixture."}
    history, _ = call(port, f"/v1/requests/{transcription}/content", 200, headers=auth)
    assert history["input"] == recording
    call(port, "/v1/inference", 400, method="POST",
         body={"model": "transcription", "input": dict(recording, byte_length=1)},
         headers=dict(auth, **{"Idempotency-Key": "plugin-invalid-audio-size"}))
    vector_input = {"type": "embeddings", "input": ["red", "blue"], "dimensions": 2}
    quote, _ = call(port, "/v1/quotes/scoped?pinned_offer_id=embeddings", 200,
                    method="POST", headers=auth, body={
                        "model": "embeddings",
                        "workload": {"kind": "inference", "operation": "embeddings",
                                     "units": 7, "results": 2, "dimensions": 2},
                        "operation": {"kind": "embeddings", "output": {"format": "json"}},
                    })
    assert quote["selected_offer_id"] == "embeddings"
    embeddings, result = enqueue(vector_input, quote_id=quote["id"], pinned_offer_id="embeddings")
    assert result["inference"]["embeddings"] == [[1.0, 0.0], [0.0, 1.0]]
    ranking, result = enqueue({"type": "rerank", "query": "blue", "documents": ["red", "blue"], "top_n": 2})
    assert [item["index"] for item in result["inference"]["ranking"]] == [1, 0]
    return speech, transcription, embeddings, ranking


def advance_retention(directory, pg_env, request_id, *, expire=False):
    assert re.fullmatch(r"req_[0-9a-hjkmnp-tv-z]{26}", request_id)
    clock = ("archive_at = now() - interval '2 seconds', expires_at = now() - interval '1 second'"
             if expire else "archive_at = now() - interval '1 second'")
    sql = f"UPDATE gateway_content_history SET {clock} WHERE request_id = '{request_id}'"
    assert command(postgres_bin() / "psql", "-XAtw", "-c", sql, cwd=directory, env=pg_env) == "UPDATE 1"


def archive_speech(port, directory, pg_env, request_id, auth, scope=""):
    advance_retention(directory, pg_env, request_id)
    metadata = f"/v1/requests/{request_id}/content?metadata_only=true{scope}"
    eventually(lambda: call(port, metadata, 200, headers=auth)[0]["phase"] == "archived",
               "speech to enter retention storage", timeout=10)


def verify_archived_speech(port, directory, pg_env, auth, sibling, supplier, speech):
    path = f"/v1/requests/{speech}"
    metadata_path = path + "/artifacts/0/metadata"
    warm, _ = call(port, metadata_path, 200, headers=auth)
    assert warm == {"content_type": "audio/wav", "sha256": sha256(SPEECH).hexdigest(), "byte_length": len(SPEECH)}
    call(port, metadata_path, 404, headers=sibling)
    source = {"type": "artifact", "request_id": speech, "slot": 0}
    quote_body = {
        "model": "transcription",
        "workload": {"kind": "inference", "operation": "transcription", "units": len(SPEECH)},
        "operation": {"kind": "transcription", "assets": [{"kind": "reference_audio", "source": source}],
                      "output": {"format": "json"}},
    }
    warm_quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=auth, body=quote_body)
    assert warm_quote["selected_offer_id"] == "transcription"
    archive_speech(port, directory, pg_env, speech, auth)
    call(port, path + "/artifacts/0", 404, headers=auth)
    assert call(port, path + "/content/artifacts/0", 200, headers=auth)[0] == SPEECH
    assert call(port, metadata_path, 200, headers=auth)[0] == warm
    call(port, metadata_path, 404, headers=sibling)

    quote, _ = call(port, "/v1/quotes/scoped", 200, method="POST", headers=auth, body=quote_body)
    assert quote["selected_offer_id"] == "transcription"
    call(port, "/v1/quotes/scoped", 404, method="POST", headers=sibling, body=quote_body)
    endpoint = "/v1/inference"
    body = {"model": "transcription", "quote_id": warm_quote["id"], "input": {
        "type": "transcription", "language": "en", "byte_length": len(SPEECH), "audio": source,
    }}
    headers = {**auth, "Idempotency-Key": "transcribe-retained-result"}
    call(port, endpoint, 404, method="POST", body=body,
         headers={**sibling, "Idempotency-Key": "denied-transcribe-retained-result"})
    prior_jobs = set(supplier.jobs)
    receipt, _ = call(port, endpoint, (202, 409), method="POST", body=body, headers=headers)
    assert "id" in receipt, receipt.get("error")
    wait_for_status(port, receipt, auth, "succeeded", timeout=10)
    request_id = receipt["id"]
    assert base64.b64decode(supplier.jobs[request_id]["audio"]["data_base64"]) == SPEECH
    assert set(supplier.jobs) == prior_jobs | {request_id}

    advance_retention(directory, pg_env, speech, expire=True)
    call(port, metadata_path, 404, headers=auth)
    call(port, "/v1/quotes/scoped", 404, method="POST", headers=auth, body=quote_body)
    call(port, endpoint, 404, method="POST", body=body,
         headers={**auth, "Idempotency-Key": "expired-transcribe-retained-result"})
    replay, _ = call(port, endpoint, 200, method="POST", body=body, headers=headers)
    assert replay["id"] == request_id and set(supplier.jobs) == prior_jobs | {request_id}
    print("PASS the signed quote survived archival in its exact scope, and the original receipt survived expiry")
    return request_id



def verify_large_results(port, auth, directory, settings):
    def submit(dimensions, count):
        body = {"model": "embeddings", "input": {
            "type": "embeddings", "input": [f"search passage {index}" for index in range(count)],
            "dimensions": dimensions,
        }}
        headers = {**auth, "Idempotency-Key": f"embeddings-vector-width-{dimensions}"}
        receipt, _ = call(port, "/v1/inference", 202, method="POST", body=body, headers=headers)
        again, _ = call(port, "/v1/inference", 200, method="POST", body=body, headers=headers)
        assert again["id"] == receipt["id"]
        return receipt

    receipt = submit(1536, 24)
    wait_for_status(port, receipt, auth, "succeeded", timeout=10)
    request_id = receipt["id"]
    path = f"/v1/requests/{request_id}"
    value, _ = call(port, path + "/result", 200, headers=auth)
    result = value["result"]
    vectors = result["inference"]["embeddings"]
    assert len(vectors) == 24 and all(len(vector) == 1536 for vector in vectors)
    assert isclose(vectors[0][-1], fixture_vector(1536)[-1], rel_tol=1e-6)
    assert len(json.dumps(result, separators=(",", ":")).encode()) > 256 * 1024

    # Move only this disposable fixture's retention clock so the archive worker packs the large result.
    assert re.fullmatch(r"req_[0-9a-hjkmnp-tv-z]{26}", request_id)
    database = urlsplit(settings["DATABASE_URL"])
    pg_env = dict(settings, PGHOST=database.hostname, PGPORT=str(database.port),
                  PGUSER=database.username, PGPASSWORD=database.password,
                  PGDATABASE=database.path.removeprefix("/"))
    sql = f"UPDATE gateway_content_history SET archive_at = now() - interval '1 second' WHERE request_id = '{request_id}'"
    assert command(postgres_bin() / "psql", "-XAtw", "-c", sql, cwd=directory, env=pg_env) == "UPDATE 1"
    deadline = monotonic() + 10
    while monotonic() < deadline:
        history, _ = call(port, path + "/content?metadata_only=true", 200, headers=auth)
        if history["phase"] == "archived":
            break
        sleep(.1)
    assert history["phase"] == "archived"
    archived, _ = call(port, path + "/content/retrieve", 200, method="POST", headers=auth)
    assert archived["result"] == result

    oversized = submit(4096, 64)
    wait_for_status(port, oversized, auth, "failed", timeout=10)
    path = f"/v1/requests/{oversized['id']}"
    detail, _ = call(port, path, 200, headers=auth)
    assert detail["upstream"]["error_code"] == "provider_artifact_invalid"
    call(port, path + "/result", 404, headers=auth)
    print("PASS large embeddings persisted and restored from archive; over-limit output rejected", flush=True)
    return request_id, oversized["id"]


def verify_batch(port, auth, sibling):
    path = "/v1/inference/batches"
    headers = dict(auth, **{"Idempotency-Key": "parity-inference-batch"})
    body = {"requests": [
        {"model": "embeddings", "input": {"type": "embeddings", "input": ["red", "blue"], "dimensions": 2}},
        {"model": "speech_synthesis", "input": {"type": "speech_synthesis", "text": "", "voice": "studio"}},
        {"model": "rerank", "input": {"type": "rerank", "query": "blue", "documents": ["red", "blue"], "top_n": 2}},
    ]}
    def submit():
        return call(port, path, (200, 202), method="POST", body=body, headers=headers)[0]
    with ThreadPoolExecutor(max_workers=2) as threads:
        first, second = list(threads.map(lambda _: submit(), range(2)))
    assert first["id"] == second["id"] and first["item_count"] == second["item_count"] == 3
    status_url = first["status_url"]
    call(port, status_url, 404, headers=sibling)
    call(port, path, 409, method="POST", body={"requests": body["requests"][:1]}, headers=headers)
    deadline = monotonic() + 8
    while monotonic() < deadline:
        batch, _ = call(port, status_url, 200, headers=auth)
        if batch["status"] == "completed":
            break
        sleep(.1)
    assert batch["status"] == "completed"
    assert submit() == batch
    embedding, invalid, ranking = batch["items"]
    assert invalid["error_code"] == "invalid_request" and invalid["request_id"] is None
    assert embedding["status"] == ranking["status"] == "succeeded"
    assert embedding["request_id"] != ranking["request_id"]
    for row in (embedding, ranking):
        result, _ = call(port, f"/v1/requests/{row['request_id']}/result", 200, headers=auth)
        assert result["result"]["inference"]["type"] in {"embeddings", "rerank"}
    print("PASS concurrent batch replay produced scoped, unique shared-queue receipts and stable per-item outcomes",
          flush=True)
    return embedding["request_id"], ranking["request_id"]


def verify_workflow_speech(port, directory, pg_env, session, account, project, unrelated):
    project_path = f"/v1/projects/{project}"
    query = f"?account_id={account}"
    catalog, _ = call(port, "/v1/workflows/capabilities" + query + f"&project_id={project}", 200, headers=session)
    models = {(model["id"], model["kind"]) for model in catalog["models"]}
    assert {("speech_synthesis", "speech_synthesis"), ("transcription", "transcription")} <= models

    def fixed(value):
        return {"source": "fixed", "value": value}

    speech_cost, transcription_cost = len("Scope fixture.") * 100, len(SPEECH) * 100
    graph = {
        "schema": 1, "title": "Speech and transcription fixture", "inputs": {},
        "max_usd_nanos": speech_cost + transcription_cost,
        "outputs": {"speech": "synthesize", "transcript": "transcribe"},
        "nodes": [
            {"id": "synthesize", "title": "Synthesize speech", "kind": "speech_synthesis", "model": "speech_synthesis",
             "settings": {"prompt": fixed("Scope fixture."), "voice": fixed("studio")}, "max_usd_nanos": speech_cost},
            {"id": "transcribe", "title": "Transcribe result", "kind": "transcription", "model": "transcription",
             "settings": {"reference_audio": {"source": "step", "step": "synthesize"}, "language": fixed("en")},
             "max_usd_nanos": transcription_cost},
        ],
    }
    draft, _ = call(port, project_path + "/workflows" + query, 201, method="POST", headers=session, body=graph)
    manage = project_path + f"/workflows/{draft['id']}"

    def verify_run(path, body, key, auth, *, archive_output=False):
        headers = {**auth, "Idempotency-Key": key}
        receipt, _ = call(port, path, 202, method="POST", headers=headers, body=body)
        try:
            state, _ = wait_for_run(port, receipt, auth)
        except RuntimeError as error:
            state, _ = call(port, receipt["status_url"], 200, headers=auth)
            raise AssertionError(f"{error}; workflow state: {state}") from error
        assert state["outputs"]["transcript"] == {"type": "text", "text": "Scope fixture."}
        children = {step["node"]: step["request"] for step in state["steps"]}
        assert set(children) == {"synthesize", "transcribe"}
        if archive_output:
            archive_speech(port, directory, pg_env, children["synthesize"], session,
                           f"&account_id={account}&project_id={project}")
        download, _ = call(port, state["outputs"]["speech"]["download_url"], 200, headers=auth)
        assert download == SPEECH
        replay, _ = call(port, path, 200, method="POST", headers=headers, body=body)
        assert replay == {**receipt, "replayed": True}
        native = f"/v1/requests/{children['transcribe']}"
        status, _ = call(port, native + query + f"&project_id={project}", 200, headers=session)
        assert status["quote"]["input"]["workload"]["units"] == len(SPEECH)
        assert status["quote"]["input"]["max_total_usd_nanos"] == transcription_cost
        content, _ = call(port, native + "/content" + query + f"&project_id={project}", 200, headers=session)
        assert content["input"] == {
            "type": "transcription", "language": "en", "byte_length": len(SPEECH),
            "audio": {"type": "artifact", "request_id": children["synthesize"], "slot": 0},
        }
        call(port, f"/v1/requests/{children['synthesize']}/artifacts/0", 404, headers=unrelated)
        return children["synthesize"], children["transcribe"]

    trial = verify_run(manage + "/test-runs" + query, {"revision": draft["revision"], "inputs": {}},
                       "speech-workflow-trial", session)
    release, _ = call(port, manage + "/versions" + query, 200, method="POST", headers=session,
                      body={"revision": draft["revision"], "active_version": None})
    assert release["active_version"] == 1
    app, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session,
                  body={"name": "Speech workflow fixture", "days": 1,
                        "scopes": ["runs:submit", "runs:read", "outputs:read"]})
    published = verify_run(project_path + f"/workflow-endpoints/{draft['id']}/runs", {"inputs": {}},
                           "speech-workflow-published", {"Authorization": "Bearer " + app["secret"]},
                           archive_output=True)
    print("PASS private speech workflows reused verified WAVs and retained the published output after archival")
    return trial + published


def verify_workflow_transcription(port, session, account, project, supplier):
    project_path = f"/v1/projects/{project}"
    query = f"?account_id={account}"
    bindings, _ = call(port, project_path + "/workflow-tools" + query, 200, headers=session)
    tool = next(binding for binding in bindings if binding["name"] == "workflow-transcription-audio")

    def transcription(id, label, source, language, max_bytes):
        return {
            "id": id, "title": label, "kind": "transcription", "model": "transcription",
            "max_usd_nanos": max_bytes * 100, "settings": {
                "reference_audio": source, "language": {"source": "fixed", "value": language},
            },
        }

    upload_source = {"source": "request", "field": "audio"}
    normalize_source = {"source": "step", "step": "normalize"}
    graph = {
        "schema": 1, "title": "Transcribe private audio sources",
        "inputs": {"audio": {"title": "Recording", "kind": "audio"}},
        "max_usd_nanos": (len(SPEECH) + 3 * 1024 * 1024) * 100,
        "outputs": {"uploaded_text": "uploaded", "normalized_text": "normalized", "audio": "normalize"},
        "nodes": [
            transcription("uploaded", "Transcribe uploaded recording", upload_source, "en", len(SPEECH)),
            {"id": "normalize", "title": "Normalize recording", "kind": "tool", "model": "audio.gain",
             "max_usd_nanos": 0, "settings": {"audio": upload_source},
             "tool": {"binding_revision": tool["revision"], "revision": 1, "inputs": {"audio": "audio"},
                      "output": "audio", "parameters": {"db": 0}}},
            transcription("normalized", "Transcribe normalized recording", normalize_source, "es", 3 * 1024 * 1024),
        ],
    }
    draft, _ = call(port, project_path + "/workflows" + query, 201, method="POST", headers=session, body=graph)
    manage = project_path + f"/workflows/{draft['id']}"
    endpoint = project_path + f"/workflow-endpoints/{draft['id']}"

    def upload(url, auth):
        receipt, _ = call(port, url, 201, method="POST", body=SPEECH, headers={
            **auth, "Content-Type": "audio/wav", "X-TokenCraft-Content-Sha256": sha256(SPEECH).hexdigest(),
        })
        return {"upload_id": receipt["upload_id"]}

    def check_run(path, body, key, auth):
        headers = {**auth, "Idempotency-Key": key}
        prior_jobs = set(supplier.jobs)
        receipt, _ = call(port, path, 202, method="POST", headers=headers, body=body)
        try:
            state, _ = wait_for_run(port, receipt, auth)
        except RuntimeError as error:
            state, _ = call(port, receipt["status_url"], 200, headers=auth)
            raise AssertionError(f"{error}; workflow state: {state}") from error
        assert state["outputs"]["uploaded_text"] == {"type": "text", "text": "Scope fixture."}
        assert state["outputs"]["normalized_text"] == {"type": "text", "text": "Normalized fixture."}
        normalized, _ = call(port, state["outputs"]["audio"]["download_url"], 200, headers=auth)
        children = {step["node"]: step["request"] for step in state["steps"]}
        assert set(children) == {"uploaded", "normalized"}
        assert set(supplier.jobs) - prior_jobs == set(children.values())
        cases = (
            ("uploaded", SPEECH, {"type": "upload", **body["inputs"]["audio"]}, "en"),
            ("normalized", normalized, {"type": "tool_output", "run_id": receipt["id"], "node": "normalize"}, "es"),
        )
        for node, audio, origin, language in cases:
            request_id = children[node]
            assert base64.b64decode(supplier.jobs[request_id]["audio"]["data_base64"]) == audio
            path_to_request = f"/v1/requests/{request_id}"
            scope = query + f"&project_id={project}"
            status, _ = call(port, path_to_request + scope, 200, headers=session)
            assert status["quote"]["input"]["workload"]["units"] == len(audio)
            history, _ = call(port, path_to_request + "/content" + scope, 200, headers=session)
            assert history["input"] == {
                "type": "transcription", "language": language, "byte_length": len(audio), "audio": origin,
            }
        replay, _ = call(port, path, 200, method="POST", headers=headers, body=body)
        assert replay == {**receipt, "replayed": True}
        assert set(supplier.jobs) == prior_jobs | set(children.values())
        return receipt, tuple(children.values())

    audio = upload(endpoint + "/uploads" + query, session)
    _, trial_children = check_run(
        manage + "/test-runs" + query, {"revision": draft["revision"], "inputs": {"audio": audio}},
        "workflow-transcription-draft", session,
    )
    released, _ = call(port, manage + "/versions" + query, 200, method="POST", headers=session,
                       body={"revision": draft["revision"], "active_version": None})
    assert released["active_version"] == 1

    def app(name):
        key, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session,
                      body={"name": name, "days": 1, "scopes": ["runs:submit", "runs:read", "outputs:read"]})
        return {"Authorization": f"Bearer {key['secret']}"}

    own, unrelated = app("Source actor"), app("Unrelated actor")
    audio = upload(endpoint + "/uploads", own)
    body = {"inputs": {"audio": audio}, "client_ref": "source-client"}
    denied, _ = call(port, endpoint + "/runs", 400, method="POST", body=body, headers={
        **unrelated, "Idempotency-Key": "workflow-transcription-denied",
    })
    assert denied["error"]["code"] == "bad_request"
    published, published_children = check_run(endpoint + "/runs", body, "workflow-transcription-published", own)
    call(port, published["status_url"], 404, headers=unrelated)
    call(port, published["status_url"] + "/outputs/audio", 404, headers=unrelated)
    print("PASS workflow transcription reused scoped uploads and tool WAVs with exact suppliers, meters, archive references and replay")
    return trial_children + published_children


def verify_workflow_artifact_inputs(port, directory, pg_env, session, account, project, supplier, draft_source):
    """Use a retained WAV through the draft and application trust boundaries."""
    project_path = f"/v1/projects/{project}"
    query = f"?account_id={account}"
    source_scope = f"&account_id={account}&project_id={project}"
    speech_cost, transcription_cost = len("Scope fixture.") * 100, len(SPEECH) * 100
    graph = {
        "schema": 1, "title": "Retained workflow media",
        "inputs": {"audio": {"title": "Source recording", "kind": "audio"}},
        "max_usd_nanos": speech_cost + transcription_cost,
        "outputs": {"speech": "synthesize", "transcript": "transcribe"},
        "nodes": [
            {"id": "synthesize", "title": "Synthesize recording", "kind": "speech_synthesis", "model": "speech_synthesis",
             "settings": {"prompt": {"source": "fixed", "value": "Scope fixture."},
                          "voice": {"source": "fixed", "value": "studio"}}, "max_usd_nanos": speech_cost},
            {"id": "transcribe", "title": "Transcribe recording", "kind": "transcription", "model": "transcription",
             "settings": {"reference_audio": {"source": "request", "field": "audio"},
                          "language": {"source": "fixed", "value": "en"}}, "max_usd_nanos": transcription_cost},
        ],
    }
    draft, _ = call(port, project_path + "/workflows" + query, 201, method="POST", headers=session, body=graph)
    manage = project_path + f"/workflows/{draft['id']}"
    endpoint = project_path + f"/workflow-endpoints/{draft['id']}"
    runs = endpoint + "/runs"

    def submit(path, auth, key, body, expected):
        return call(port, path, expected, method="POST", headers={**auth, "Idempotency-Key": key}, body=body)[0]

    def successful(receipt, auth):
        state, _ = wait_for_run(port, receipt, auth)
        assert state["outputs"]["transcript"] == {"type": "text", "text": "Scope fixture."}
        children = {step["node"]: step["request"] for step in state["steps"]}
        assert set(children) == {"synthesize", "transcribe"}
        audio = supplier.jobs[children["transcribe"]]["audio"]
        assert audio["media_type"] == "audio/wav"
        assert base64.b64decode(audio["data_base64"], validate=True) == SPEECH
        return state["outputs"]["speech"]["download_url"], children

    def artifact(request_id):
        return {"type": "artifact", "request_id": request_id, "slot": 0}

    archive_speech(port, directory, pg_env, draft_source, session, source_scope)
    call(port, f"/v1/requests/{draft_source}/artifacts/0{query}&project_id={project}", 404, headers=session)
    trial = submit(manage + "/test-runs" + query, session, "artifact-reference-draft",
                   {"revision": draft["revision"], "inputs": {"audio": artifact(draft_source)}}, 202)
    _, trial_jobs = successful(trial, session)
    release, _ = call(port, manage + "/versions" + query, 200, method="POST", headers=session,
                      body={"revision": draft["revision"], "active_version": None})
    assert release["active_version"] == 1

    def app(name, scopes):
        key, _ = call(port, manage + "/apps" + query, 201, method="POST", headers=session,
                      body={"name": name, "days": 1, "scopes": scopes})
        return {"Authorization": f"Bearer {key['secret']}"}

    read_write = ["runs:submit", "runs:read", "outputs:read"]
    source_app = app("Artifact source", read_write)
    sibling = app("Same client label", read_write)
    submit_only = app("Artifact without reads", ["runs:submit"])
    upload, _ = call(port, endpoint + "/uploads", 201, method="POST", body=SPEECH, headers={
        **source_app, "Content-Type": "audio/wav", "X-TokenCraft-Content-Sha256": sha256(SPEECH).hexdigest(),
    })
    source = submit(runs, source_app, "artifact-reference-source",
                    {"inputs": {"audio": {"upload_id": upload["upload_id"]}}, "client_ref": "artifact-client"}, 202)
    download_url, source_jobs = successful(source, source_app)
    source_request = source_jobs["synthesize"]
    archive_speech(port, directory, pg_env, source_request, session, source_scope)
    call(port, f"/v1/requests/{source_request}/artifacts/0{query}&project_id={project}", 404, headers=session)
    assert call(port, download_url, 200, headers=source_app)[0] == SPEECH

    reference = {"type": "workflow_output", "run_id": source["id"], "output": "speech"}
    body = {"inputs": {"audio": reference}, "client_ref": "artifact-client"}
    before = set(supplier.jobs)
    unavailable = submit(runs, sibling, "artifact-reference-sibling", body, 404)
    wrong_output = {**body, "inputs": {"audio": {**reference, "output": "unpublished"}}}
    assert submit(runs, source_app, "artifact-reference-unpublished", wrong_output, 404) == unavailable
    mismatched_client = {**body, "client_ref": "other-client"}
    assert submit(runs, source_app, "artifact-reference-other-client", mismatched_client, 404) == unavailable
    assert submit(runs, source_app, "artifact-reference-no-client", {"inputs": body["inputs"]}, 404) == unavailable
    submit(runs, submit_only, "artifact-reference-no-scopes", body, 403)
    raw = {**body, "inputs": {"audio": artifact(source_request)}}
    submit(runs, source_app, "artifact-reference-raw", raw, 403)
    assert set(supplier.jobs) == before

    key = "artifact-reference-archived"
    receipt = submit(runs, source_app, key, body, 202)
    _, reference_jobs = successful(receipt, source_app)
    assert set(supplier.jobs) == before | set(reference_jobs.values())
    advance_retention(directory, pg_env, source_request, expire=True)
    call(port, download_url, 404, headers=source_app)
    assert submit(runs, source_app, "artifact-reference-expired", body, 404) == unavailable
    assert submit(runs, source_app, key, body, 200) == {**receipt, "replayed": True}
    submit(runs, source_app, key, wrong_output, 409)
    assert set(supplier.jobs) == before | set(reference_jobs.values())
    print("PASS retained workflow input references verified exact WAV bytes, app and client ownership, "
          "raw artifact denial, and replay after expiry", flush=True)
    return tuple(trial_jobs.values()) + tuple(source_jobs.values()) + tuple(reference_jobs.values())


def run(gateway, directory, settings, session, account, project, *, include_batch=False):
    connection = urlsplit(settings["DATABASE_URL"])
    pg_env = dict(settings, PGHOST=connection.hostname, PGPORT=str(connection.port),
                  PGUSER=connection.username, PGPASSWORD=connection.password,
                  PGDATABASE=connection.path.removeprefix("/"))

    def staged_count(*, large=False):
        sql = """SELECT count(*) FROM gateway_provider_workflow_frames stage
                 JOIN gateway_provider_runs run USING (request_id)"""
        if large:
            sql += """ WHERE octet_length(stage.encrypted_png) > 512 * 1024
                         AND octet_length(run.request_payload) <= 32 * 1024"""
        return int(command(postgres_bin() / "psql", "-XAtw", "-c", sql, cwd=directory, env=pg_env))

    with ExitStack() as services:
        supplier = services.enter_context(serve(ThreadingHTTPServer((HOST, 0), Fixture)))
        media_port, media_key = loopback_port(), token_hex(32)
        services.enter_context(service("workflow-transcription-audio",
            [sys.executable, "-B", MEDIA_TOOLS / "server.py", "--pack", "studio",
             "--host", HOST, "--port", str(media_port), "--state", directory / "workflow-transcription-tools"],
            directory, {"PATH": settings["PATH"], "LANG": settings["LANG"], "TOKENCRAFT_MEDIA_SERVICE_TOKEN": media_key},
            lambda: ready(media_port)))
        registry = directory / "workflow-transcription-tools.json"
        registry.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "workflow-transcription-audio", "revision": "v1", "origin": f"http://{HOST}:{media_port}/",
            "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_WORKFLOW_TRANSCRIPTION",
            "manifest": str(MEDIA_TOOLS / "studio.manifest.json"),
            "account": account, "projects": [project],
        }]}))
        settings = dict(settings, TOKENCRAFT_WORKFLOW_TOOL_BINDINGS=str(registry),
                        TOKENCRAFT_CONNECTOR_TOKEN_WORKFLOW_TRANSCRIPTION=media_key)
        supplier.jobs = {}
        supplier.staged_count = staged_count
        port = loopback_port()
        env = dict(config(directory, supplier.server_port, settings), API_GATEWAY_PORT=str(port))
        with service("parity-inference", [gateway], directory, env, lambda: ready(port)):
            def credential(client):
                key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}",
                              201, headers=session, method="POST", body={
                                  "name": client, "client_ref": client,
                                  "scopes": ["requests:submit", "requests:read"],
                              })
                return {"Authorization": f"Bearer {key['token']}"}
            auth = credential("inference-client")
            sibling = credential("sibling-client")
            requests = verify_operations(port, auth)
            requests += (verify_archived_speech(port, directory, pg_env, auth, sibling, supplier, requests[0]),)
            requests += verify_large_results(port, auth, directory, settings)
            if include_batch:
                requests += verify_batch(port, auth, sibling)
            workflow_requests = verify_workflow_speech(port, directory, pg_env, session, account, project, auth)
            draft_speech = workflow_requests[0]
            workflow_requests += verify_workflow_transcription(port, session, account, project, supplier)
            workflow_requests += verify_workflow_artifact_inputs(port, directory, pg_env, session, account, project,
                                                                 supplier, draft_speech)
            assert set(supplier.jobs) == set(requests + workflow_requests)
            usage, _ = call(port, f"/v1/usage?account_id={account}&project_id={project}"
                            "&client_ref=inference-client", 200, headers=session)
            assert usage["totals"]["requests"] == len(requests)
            assert staged_count() == 0, "terminal runs must release the staged dispatch bytes"
            print("PASS speech, transcription, embeddings, and rerank use the same pinned "
                  "connector queue, staged scoped WAVs, verified results, trace, usage, and replay", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    parser.add_argument("--batch", action="store_true")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-parity-inference.") as directory:
        rehearse(args.gateway.resolve(), args.admin.resolve(), Path(directory),
                 verification=partial(run, include_batch=args.batch))
