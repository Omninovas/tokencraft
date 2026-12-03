"""Exercise the public console release gate on two disposable loopback origins."""

from contextlib import ExitStack
from gzip import compress
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import subprocess
import unittest
from urllib.parse import urlsplit

from smoke_cell_faults import serve


ROOT = Path(__file__).resolve().parents[1]
REVISION = "a" * 40
CONSOLE_HTML = (b'<!doctype html><script type="module" src="/assets/index-Fixture.js"></script>'
                b'<link rel="stylesheet" href="/assets/index-Fixture.css"><main id="root">Fixture console</main>')
CONSOLE_ASSETS = {
    "/assets/index-Fixture.js": (200, "application/javascript", b"export {};\n"),
    "/assets/index-Fixture.css": (200, "text/css", b"main{display:block}\n"),
}
CONSOLE_DIGESTS = {path.lstrip("/"): sha256(data).hexdigest() for path, (_, _, data) in CONSOLE_ASSETS.items()}
ASSETS = {
    "/openapi.json": "contracts/openapi.json",
    "/docs/openapi.json": "contracts/openapi.json",
    "/v1/schemas/primitives": "crates/core/provider-mapping/schemas/v1.json",
    "/catalog/artcraft-v1.json": "catalog/artcraft-v1.json",
}


class ConsoleFixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        route = urlsplit(self.path).path
        if self.server.static_only and (route.startswith("/v1/") or route in {"/ready", "/openapi.json"}):
            self.send_error(404)
            return
        status = 200
        content_type = "application/json"
        headers = {}
        if route == "/" or (self.server.static_preview and route in {"/docs/api", "/login"}):
            content_type = self.server.console_type
            headers.update(self.server.preview_headers)
            headers["Content-Encoding"] = "gzip"
            data = compress(self.server.console_html)
        elif route == "/ready":
            index = self.server.ready_calls
            self.server.ready_calls += 1
            state, headers = self.server.ready_responses[min(index, len(self.server.ready_responses) - 1)]
            data = json.dumps({"ready": state}).encode()
        elif route in ASSETS:
            data = (ROOT / ASSETS[route]).read_bytes()
        elif route == "/release.json":
            headers = self.server.release_headers
            data = json.dumps(self.server.release_manifest).encode()
        elif route in self.server.console_assets:
            status, content_type, data = self.server.console_assets[route]
            headers["Content-Encoding"] = "gzip"
            data = compress(data)
        elif route in {"/v1/rate-limits", "/v1/auth/me"}:
            status = 401
            headers = {"Cache-Control": "private, no-store"}
            if route == "/v1/auth/me" and self.server.session_age is not None:
                headers["Age"] = self.server.session_age
            if self.server.cors_origin and self.headers.get("Origin") == self.server.cors_origin:
                headers.update({"Access-Control-Allow-Origin": self.server.cors_origin,
                                "Access-Control-Allow-Credentials": "true"})
            data = b'{"error":{"code":"unauthorized"}}'
        else:
            self.send_error(404)
            return
        if route.startswith("/v1/") or (route == "/openapi.json" and self.server.gateway_origin):
            revision = self.server.route_revisions.get(route, self.server.default_revision)
            if revision is not None:
                headers["TokenCraft-Source-Revision"] = revision
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        for key, value in headers.items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(data)


