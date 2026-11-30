"""Exercise generalized managed billing and scoped rate verification against PostgreSQL."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from datetime import datetime, timezone
import json
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory
from threading import Event
from time import sleep
from urllib.parse import urlsplit

from smoke_cell_faults import Connector, ConnectorHandler, eventually, serve
from smoke_connector_recovery import fixture_png, wait_for_status
from smoke_provider_credentials import credential_denial_while_waiting, credential_fixture_database
from smoke_workflow_contract import HOST, ROOT, call, loopback_port, provision, ready, rehearse, service

ADMIN = "/v1/admin/cost-reconciliation"
ENDPOINT = "synthetic/priced-image"


class BillingConnector(ConnectorHandler):
    def do_POST(self):
        if self.path != "/v1/chat/completions":
            return super().do_POST()
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        handle = "chat-supplier-" + token_hex(12)
        model = payload["model"]
        billing = {"prompt_tokens": 2, "completion_tokens": 3, "cost": 0.002}
        if not payload.get("stream"):
            return self.reply(200, {"id": handle, "model": model, "choices": [{
                "message": {"content": "Fixture answer"}, "finish_reason": "stop",
            }], "usage": billing})
        parts = [
            {"id": handle, "model": model, "choices": [{"index": 0, "delta": {"content": "Fixture answer"}}]},
            {"id": handle, "model": model, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            {"id": handle, "model": model, "choices": [], "usage": billing},
        ]
        frames = "".join("data: " + json.dumps(frame) + "\n\n" for frame in parts) + "data: [DONE]\n\n"
        return self.reply(200, frames.encode(), "text/event-stream")

    def do_GET(self):
        parts = urlsplit(self.path).path.strip("/").split("/")
        if len(parts) == 5 and parts[:2] == ["v1", "jobs"] and parts[3:] == ["artifacts", "0"]:
            if self.authorized() and parts[2] in self.server.rectangular:
                return self.reply(200, fixture_png((35, 95, 210), 32, 24), "image/png")
        if len(parts) in (3, 4) and parts[:2] == ["v1", "jobs"]:
            handle = parts[2]
            if not self.authorized() or handle not in self.server.jobs:
                return self.reply(404, {})
            if len(parts) == 4 and parts[3] == "billing":
                with self.server.lock:
                    evidence = self.server.lookup_reports.get(handle)
                    held = handle == self.server.held_billing_handle
                if held:
                    self.server.held_billing_started.set()
                    self.server.release_billing.wait(8)
                if evidence is None:
                    return self.reply(404, {})
                if evidence == "malformed":
                    return self.reply(200, {"version": 1, "handle": handle})
                return self.reply(200, {"version": 1, "handle": handle, "billing_evidence": evidence})
            if len(parts) == 3:
                with self.server.lock:
                    evidence = self.server.inline_reports.get(handle)
                result = {"version": 1, "handle": handle, "status": "succeeded"}
                if evidence is not None and self.headers.get("x-tokencraft-billing-evidence") == "1":
                    result["billing_evidence"] = evidence
                return self.reply(200, result)
        return super().do_GET()


def receipt(handle, name, measurement, endpoint=ENDPOINT):
    return {
        "supplier_request_id": f"synthetic-{handle}",
        "endpoint_id": endpoint,
        "evidence_id": name,
        "observed_at": datetime.now(timezone.utc).isoformat(),
        "measurement": measurement,
    }


def charge(amount, finality="final"):
    return {"kind": "charge", "amount_usd_nanos": str(amount), "finality": finality}


def verify_rate_authority(port, db, hold, request, body):
    staff, _, _ = provision(port)
    profile, _ = call(port, "/v1/auth/me", 200, headers=staff)
    actor = profile["user"]["id"]
    route = f"{ADMIN}/{request}/rate-verification"

    def set_staff(enabled):
        db("UPDATE users SET is_staff = :'enabled'::boolean WHERE id = :'actor'",
           enabled=str(enabled).lower(), actor=actor)

    set_staff(True)
    credential_denial_while_waiting(
        db, hold("LOCK TABLE gateway_catalog_rate_verifications IN SHARE MODE;"),
        "INSERT INTO gateway_catalog_rate_verifications",
        lambda: call(port, route, 403, method="POST", headers=staff, body=body, timeout=12),
        lambda: set_staff(False), "forbidden",
    )
    assert db("SELECT count(*) FROM gateway_catalog_rate_verifications WHERE request_id = :'request'",
              request=request) == "0"
    set_staff(True)
    credential_denial_while_waiting(
        db, hold("SELECT id FROM gateway_requests WHERE id = :'request' FOR UPDATE\n\\gset", request=request),
        "FOR UPDATE OF r, c",
        lambda: call(port, route, 401, headers=staff, timeout=12),
        lambda: call(port, "/v1/auth/logout", 200, method="POST", headers=staff), "unauthorized",
    )
    print("PASS rate verification writes rechecked staff and blocked reads rejected a revoked session")


def verify_rate_advisory_capacity(port, account, session, quote, db, hold):
    paths = ("/v1/quotes/scoped", "/v1/catalog/quotes/scoped")
    verified = {path: quote(path=path) for path in paths}
    assert all(result["candidates"][0]["catalog_rate_status"] == "verified" for result in verified.values())

    def waiting():
        return int(db("""
            SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
              AND query LIKE 'SELECT v.scope_digest FROM gateway_catalog_rate_verifications%'
        """))

    def request_count():
        return db("SELECT count(*) FROM gateway_requests WHERE account_id = :'account'", account=account)

    before = request_count()
    with ThreadPoolExecutor(max_workers=10) as clients:
        with hold("LOCK TABLE gateway_catalog_rate_verifications IN ACCESS EXCLUSIVE MODE;"):
            pending = [(paths[0], clients.submit(quote, path=paths[0]))]
            eventually(waiting, "the first catalog-rate lookup to reach PostgreSQL", timeout=2)
            for path in (paths * 5)[1:]:
                pending.append((path, clients.submit(quote, path=path)))
            peak = waiting()
            for _ in range(5):
                sleep(0.03)
                peak = max(peak, waiting())
            assert peak == 1, peak
            call(port, f"/v1/projects?account_id={account}", 200, headers=session, timeout=2)
            for path, reply in pending:
                result = reply.result(timeout=2)
                original = verified[path]
                assert result["id"].startswith("quo_s1_") and result["expires_at"]
                assert result["input"] == original["input"]
                assert result["candidates"] == [
                    {**candidate, "catalog_rate_status": "unverified"} for candidate in original["candidates"]
                ]
    assert request_count() == before
    for path in paths:
        assert quote(path=path)["candidates"] == verified[path]["candidates"]
    print("PASS blocked rate verification used one connection, preserved both signed quotes, and recovered its evidence")


def verify(gateway, directory, settings, session, account, project, *, owner):
    db, hold = credential_fixture_database(directory, owner)

    supplier = Connector()
    supplier.RequestHandlerClass = BillingConnector
    supplier.lookup_reports, supplier.inline_reports = {}, {}
    supplier.held_billing_handle = None
    supplier.held_billing_started, supplier.release_billing = Event(), Event()
    supplier.rectangular = set()
    port = int(settings["API_GATEWAY_PORT"])

    with ExitStack() as services, ExitStack() as workers:
        services.enter_context(serve(supplier))
        catalog = json.loads((ROOT / "examples/connector/catalog.json").read_text())
        catalog["offers"][0].update(provider="synthetic_provider", upstream_model=ENDPOINT)
        catalog["offers"][0]["pricing"]["usd_nanos_per_image"] = 80_000_000
        catalog["offers"].append({
            "id": "fixture_chat", "model": "fixture_chat", "provider": "synthetic_chat",
            "adapter": "openai_compatible_chat", "local_binding": "billing",
            "upstream_model": "synthetic-chat", "pricing": {
                "kind": "text", "usd_nanos_per_1000_input_tokens": 1000,
                "usd_nanos_per_1000_output_tokens": 1000,
            },
        })
        catalog_path = directory / "adapter-catalog.json"
        catalog_path.write_text(json.dumps(catalog))
        bindings = directory / "adapter-bindings.json"
        bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "example", "revision": "adapter-billing",
            "origin": f"http://{HOST}:{supplier.server_port}",
            "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE",
            "billing_evidence": {"inline": True, "lookup": True},
        }]}))
        config = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog_path), TOKENCRAFT_CONNECTORS=str(bindings),
                      TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=supplier.token)
        chat_bindings = directory / "billing-chat.json"
        chat_bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "billing", "endpoint": f"http://{HOST}:{supplier.server_port}/v1/chat/completions",
            "reports_billed_usd": True,
        }]}))
        config["TOKENCRAFT_LOCAL_CHAT_BINDINGS"] = str(chat_bindings)
        services.enter_context(service("adapter-api", [gateway], directory, config, lambda: ready(port)))
        staff, _ = call(port, "/v1/auth/me", 200, headers=session)
        db("UPDATE users SET is_staff = true WHERE id = :'actor'", actor=staff["user"]["id"])
        ordinary, other_account, other_project = provision(port)

        def api_key(session_cookie, organization, scope):
            issued, _ = call(port, f"/v1/projects/{scope}/service-principals?account_id={organization}",
                             201, method="POST", headers=session_cookie,
                             body={"name": "General billing fixture", "scopes": ["requests:submit", "requests:read"]})
            return {"Authorization": "Bearer " + issued["token"]}

        auth = api_key(session, account, project)
        other = api_key(ordinary, other_account, other_project)

        def worker():
            worker_port = loopback_port()
            worker_env = dict(config, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
            workers.enter_context(service(f"adapter-worker-{worker_port}", [gateway], directory,
                                          worker_env, lambda: ready(worker_port)))

        def quote(*, ratio="1:1", cap=None, caller=None, path="/v1/quotes/scoped"):
            return call(port, path, 200, method="POST", headers=caller or auth, body={
                "model": "example_image",
                "workload": {"kind": "image", "count": 1, "aspect_ratio": ratio},
                "max_total_usd_nanos": cap,
            })[0]

        def submit(label, **settings):
            offer = quote(**settings)
            return call(port, "/v1/requests", 202, method="POST",
                        headers={**auth, "Idempotency-Key": token_hex(16)},
                        body={"quote_id": offer["id"], "input": offer["input"], "image_prompt": label})[0]

        def recheck(request, overdue=False):
            if overdue:
                db("UPDATE gateway_requests SET succeeded_at = clock_timestamp() - interval '20 minutes' "
                   "WHERE id = :'request' AND succeeded_at IS NOT NULL", request=request)
            db("UPDATE gateway_cost_reconciliation SET next_check_at = clock_timestamp() "
               "WHERE request_id = :'request'", request=request)

        def case(request, expected):
            def read():
                page, _ = call(port, ADMIN + "?view=all", 200, headers=session)
                return next((row for row in page["cases"] if row["request_id"] == request), None)
            eventually(lambda: (row := read()) and row["state"] == expected, f"{request} to become {expected}")
            return read()

        def count_postings(request):
            return db("SELECT count(*) FROM gateway_supplier_settlements WHERE request_id = :'request'", request=request)

        exact = submit("inline exact")
        missing = submit("missing and delayed")
        mismatched = submit("conflicting before ledger", ratio="4:3")
        malformed = submit("misattributed billing", ratio="4:3")
        invalid_lookup = submit("incomplete billing lookup")
        metered = submit("metered usage")
        aggregate = submit("scope report")
        zero = submit("provisional then zero", ratio="4:3")
        unknown = submit("no response data from an older connector")

        with supplier.lock:
            supplier.rectangular.update(issued["id"] for issued in (mismatched, malformed, zero))
            supplier.inline_reports.update({
                exact["id"]: receipt(exact["id"], "inline-1", charge(80_000_000)),
                mismatched["id"]: receipt(mismatched["id"], "inline-1", charge(80_000_000)),
                malformed["id"]: receipt(malformed["id"], "wrong-endpoint", charge(80_000_000), "wrong/model"),
                metered["id"]: receipt(metered["id"], "metered-1", {"kind": "usage", "meters": [{
                    "unit": "megapixel", "quantity": "1.12500000000001",
                }]}),
                aggregate["id"]: receipt(aggregate["id"], "invoice-window", {"kind": "aggregate",
                    "start": "2026-01-01T00:00:00Z", "end": "2026-01-02T00:00:00Z", "amount_usd_nanos": "80000000"}),
                zero["id"]: receipt(zero["id"], "estimate-1", charge(70_000_000, "provisional")),
            })
            supplier.lookup_reports[mismatched["id"]] = receipt(mismatched["id"], "lookup-1", charge(112_000_000))
            supplier.lookup_reports[invalid_lookup["id"]] = "malformed"
        worker()
        worker()

        for issued in (exact, missing, mismatched, malformed, invalid_lookup, metered, aggregate, zero, unknown):
            try:
                wait_for_status(port, issued, auth, "succeeded", 18)
            except AssertionError as error:
                state, _ = call(port, issued["status_url"], 200, headers=auth)
                raise AssertionError(f"Fixture request did not produce an artifact: {state}") from error
        for issued in (missing, unknown):
            recheck(issued["id"], overdue=True)
            assert case(issued["id"], "missing_charge")["amount_usd_nanos"] is None

        assert case(exact["id"], "matched")["amount_usd_nanos"] == "80000000"
        assert count_postings(exact["id"]) == "1"
        assert count_postings(mismatched["id"]) == "0"
        assert case(mismatched["id"], "conflicting_charge")["amount_usd_nanos"] is None
        assert case(malformed["id"], "ambiguous_charge")["amount_usd_nanos"] is None
        assert case(invalid_lookup["id"], "ambiguous_charge")["amount_usd_nanos"] is None
        usage = case(metered["id"], "metered_only")
        assert usage["evidence"]["report"]["measurement"]["meters"][0]["quantity"] == "1.12500000000001"
        assert case(aggregate["id"], "aggregate_only")["amount_usd_nanos"] is None
        assert count_postings(aggregate["id"]) == "0"
        assert count_postings(zero["id"]) == "0"

        request = missing["id"]
        route = f"{ADMIN}/{request}/rate-verification"
        call(port, route, 403, headers=ordinary)
        before_case = case(request, "missing_charge")
        before_quote = quote()["candidates"][0]
        assert before_quote["catalog_rate_status"] == "unverified"
        loaded, _ = call(port, route, 200, headers=session)
        verify_rate = {
            "evidence_revision": loaded["evidence_revision"],
            "expected_verification_revision": 0,
            "evidence_ref": "independent-rate-card",
            "note": "Verified account rate for this exact workload against our contract",
            "valid_days": 7,
        }
        call(port, route, 403, method="POST", headers={**session, "Origin": "https://invalid.example"}, body=verify_rate)
        call(port, route, 409, method="POST", headers=session,
             body={**verify_rate, "evidence_revision": -1})
        verify_rate_authority(port, db, hold, request, verify_rate)
        assert quote()["candidates"][0]["catalog_rate_status"] == "unverified"
        with ThreadPoolExecutor(max_workers=2) as pool:
            contenders = [pool.submit(call, port, route, (201, 409), method="POST", headers=session,
                                       body=verify_rate) for _ in range(2)]
            attempts = [future.result()[0] for future in contenders]
        assert sum(result.get("verification", {}).get("active") is True for result in attempts) == 1
        after_quote = quote()["candidates"][0]
        assert after_quote == {**before_quote, "catalog_rate_status": "verified"}
        verify_rate_advisory_capacity(port, account, session, quote, db, hold)
        assert quote(ratio="4:3")["candidates"][0]["catalog_rate_status"] == "unverified"
        assert quote(caller=other)["candidates"][0]["catalog_rate_status"] == "unverified"
        assert quote(cap=79_999_999)["selected_offer_id"] is None
        after_case = case(request, "missing_charge")
        assert all(after_case[field] == before_case[field]
                   for field in ("state", "amount_usd_nanos", "review_status", "review_version", "revision"))
        assert count_postings(request) == "0"
        assert any(row["request_id"] == request for row in call(port, ADMIN, 200, headers=session)[0]["cases"])

        workers.close()
        with supplier.lock:
            supplier.lookup_reports[request] = receipt(request, "delayed-final", charge(80_000_000))
            supplier.lookup_reports[zero["id"]] = receipt(zero["id"], "zero-final", charge(0))
        recheck(request)
        recheck(zero["id"])
        worker()
        assert case(request, "matched")["amount_usd_nanos"] == "80000000"
        assert case(zero["id"], "variance")["amount_usd_nanos"] == "0"
        assert count_postings(request) == "1"
        assert quote()["candidates"][0]["catalog_rate_status"] == "verified"
        with supplier.lock:
            supplier.lookup_reports[request] = receipt(request, "late-conflict", charge(100_000_000))
        recheck(request)
        conflict = case(request, "conflicting_charge")
        assert conflict["amount_usd_nanos"] == "80000000" and count_postings(request) == "1"
        assert quote()["candidates"][0]["catalog_rate_status"] == "unverified"
        assert call(port, route, 200, headers=session)[0]["verification"]["active"] is False
        with supplier.lock:
            supplier.lookup_reports.pop(request)
        recheck(request)
        eventually(lambda: db("SELECT next_check_at > clock_timestamp() + interval '10 minutes' "
                              "FROM gateway_cost_reconciliation WHERE request_id = :'request'", request=request) == "t",
                   "recheck after supplier stops reporting")
        assert case(request, "conflicting_charge")["amount_usd_nanos"] == "80000000"
        for streaming in (False, True):
            _, response = call(port, "/v1/chat/completions", 200, method="POST",
                headers={**auth, "Idempotency-Key": token_hex(16)}, timeout=15, body={
                    "model": "fixture_chat", "messages": [{"role": "user", "content": "Synthetic billing evidence"}],
                    "max_tokens": 16, "stream": streaming,
                })
            chat_id = response.get("X-Request-Id") or response.get("TokenCraft-Request-Id")
            assert chat_id, response
            assert case(chat_id, "variance")["amount_usd_nanos"] == "2000000"
            assert count_postings(chat_id) == "1"
        print("PASS managed chat JSON and terminal SSE charges share reconciliation")
        assert supplier.jobs[request] == 1
        print("PASS generic inline and delayed costs, provisional zero, conflicts, invalid evidence, meters and aggregate scope")
        print("PASS scoped staff approval changes only catalog advisory, preserves alarms and limits, and reopens on conflict")

        workers.close()
        db("UPDATE gateway_cost_reconciliation SET next_check_at = clock_timestamp() + interval '1 hour'")
        with supplier.lock:
            supplier.held_billing_handle = metered["id"]
            supplier.lookup_reports[unknown["id"]] = receipt(unknown["id"], "ready-final", charge(80_000_000))
        recheck(metered["id"])
        recheck(unknown["id"])
        try:
            worker()
            assert supplier.held_billing_started.wait(12), "No slow adapter billing lookup started"
            eventually(lambda: count_postings(unknown["id"]) == "1",
                       "the healthy adapter charge to post during the held lookup", timeout=3)
            assert case(unknown["id"], "matched")["amount_usd_nanos"] == "80000000"
        finally:
            supplier.release_billing.set()
        print("PASS a ready adapter charge posted while another lookup in the batch was held")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tc-adapter-billing-") as temporary:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(temporary),
                 verification=verify, with_owner=True)


if __name__ == "__main__":
    main()
