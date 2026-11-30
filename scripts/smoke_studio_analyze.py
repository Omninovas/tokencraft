"""Run the Studio Analyze media acceptance case against an isolated TokenCraft database."""

import argparse
import base64
from contextlib import ExitStack
from functools import partial
from hashlib import sha256
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit

from smoke_cell_faults import serve
from smoke_connector_recovery import fixture_png, wait_for_status
from smoke_plugin_inference import Fixture as SpeechProvider, archive_speech, config as inference_config, fixture_speech
from smoke_stream_failover import CHAT, MODEL, configure_chat
from smoke_workflow_contract import HOST, ROOT, call, command, loopback_port, ready, rehearse, service


STUDIO_PAGE = Path("frontend/apps/artcraft/app/src/pages/PageTokenCraft/PageTokenCraft.tsx")
TOKENS = 192
PROMPT = "Compare the photo, sound, clip, and café note."
ANSWER = "The image, recording, video, and note arrived in the quoted order."
DOCUMENT = "The recording accompanies the café scene.\n".encode()
ROLES = ("reference_image", "reference_audio", "reference_video", "document")
MIME = ("image/png", "audio/wav", "video/mp4", "text/plain")


class AnalysisProvider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.path == CHAT and request["model"] == MODEL
        assert not request.get("stream")
        assert request["max_tokens"] == TOKENS
        message, = request["messages"]
        assert message["role"] == "user"
        parts = message["content"]
        assert [part["type"] for part in parts] == ["image_url", "input_audio", "video_url", "file", "text"]
        image, audio, video, document, prompt = parts
        assert prompt["text"] == PROMPT

        def decode_data(value, expected_type):
            prefix, separator, encoded = value.partition(";base64,")
            assert separator and prefix == "data:" + expected_type
            return base64.b64decode(encoded, validate=True)

        assert audio["input_audio"]["format"] == "wav"
        actual = [
            decode_data(image["image_url"]["url"], "image/png"),
            base64.b64decode(audio["input_audio"]["data"], validate=True),
            decode_data(video["video_url"]["url"], "video/mp4"),
            decode_data(document["file"]["file_data"], "text/plain"),
        ]
        assert actual == self.server.expected
        self.server.requests.append(request["max_tokens"])
        response = json.dumps({
            "id": "studio-analyze-provider", "model": MODEL, "usage": {"prompt_tokens": 22, "completion_tokens": 7},
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": ANSWER}}],
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)


def wire_recorder(origin_port, fixture_key, records, archive_analysis):
    archived_analysis = set()

    class Recorder(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            self.relay()

        def do_GET(self):
            self.relay()

        def relay(self):
            if (self.headers.get("Authorization") != f"Bearer {fixture_key}"
                    or not self.path.startswith("/v1/")):
                self.send_error(403, "fixture scope required")
                return
            limit = int(self.headers.get("Content-Length", "0"))
            assert 0 <= limit <= 2 * 1024 * 1024
            body = self.rfile.read(limit) if limit else None
            request_headers = {
                key: value for key, value in self.headers.items()
                if key.lower() not in {"host", "connection"}
            }
            connection = HTTPConnection(HOST, origin_port, timeout=12)
            try:
                connection.request(self.command, self.path, body, request_headers)
                response = connection.getresponse()
                payload = response.read(2 * 1024 * 1024 + 1)
                assert len(payload) <= 2 * 1024 * 1024
                response_headers = response.getheaders()
                status = response.status
            finally:
                connection.close()
            path = urlsplit(self.path).path
            records.append({
                "method": self.command, "path": path, "status": status,
                "idempotency_key": self.headers.get("Idempotency-Key"),
                "request": json.loads(body) if body and self.headers.get_content_type() == "application/json" else None,
                "response": json.loads(payload) if payload and response.headers.get_content_type() == "application/json" else None,
            })
            if archive_analysis and self.command == "GET" and status == 200 and path.endswith("/result"):
                submitted = next((row["response"]["id"] for row in records
                                  if row["method"] == "POST" and row["path"] == "/v1/requests"
                                  and row["status"] == 202), None)
                if submitted and submitted not in archived_analysis and path == f"/v1/requests/{submitted}/result":
                    archive_analysis(submitted)
                    archived_analysis.add(submitted)
            self.send_response(status)
            for key, value in response_headers:
                if key.lower() not in {"connection", "transfer-encoding", "server", "date", "content-length"}:
                    self.send_header(key, value)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    return Recorder


def upload(port, auth, mime, content):
    response, _ = call(port, "/v1/assets", 201, method="POST", body=content, headers={
        **auth, "Content-Type": mime, "X-TokenCraft-Content-Sha256": sha256(content).hexdigest(),
    })
    assert response["sha256"] == sha256(content).hexdigest()
    return response["id"]


def verify(gateway, directory, settings, session, account, project, *, options):
    wav = fixture_speech(seconds=3)
    command("ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi",
            "-i", "color=black:s=64x64:r=2:d=1", "-an", "-c:v", "mpeg4",
            "-threads", "1", "analyze-clip.mp4", cwd=directory, env=settings)
    image = fixture_png((35, 95, 210), 32, 32)
    video = (directory / "analyze-clip.mp4").read_bytes()
    (directory / "analyze-image.png").write_bytes(image)
    (directory / "analyze-document.txt").write_bytes(DOCUMENT)
    assert max(map(len, (image, wav, video, DOCUMENT))) <= 128 * 1024
    exact = 8 + len(PROMPT.encode()) + 4096 + 4096 + 8192 + len(DOCUMENT)

    with ExitStack() as context:
        speech = context.enter_context(serve(ThreadingHTTPServer((HOST, 0), SpeechProvider)))
        speech.jobs = {}
        speech.speech = wav
        analysis = context.enter_context(serve(ThreadingHTTPServer((HOST, 0), AnalysisProvider)))
        analysis.requests = []
        analysis.expected = [image, wav, video, DOCUMENT]
        port = loopback_port()
        env = dict(inference_config(directory, speech.server_port, settings), API_GATEWAY_PORT=str(port))
        chat = configure_chat(directory, analysis.server_port)
        env["TOKENCRAFT_LOCAL_CHAT_BINDINGS"] = chat["TOKENCRAFT_LOCAL_CHAT_BINDINGS"]
        catalog_file = Path(env["TOKENCRAFT_CORE_CATALOG"])
        catalog = json.loads(catalog_file.read_bytes())
        offer, = json.loads(Path(chat["TOKENCRAFT_CORE_CATALOG"]).read_bytes())["offers"]
        offer["capabilities"] = [{
            "kind": "chat", "output": {"formats": ["json"]}, "features": ["text_output"],
            "inputs": {
                role: {"media_types": [mime], "min_count": 0, "max_count": 1, "max_bytes": 128 * 1024}
                for role, mime in zip(ROLES, MIME, strict=True)
            },
        }]
        catalog["offers"].append(offer)
        catalog_file.write_text(json.dumps(catalog))
        context.enter_context(service("studio-analyze-gateway", [gateway], directory, env, lambda: ready(port)))

        def credential(reference):
            key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                          method="POST", headers=session, body={
                              "name": reference, "client_ref": reference,
                              "scopes": ["requests:submit", "requests:read"],
                          })
            return key["token"]

        key = credential("studio-analyze")
        auth = {"Authorization": f"Bearer {key}"}
        sibling = {"Authorization": f"Bearer {credential('studio-analyze-sibling')}"}
        sibling_doc = upload(port, sibling, "text/plain", b"Only the sibling can read this.")
        video_id = upload(port, auth, "video/mp4", video)
        prior, _ = call(port, "/v1/inference", 202, method="POST", body={
            "model": "speech_synthesis",
            "input": {"type": "speech_synthesis", "text": "Scope fixture.", "voice": "studio"},
        }, headers={**auth, "Idempotency-Key": "studio-analyze-prior-speech"})
        wait_for_status(port, prior, auth, "succeeded", timeout=12)
        result, _ = call(port, prior["status_url"] + "/result", 200, headers=auth)
        audio = result["result"]["audio"]["artifact"]
        assert audio["byte_length"] == len(wav)
        audio_metadata = prior["status_url"] + f"/artifacts/{audio['slot']}/metadata"
        if options.retained_speech:
            database = urlsplit(settings["DATABASE_URL"])
            pg_env = dict(settings, PGHOST=database.hostname, PGPORT=str(database.port),
                          PGUSER=database.username, PGPASSWORD=database.password,
                          PGDATABASE=database.path.removeprefix("/"))
            archive_speech(port, directory, pg_env, prior["id"], auth)
            call(port, prior["status_url"] + "/result", 404, headers=auth)
            call(port, audio_metadata, 404, headers=sibling)

        info = {
            "model": MODEL, "prompt": PROMPT, "answer": ANSWER, "max_input_tokens": exact,
            "max_output_tokens": TOKENS, "audio_request_id": prior["id"], "audio_slot": audio["slot"],
            "retained_speech": options.retained_speech, "audio_sha256": sha256(wav).hexdigest(),
            "video_asset_id": video_id, "sibling_document": sibling_doc,
        }
        (directory / "analyze-inputs.json").write_text(json.dumps(info))
        records = []

        def archive_analysis(request_id):
            archive_speech(port, directory, pg_env, request_id, auth)
            call(port, f"/v1/requests/{request_id}/result", 404, headers=auth)
            call(port, f"/v1/requests/{request_id}/content/retrieve", 404, method="POST", headers=sibling)

        recorder = context.enter_context(serve(ThreadingHTTPServer(
            (HOST, 0), wire_recorder(port, key, records, archive_analysis if options.retained_speech else None))))
        print(command("node", Path(__file__).with_name("studio_analyze_browser.mjs").resolve(),
                      cwd=directory, env={
                          "PATH": settings["PATH"], "LANG": settings["LANG"],
                          "TC_ANALYZE_STUDIO_PAGE": str(options.studio_page),
                          "TC_ANALYZE_FRONTEND_DEPS": str(options.frontend_dependencies),
                          "TC_ANALYZE_PLAYWRIGHT": str(options.playwright),
                          "TC_ANALYZE_CHROMIUM": str(options.chromium),
                          "TC_ANALYZE_RELAY": str(options.relay),
                          "TC_ANALYZE_GATEWAY": f"http://{HOST}:{recorder.server_port}",
                          "TC_ANALYZE_KEY": key,
                      }), flush=True)

        admissions = [row for row in records if row["method"] == "POST" and row["path"] == "/v1/requests"]
        admission, = admissions
        assert admission["status"] == 202
        request = admission["request"]
        receipt = admission["response"]
        assert request["app_ref"] == "artcraft_studio"
        quote, = [row["response"] for row in records if row["method"] == "POST"
                  and row["path"] == "/v1/quotes/scoped" and row["status"] == 200]
        assert request["quote_id"] == quote["id"] and request["input"] == quote["input"]
        assert request["input"]["workload"] == {"kind": "text", "max_input_tokens": exact, "max_output_tokens": TOKENS}
        assets = request["input"]["operation"]["assets"]
        assert [asset["kind"] for asset in assets] == list(ROLES)
        assert assets[1]["source"] == {"type": "artifact", "request_id": prior["id"], "slot": audio["slot"]}
        if options.retained_speech:
            assert any(row["path"] == audio_metadata and row["status"] == 200 and
                       row["response"]["sha256"] == sha256(wav).hexdigest() for row in records)
            def statuses(suffix):
                return [row["status"] for row in records if row["path"] == prior["status_url"] + suffix]
            assert statuses("/result") == [404]
            assert statuses(f"/artifacts/{audio['slot']}") == [404]
            assert statuses(f"/content/artifacts/{audio['slot']}") == [200]
            print("PASS Studio resolved retained audio by metadata and reused its verified bytes without re-upload")
        assert assets[2]["source"] == {"type": "upload", "id": video_id}
        assert assets[0]["source"]["type"] == assets[3]["source"]["type"] == "upload"
        assert request["messages"] == [{
            "role": "user",
            "content": [
                *({"type": "asset", "asset": asset} for asset in assets),
                {"type": "text", "text": PROMPT},
            ],
        }]
        assert any(row["status"] == 404 and
                   (row["path"] == "/v1/assets/" + sibling_doc or row["path"] == "/v1/quotes/scoped")
                   for row in records)
        assert any(row["path"] == "/v1/requests/receipt" and row["idempotency_key"] == admission["idempotency_key"]
                   and row["response"] == receipt for row in records)

        if options.retained_speech:
            warm_results = [row["status"] for row in records if row["path"] == receipt["status_url"] + "/result"]
            assert warm_results == [200, 404, 404]
            archived, repeated = [row for row in records if row["path"] == receipt["status_url"] + "/content/retrieve"]
            assert archived["status"] == repeated["status"] == 200
            assert archived["response"]["input"]["messages"] and archived["response"]["phase"] == "archived"
            assert archived["response"]["result"]["text"] == ANSWER
        status, _ = call(port, receipt["status_url"], 200, headers=auth)
        assert status["status"] == "succeeded" and status["quote"]["id"] == quote["id"]
        assert status["quote"]["input"]["operation"]["assets"] == assets
        trace, _ = call(port, receipt["status_url"] + "/trace", 200, headers=auth)
        assert trace["evidence"]["routing"]["admitted_offer_id"] == MODEL
        attempt, = trace["evidence"]["routing"]["attempts"]
        assert attempt["state"] == "succeeded"
        call(port, receipt["status_url"] + "/result", 404, headers=sibling)
        usage, _ = call(port, f"/v1/usage?account_id={account}&project_id={project}&client_ref=studio-analyze",
                        200, headers=session)
        assert usage["totals"]["requests"] == 2 and len(speech.jobs) == 1 and len(analysis.requests) == 1
        print("PASS the gateway received one native admission in the quoted scope; the provider saw all exact media bytes and one analysis dispatch")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path, help="TokenCraft api-gateway executable")
    parser.add_argument("admin", type=Path, help="matching TokenCraft admin-cli executable")
    parser.add_argument("--studio-checkout", required=True, type=Path, help="ArtCraft source checkout")
    parser.add_argument("--relay", required=True, type=Path, help="studio-browser-relay executable built from that checkout")
    parser.add_argument("--playwright", required=True, type=Path, help="installed Playwright index.mjs")
    parser.add_argument("--chromium", required=True, type=Path, help="installed Chromium or headless shell executable")
    parser.add_argument("--retained-speech", action="store_true",
                        help="archive the speech before Studio references it and verify archived analysis recovery")
    parser.add_argument("--frontend-dependencies", type=Path, default=ROOT / "frontend/node_modules",
                        help="directory containing React, React DOM, and esbuild")
    options = parser.parse_args()
    options.studio_page = (options.studio_checkout / STUDIO_PAGE).resolve()
    options.frontend_dependencies = options.frontend_dependencies.resolve()
    for name in ("gateway", "admin", "relay", "playwright", "chromium"):
        value = getattr(options, name).resolve()
        if not value.is_file() or (name != "playwright" and not os.access(value, os.X_OK)):
            parser.error(f"{name} is missing or unusable: {value}")
        setattr(options, name, value)
    if not options.studio_page.is_file():
        parser.error(f"the Studio page was not found in the ArtCraft checkout: {options.studio_page}")
    for package in ("esbuild/lib/main.js", "react/package.json", "react-dom/package.json"):
        if not (options.frontend_dependencies / package).is_file():
            parser.error(f"missing {package} in {options.frontend_dependencies}")

    with TemporaryDirectory(prefix="studio-analyze-media-") as directory:
        rehearse(options.gateway, options.admin, Path(directory), verification=partial(verify, options=options))


if __name__ == "__main__":
    main()