def release_gate(console_ready, gateway_ready, revision=REVISION, *, console_session_age=None,
                 console_route_revisions=None, console_html=CONSOLE_HTML, console_type="text/html; charset=utf-8",
                 release_headers=None, asset_responses=None, asset_digests=None, build_manifest=None,
                 separate_api=False, cross_origin_allowed=True, stamped_api_origin=None,
                 static_preview=False, preview_headers=None, gateway_revision=None):
    with ExitStack() as stack:
        servers = []
        for responses in (console_ready, gateway_ready):
            server = stack.enter_context(serve(ThreadingHTTPServer(("127.0.0.1", 0), ConsoleFixture)))
            server.ready_calls = 0
            server.ready_responses = responses
            server.session_age = console_session_age if not servers else None
            server.route_revisions = (console_route_revisions or {}) if not servers else {}
            server.gateway_origin = bool(servers)
            server.static_only = (separate_api or static_preview) and not server.gateway_origin
            server.static_preview = static_preview and not server.gateway_origin
            server.preview_headers = preview_headers or {}
            server.cors_origin = None
            server.default_revision = gateway_revision if gateway_revision is not None else revision
            server.console_html = console_html
            server.console_type = console_type
            server.console_assets = {**CONSOLE_ASSETS, **(asset_responses or {})}
            server.console_digests = CONSOLE_DIGESTS if asset_digests is None else asset_digests
            server.release_headers = {"Cache-Control": "no-store"} if release_headers is None else release_headers
            servers.append(server)
        origins = [f"http://127.0.0.1:{server.server_port}" for server in servers]
        manifest = {"source_revision": REVISION, "index_sha256": sha256(CONSOLE_HTML).hexdigest(),
                    "assets_sha256": servers[0].console_digests}
        args = ["bash", str(ROOT / "scripts/smoke_hosted_console.sh")]
        if separate_api:
            args.append("--separate-api")
            manifest["api_origin"] = stamped_api_origin or origins[1]
            build_manifest = manifest
            if cross_origin_allowed:
                servers[1].cors_origin = origins[0]
        servers[0].release_manifest = manifest
        if static_preview:
            args.extend(["--static-preview", origins[0]])
            manifest["static_preview"] = True
            if build_manifest is None:
                build_manifest = manifest
        else:
            args.extend(origins)
        if revision is not None:
            args.append(revision)
        if build_manifest is not None:
            directory = Path(stack.enter_context(TemporaryDirectory()))
            manifest = directory / "release.json"
            manifest.write_text(json.dumps(build_manifest), encoding="utf-8")
            args.append(str(manifest))
        environment = {**os.environ, "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"}
        environment.pop("TOKENCRAFT_GATEWAY_SOURCE_REVISION", None)
        if gateway_revision is not None:
            environment["TOKENCRAFT_GATEWAY_SOURCE_REVISION"] = gateway_revision
        observed = subprocess.run(args, env=environment, capture_output=True, text=True, timeout=15)
        return observed, [server.ready_calls for server in servers]


