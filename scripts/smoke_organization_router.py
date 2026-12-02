"""Verify opt-in project routing across two disposable PostgreSQL cells."""

import argparse
from contextlib import ExitStack
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory

from smoke_cell_faults import FORWARDED, eventually
from smoke_workflow_contract import HOST, ROOT, backpressure_api, call, command, loopback_port, rehearse, service


PROXIES = ROOT / "deploy/haproxy"
IMAGE = {"model": "runtime_image", "task": "text_to_image", "prompt": "Synthetic router fixture",
         "aspect_ratio": "4:3", "count": 1}


def project_key(port, session, account, project):
    key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                  method="POST", headers=session,
                  body={"name": "Router fixture", "scopes": ["requests:submit", "requests:read"]})
    return key["token"]


def cell_proxy(stack, directory, env, trust, api, *, cloudflare_tunnel=False):
    port = loopback_port()
    config = directory / f"cell-proxy-{port}.cfg"
    source = (PROXIES / "cell-api.cfg").read_text()
    config.write_text("\n".join(
        f"    server fixture {HOST}:{api} check" if line.strip().startswith("server-template ") else line
        for line in source.splitlines()
    ) + "\n")
    settings = dict(env, TOKENCRAFT_LB_BIND=f"{HOST}:{port}",
                    TOKENCRAFT_LB_TRUSTED_INGRESS_FILE=str(trust), TOKENCRAFT_LB_MAX_CONNECTIONS="64",
                    TOKENCRAFT_LB_CONNECTIONS_PER_API="16", TOKENCRAFT_LB_ENABLE_IP_RATE_LIMIT="false",
                    TOKENCRAFT_LB_CLOUDFLARE_TUNNEL="true" if cloudflare_tunnel else "false")
    stack.enter_context(service("cell-proxy", ["haproxy", "-db", "-f", config], directory, settings,
                                lambda: call(port, "/_tokencraft/ingress-ready", 200)[0] == b""))
    return port