class HostedConsoleReadinessTest(unittest.TestCase):
    fresh = {"TokenCraft-Source-Revision": REVISION, "Cache-Control": "no-store"}

    def test_static_preview_verifies_navigation_without_calling_the_gateway(self):
        headers = {"Content-Security-Policy": "default-src 'none'", "X-Robots-Tag": "noindex"}
        observed, calls = release_gate([], [], static_preview=True, preview_headers=headers)
        self.assertEqual(observed.returncode, 0, observed.stdout + observed.stderr)
        self.assertEqual(calls, [0, 0])
        self.assertIn("PASS preview homepage, docs and sign-in navigation", observed.stdout)

        rejected, _ = release_gate([], [], static_preview=True,
                                   preview_headers={"Content-Security-Policy": headers["Content-Security-Policy"]})
        self.assertEqual(rejected.returncode, 1, rejected.stdout + rejected.stderr)
        self.assertIn("must serve the release HTML with CSP and noindex", rejected.stderr)

    def test_fresh_ready_and_revision_are_read_together_from_each_origin(self):
        observed, calls = release_gate([(True, self.fresh)], [(True, {**self.fresh, "Age": "0"})],
                                       console_session_age="0")
        self.assertEqual(observed.returncode, 0, observed.stderr)
        self.assertEqual(calls, [1, 1])

    def test_console_only_release_checks_the_pinned_gateway_and_current_console(self):
        older_gateway = "b" * 40
        build = {"source_revision": REVISION, "index_sha256": sha256(CONSOLE_HTML).hexdigest(),
                 "assets_sha256": CONSOLE_DIGESTS}
        pinned = [(True, {**self.fresh, "TokenCraft-Source-Revision": older_gateway})]
        current = [(True, self.fresh)]
        observed, _ = release_gate(pinned, pinned, build_manifest=build, gateway_revision=older_gateway)
        self.assertEqual(observed.returncode, 0, observed.stdout + observed.stderr)

        rejected, _ = release_gate(current, current, build_manifest=build, gateway_revision=older_gateway)
        self.assertEqual(rejected.returncode, 1, rejected.stdout + rejected.stderr)
        self.assertIn("FAIL gateway /ready", rejected.stderr)

    def test_rejects_cached_and_storable_ready_responses(self):
        for headers in ({**self.fresh, "Age": "30"}, {"TokenCraft-Source-Revision": REVISION}):
            with self.subTest(headers=headers):
                observed, _ = release_gate([(True, headers)], [(True, self.fresh)])
                self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
                self.assertIn("FAIL console /ready", observed.stderr)

    def test_cannot_combine_healthy_previous_revision_with_unready_expected_revision(self):
        previous = {**self.fresh, "TokenCraft-Source-Revision": "b" * 40}
        for responses in ([(True, previous), (False, self.fresh)], [(False, self.fresh)]):
            with self.subTest(responses=responses):
                observed, _ = release_gate(responses, [(True, self.fresh)])
                self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
                self.assertIn("FAIL console /ready", observed.stderr)

    def test_unversioned_check_keeps_supporting_unstamped_gateways(self):
        observed, calls = release_gate([(True, {})], [(True, {})], revision=None)
        self.assertEqual(observed.returncode, 0, observed.stderr)
        self.assertEqual(calls, [1, 1])

    def test_checks_separate_api_origin_and_credentialed_cors_without_a_console_proxy(self):
        ready = [(True, self.fresh)]
        good, calls = release_gate(ready, ready, separate_api=True)
        self.assertEqual(good.returncode, 0, good.stderr)
        self.assertEqual(calls, [0, 1])
        no_cors, _ = release_gate(ready, ready, separate_api=True, cross_origin_allowed=False)
        self.assertEqual(no_cors.returncode, 1, no_cors.stderr)
        self.assertIn("must allow credentialed requests", no_cors.stderr)
        wrong_api, _ = release_gate(ready, ready, separate_api=True, stamped_api_origin="https://other.example")
        self.assertEqual(wrong_api.returncode, 1, wrong_api.stderr)
        self.assertIn("must name the separate gateway origin", wrong_api.stderr)

    def test_cached_session_denial_fails_even_with_non_storable_policy(self):
        observed, _ = release_gate([(True, self.fresh)], [(True, self.fresh)], console_session_age="30")
        self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
        self.assertIn("FAIL console /v1/auth/me", observed.stderr)

    def test_rejects_a_console_document_from_a_different_build(self):
        observed, _ = release_gate([(True, self.fresh)], [(True, self.fresh)],
                                   console_html=b"<!doctype html><p>Earlier console release</p>")
        self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
        self.assertIn("FAIL console / must match the release HTML", observed.stderr)

    def test_rejects_console_html_served_as_plain_text(self):
        observed, _ = release_gate([(True, self.fresh)], [(True, self.fresh)], console_type="text/plain")
        self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
        self.assertIn("FAIL console / must match the release HTML", observed.stderr)

    def test_rejects_a_cached_or_storable_console_release_manifest(self):
        for headers in ({"Cache-Control": "no-store", "Age": "30"}, {}):
            with self.subTest(headers=headers):
                observed, _ = release_gate([(True, self.fresh)], [(True, self.fresh)], release_headers=headers)
                self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
                self.assertIn("FAIL console /release.json", observed.stderr)

    def test_rejects_a_missing_script_or_asset_from_another_build(self):
        for path, response in (
            ("/assets/index-Fixture.js", (404, "text/html", b"<p>missing</p>")),
            ("/assets/index-Fixture.js", (200, "text/html", CONSOLE_ASSETS["/assets/index-Fixture.js"][2])),
            ("/assets/index-Fixture.css", (200, "text/css", b"main{display:none}\n")),
        ):
            with self.subTest(path=path, status=response[0], content_type=response[1]):
                observed, _ = release_gate([(True, self.fresh)], [(True, self.fresh)],
                                           asset_responses={path: response})
                self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
                self.assertIn(f"FAIL console {path}", observed.stderr)
                self.assertIn("PASS console / and release HTML digest", observed.stdout)

    def test_rejects_asset_manifest_without_safe_static_paths(self):
        digest = CONSOLE_DIGESTS["assets/index-Fixture.js"]
        for value in ({}, {"assets/../index.js": digest}, {"https://example.test/entry.js": digest},
                      {"assets/example.js": "a" * 63}, {**CONSOLE_DIGESTS, "assets/extra.js": None}):
            with self.subTest(assets=value):
                observed, _ = release_gate([(True, self.fresh)], [(True, self.fresh)], asset_digests=value)
                self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
                self.assertIn("FAIL console /release.json", observed.stderr)

    def test_requires_each_html_linked_bundle_in_the_manifest(self):
        for omitted in CONSOLE_DIGESTS:
            with self.subTest(omitted=omitted):
                digests = {name: digest for name, digest in CONSOLE_DIGESTS.items() if name != omitted}
                observed, _ = release_gate(
                    [(True, self.fresh)], [(True, self.fresh)], asset_digests=digests,
                    asset_responses={f"/{omitted}": (404, "text/html", b"Missing fixture bundle")},
                )
                self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
                self.assertIn("must list the entry script and each JavaScript or CSS file", observed.stderr)

    def test_checks_the_deployed_manifest_against_a_trusted_build(self):
        lazy = "/assets/Settings-Fixture.js"
        payload = b"export const settings = {};"
        digests = {**CONSOLE_DIGESTS, lazy[1:]: sha256(payload).hexdigest()}
        build = {"source_revision": REVISION, "index_sha256": sha256(CONSOLE_HTML).hexdigest(),
                 "assets_sha256": digests}
        ready = [(True, self.fresh)]
        release_headers = {"Cache-Control": "no-store", "Age": "30"}
        good, _ = release_gate(ready, ready, build_manifest=build, asset_digests=digests,
                               release_headers=release_headers,
                               asset_responses={lazy: (200, "text/javascript", payload)})
        self.assertEqual(good.returncode, 0, good.stderr)

        incomplete, _ = release_gate(ready, ready, build_manifest=build, release_headers=release_headers)
        self.assertEqual(incomplete.returncode, 1, incomplete.stdout + incomplete.stderr)
        self.assertIn("must match the manifest from the release build", incomplete.stderr)

        wrong, calls = release_gate(ready, ready, build_manifest={**build, "source_revision": "b" * 40})
        self.assertEqual(wrong.returncode, 2, wrong.stdout + wrong.stderr)
        self.assertEqual(calls, [0, 0])

    def test_versioned_check_requires_each_proxied_response_to_match_readiness(self):
        for route, revision in (("/v1/schemas/primitives", "b" * 40), ("/v1/rate-limits", None),
                                ("/v1/auth/me", "b" * 40)):
            with self.subTest(route=route, revision=revision):
                observed, _ = release_gate([(True, self.fresh)], [(True, self.fresh)],
                                           console_route_revisions={route: revision})
                self.assertEqual(observed.returncode, 1, observed.stdout + observed.stderr)
                self.assertIn(f"FAIL console {route}", observed.stderr)
                self.assertIn("PASS console /ready and gateway source revision", observed.stdout)


if __name__ == "__main__":
    unittest.main()