def verify(gateway, directory, left, right):
    trust = directory / "trust.txt"
    trust.write_text(f"{HOST}/32\n")
    port = loopback_port()
    keys = directory / "project-keys.map"
    placements = directory / "placements.map"
    backends = directory / "backends.cfg"
    config = PROXIES / "organization-router.cfg"
    expected_routes, key_rows, placement_rows, backend_sections = [], [], [], []
    fixture_only_key = "tc_project_" + "a" * 64
    unassigned_key = "tc_project_" + "b" * 64
    withdrawn_cell_key = "tc_project_" + "d" * 64

    with ExitStack() as stack:
        for cell, (cell_dir, settings, session, account, project) in zip(("left", "right"), (left, right)):
            api_stack = stack.enter_context(ExitStack())
            api = api_stack.enter_context(backpressure_api(gateway, cell_dir, settings))
            key = project_key(api, session, account, project)
            proxy = cell_proxy(stack, cell_dir, settings, trust, api)
            if cell == "left":
                cloudflare = cell_proxy(stack, cell_dir, settings, trust, api, cloudflare_tunnel=True)
                call(cloudflare, "/ready", 400, headers=FORWARDED)
                call(cloudflare, "/ready", 400, headers={"CF-Connecting-IP": "invalid"})
                call(cloudflare, "/ready", 400, headers={"CF-Connecting-IP": "192.0.2.42, 192.0.2.43"})
                call(cloudflare, "/ready", 200,
                     headers={"CF-Connecting-IP": "2001:db8::1", "X-Forwarded-For": "invalid, 192.0.2.43"})
            expected_routes.append((key, proxy, api_stack))
            key_rows.append(f"{sha256(key.encode()).hexdigest()} {account}\n")
            placement_rows.append(f"{account} {cell}\n")
            backend_sections.append(f"backend cell-{cell} from organization_router_http\n"
                                    "    option httpchk GET /_tokencraft/ingress-ready\n"
                                    f"    server ingress {HOST}:{proxy} check inter 100ms fall 1 rise 1\n")
        # Publish fixture digests without creating their corresponding live project keys.
        key_rows.append(f"{sha256(fixture_only_key.encode()).hexdigest()} {left[3]}\n")
        key_rows.append(f"{sha256(unassigned_key.encode()).hexdigest()} unassigned\n")
        key_rows.append(f"{sha256(withdrawn_cell_key.encode()).hexdigest()} withdrawn\n")
        placement_rows.append("withdrawn withdrawn\n")
        backend_sections.append("backend cell-withdrawn from organization_router_http\n")
        keys.write_text("".join(key_rows))
        placements.write_text("".join(placement_rows))
        backends.write_text("\n".join(backend_sections))
        env = dict(left[1], TOKENCRAFT_ROUTER_BIND=f"{HOST}:{port}", TOKENCRAFT_ROUTER_MAX_CONNECTIONS="128",
                   TOKENCRAFT_ROUTER_TRUSTED_INGRESS_FILE=str(trust),
                   TOKENCRAFT_ROUTER_PROJECT_KEYS_MAP=str(keys), TOKENCRAFT_ROUTER_PLACEMENTS_MAP=str(placements))
        args = ["haproxy", "-f", config, "-f", backends]
        command(*args, "-c", cwd=directory, env=env)
        stack.enter_context(service("organization-router", [*args, "-db"], directory, env,
                                    lambda: call(port, "/_tokencraft/router-ready", 200)[0] == b""))

        def bearer(key):
            return {**FORWARDED, "Authorization": f"bEaReR  {key}"}

        def submit(key, expected):
            return call(port, "/v1/image", expected, method="POST", body=IMAGE,
                        headers={**bearer(key), "Idempotency-Key": "same-key-in-both-cells"})

        left_key, left_proxy, left_api = expected_routes[0]
        right_key, _, _ = expected_routes[1]
        for key, _, _ in expected_routes:
            eventually(lambda: call(port, "/v1/requests", (200, 503), headers=bearer(key))[1].get("Retry-After") is None,
                       "organization route to become ready")
        call(port, "/v1/requests", 401, headers=bearer("tc_project_" + "c" * 64))
        call(port, "/v1/requests", 401, headers=bearer(fixture_only_key))
        _, missing_route = call(port, "/v1/requests", 503, headers=bearer(unassigned_key))
        assert missing_route["Retry-After"] == "5" and missing_route["Cache-Control"] == "no-store"
        # An empty backend produces HAProxy's own 503 with a default cache policy.
        _, withdrawn = call(port, "/v1/requests", 503, headers=bearer(withdrawn_cell_key))
        assert withdrawn.get_all("Retry-After") == ["5"], withdrawn.get_all("Retry-After")
        assert withdrawn.get_all("Cache-Control") == ["no-store"], withdrawn.get_all("Cache-Control")
        call(port, "/v1/requests", 401, headers={**bearer(left_key), "X-API-Key": "duplicate"})
        call(port, "/v1/requests", 400, headers={"Authorization": f"Bearer {left_key}"})
        call(port, "/internal/capacity", 403, headers=bearer(left_key))

        left_receipt, _ = submit(left_key, 202)
        right_receipt, _ = submit(right_key, 202)
        assert left_receipt["id"] != right_receipt["id"]
        call(port, left_receipt["status_url"], 404, headers=bearer(right_key))
        call(port, right_receipt["status_url"], 404, headers=bearer(left_key))
        assert submit(left_key, (200, 202))[0]["id"] == left_receipt["id"]
        assert submit(right_key, (200, 202))[0]["id"] == right_receipt["id"]

        left_api.close()
        eventually(lambda: call(left_proxy, "/_tokencraft/ingress-ready", (200, 503))[1].get("Retry-After") == "5",
                   "left proxy to withdraw its API")
        _, headers = submit(left_key, 503)
        assert headers.get_all("Retry-After") == ["5"], headers.get_all("Retry-After")
        assert "no-store" in headers.get("Cache-Control", ""), headers.get_all("Cache-Control")
        assert submit(right_key, (200, 202))[0]["id"] == right_receipt["id"]
        stack.enter_context(backpressure_api(gateway, left[0], left[1]))

        def original_receipt_readable():
            result, _ = call(port, left_receipt["status_url"], (200, 503), headers=bearer(left_key))
            return isinstance(result, dict) and result.get("id") == left_receipt["id"]

        eventually(original_receipt_readable, "left cell to become ready through the router")
        assert submit(left_key, (200, 202))[0]["id"] == left_receipt["id"]
        print("PASS project keys routed to separate writers, recovered receipts, and isolated a home-cell outage")


def main(gateway, admin, directory):
    def run_left(_gateway, cell_dir, settings, session, account, project):
        left = (cell_dir, settings, session, account, project)

        def run_right(_gateway, peer_dir, peer_settings, peer_session, peer_account, peer_project):
            verify(gateway, directory, left, (peer_dir, peer_settings, peer_session, peer_account, peer_project))

        right_dir = directory / "right"
        right_dir.mkdir()
        rehearse(gateway, admin, right_dir, verification=run_right)

    left_dir = directory / "left"
    left_dir.mkdir()
    rehearse(gateway, admin, left_dir, verification=run_left)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-organization-router-") as temporary:
        main(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(temporary))
