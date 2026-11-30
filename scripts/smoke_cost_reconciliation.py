"""Verify supplier reconciliation, durable alerts, and staff review on disposable services."""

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
from urllib.parse import parse_qs, urlsplit

from smoke_cell_faults import Connector, ConnectorHandler, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_provider_credentials import credential_denial_while_waiting, credential_fixture_database
from smoke_workflow_contract import HOST, ROOT, call, loopback_port, provision, ready, rehearse, service

ADMIN = "/v1/admin/cost-reconciliation"


class Supplier(ConnectorHandler):
    def do_GET(self):
        parts = urlsplit(self.path)
        if parts.path == "/billing-events":
            return self.billing(parse_qs(parts.query))
        if parts.path.startswith("/v1/jobs/by-request/") and self.headers.get("x-tokencraft-billing-receipt") == "1":
            request = parts.path.rsplit("/", 1)[-1]
            if not self.authorized() or request not in self.server.jobs:
                return self.reply(404, {})
            receipt = {"version": 1, "request_id": request, "handle": request}
            if request not in self.server.old_receipts:
                receipt["provider_request_id"] = supplier_id(request)
            return self.reply(200, receipt)
        if parts.path.endswith("/artifacts/0") and parts.path.split("/")[3] in self.server.bad_artifacts:
            return self.reply(200, b"invalid image", "image/png")
        return super().do_GET()

    def billing(self, query):
        if self.headers.get("Authorization") != f"Key {self.server.billing_key}":
            return self.reply(403, {})
        ids = query["request_id"][0].split(",")
        with self.server.lock:
            self.server.billing_reads.append(ids)
            rows = [row for request in ids for row in self.server.billing_rows.get(request, [])]
            cycle = any(request in self.server.cursor_cycles for request in ids)
            slow = self.server.slow_billing_id in ids
            held = self.server.held_billing_id in ids
            throttle = self.server.billing_throttle
        if throttle is not None and throttle[0] in ids and "cursor" in query:
            _, status, retry_after = throttle
            self.send_response(status)
            self.send_header("Content-Length", "0")
            if retry_after is not None:
                self.send_header("Retry-After", retry_after)
            self.end_headers()
            return
        if held:
            self.server.held_billing_started.set()
            self.server.release_billing.wait(8)
            return self.reply(200, {"billing_events": rows, "has_more": False, "next_cursor": None})
        if slow:
            page = int(query.get("cursor", ["0"])[0])
            self.server.slow_billing_started.set()
            sleep(4)
            try:
                return self.reply(200, {
                    "billing_events": rows, "has_more": page < 3,
                    "next_cursor": str(page + 1) if page < 3 else None,
                })
            except (BrokenPipeError, ConnectionResetError):
                return
        more = cycle or (bool(rows) and "cursor" not in query)
        return self.reply(200, {
            "billing_events": rows,
            "has_more": more,
            "next_cursor": "duplicate-page" if more else None,
        })


def supplier_id(request):
    return "fal_" + request.removeprefix("req_")


def verify_review_authority(port, db, hold, case):
    staff, _, _ = provision(port)
    profile, _ = call(port, "/v1/auth/me", 200, headers=staff)
    actor = profile["user"]["id"]
    request = case["request_id"]
    path = f"{ADMIN}/{request}/reviews"

    def set_staff(enabled):
        db("UPDATE users SET is_staff = :'enabled'::boolean WHERE id = :'actor'",
           enabled=str(enabled).lower(), actor=actor)

    set_staff(True)
    credential_denial_while_waiting(
        db, hold("LOCK TABLE gateway_cost_reconciliation_reviews IN ACCESS EXCLUSIVE MODE;"),
        "FROM gateway_cost_reconciliation_reviews WHERE request_id",
        lambda: call(port, path, 403, headers=staff, timeout=12),
        lambda: set_staff(False), "forbidden",
    )
    set_staff(True)
    credential_denial_while_waiting(
        db, hold("SELECT request_id FROM gateway_cost_reconciliation WHERE request_id = :'request' FOR UPDATE\n\\gset",
                 request=request),
        "SELECT state, review_status, revision, review_version",
        lambda: call(port, path, 401, method="POST", headers=staff, timeout=12, body={
            "evidence_revision": case["revision"], "review_version": case["review_version"],
            "note": "Pending fixture review", "decision": "acknowledged",
        }),
        lambda: call(port, "/v1/auth/logout", 200, method="POST", headers=staff), "unauthorized",
    )
    assert db("""SELECT review_version, review_status,
               (SELECT count(*) FROM gateway_cost_reconciliation_reviews WHERE actor_id = :'actor')
               FROM gateway_cost_reconciliation WHERE request_id = :'request'""",
              actor=actor, request=request) == f"{case['review_version']}|{case['review_status']}|0"
    print("PASS staff history rechecked role and a signed-out review left evidence and decisions intact")


def verify_settlement_authority(port, db, hold, session, account, project, request):
    invitee = {"email": f"settlement-admin-{token_hex(8)}@example.test", "password": token_hex(24)}
    invitation, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=session,
                         body={"email": invitee["email"], "role": "admin"})
    _, signed = call(port, "/v1/auth/signup", 201, method="POST",
                     body={**invitee, "invitation": invitation["code"]})
    acting = {"Cookie": signed["Set-Cookie"].split(";", 1)[0]}
    profile, _ = call(port, "/v1/auth/me", 200, headers=acting)
    actor = profile["user"]["id"]
    path = f"/v1/projects/{project}/requests/{request}/settlements?account_id={account}"
    correction = {"expected_revision": 1, "amount_usd_nanos": "138000000", "evidence_ref": "staff-fixture"}
    replay_key = "cost-authority-correction"
    owner_key = {**session, "Idempotency-Key": replay_key}
    posting, _ = call(port, path, 201, method="POST", headers=owner_key, body=correction)
    assert posting["revision"] == 2 and posting["delta_usd_nanos"] == "23000000"
    assert call(port, path, 200, method="POST", headers=owner_key, body=correction)[0] == posting
    call(port, path, 409, method="POST", headers={**session, "Idempotency-Key": "obsolete-cost-revision"},
         body=correction)

    def set_role(role):
        db("UPDATE account_members SET role = :'role' WHERE account_id = :'account' AND user_id = :'actor'",
           role=role, account=account, actor=actor)

    def hold_request():
        return hold("SELECT id FROM gateway_requests WHERE id = :'request' FOR UPDATE\n\\gset", request=request)

    for method, body in (("GET", None), ("POST", correction)):
        credential_denial_while_waiting(
            db, hold_request(), "gateway_supplier_settlement_mode(r)",
            lambda: call(port, path, 403, method=method, headers={**acting, "Idempotency-Key": replay_key},
                         body=body, timeout=12),
            lambda: set_role("member"), "forbidden",
        )
        set_role("admin")
    credential_denial_while_waiting(
        db, hold("LOCK TABLE gateway_supplier_settlements IN SHARE MODE;"),
        "INSERT INTO gateway_supplier_settlements",
        lambda: call(port, path, 401, method="POST", headers={**acting, "Idempotency-Key": "revoked-correction"},
                     timeout=12, body={**correction, "expected_revision": 2, "amount_usd_nanos": "140000000"}),
        lambda: call(port, "/v1/auth/logout", 200, method="POST", headers=acting), "unauthorized",
    )
    assert db("""SELECT count(*), max(revision), sum(delta_usd_nanos)
               FROM gateway_supplier_settlements WHERE request_id = :'request'""",
              request=request) == "2|2|138000000"
    assert db("""SELECT count(*) FROM account_audit_logs
               WHERE account_id = :'account' AND target_type = 'gateway_supplier_settlement'""",
              account=account) == "1"
    print("PASS settlement reads, replays and corrections required current authority; rejected writes left the ledger and audit unchanged")


def verify(gateway, directory, settings, session, account, project, *, owner):
    db, hold = credential_fixture_database(directory, owner)

    supplier = Connector()
    supplier.RequestHandlerClass = Supplier
    supplier.billing_key = token_hex(28)
    supplier.billing_reads = []
    supplier.billing_rows = {}
    supplier.cursor_cycles = set()
    supplier.slow_billing_id = None
    supplier.slow_billing_started = Event()
    supplier.held_billing_id = None
    supplier.held_billing_started, supplier.release_billing = Event(), Event()
    supplier.billing_throttle = None
    supplier.bad_artifacts = set()
    supplier.old_receipts = set()
    with ExitStack() as services, ExitStack() as workers:
        services.enter_context(serve(supplier))
        port = int(settings["API_GATEWAY_PORT"])
        home = f"http://{HOST}:{supplier.server_port}"
        catalog = json.loads((ROOT / "examples/connector/catalog.json").read_text())
        managed = catalog["offers"][0]
        managed.update(provider="fal", upstream_model="fal-ai/pricing-fixture")
        managed["pricing"]["usd_nanos_per_image"] = 80_000_000
        catalog["offers"].append(dict(managed, id="native_credits", model="native_credits", provider="kinovi"))
        catalog_path = directory / "cost-catalog.json"
        catalog_path.write_text(json.dumps(catalog))
        bindings = directory / "cost-bindings.json"
        bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "example", "revision": "cost-fixture", "origin": home,
            "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE",
        }]}))
        config = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog_path), TOKENCRAFT_CONNECTORS=str(bindings),
                      TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=supplier.token, TOKENCRAFT_FAL_BILLING_BINDING="example",
                      TOKENCRAFT_FAL_BILLING_KEY=supplier.billing_key,
                      TOKENCRAFT_FAL_BILLING_DEV_URL=home + "/billing-events")
        config.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
        services.enter_context(service("cost-api", [gateway], directory, config, lambda: ready(port)))

        def worker():
            worker_port = loopback_port()
            worker_env = dict(config, TOKENCRAFT_PROCESS_ROLE="worker", API_GATEWAY_PORT=str(worker_port))
            return workers.enter_context(service(f"cost-worker-{worker_port}", [gateway], directory,
                                                 worker_env, lambda: ready(worker_port)))

        call(port, ADMIN, 401)
        call(port, ADMIN, 403, headers=session)
        me, _ = call(port, "/v1/auth/me", 200, headers=session)
        account_user = me["user"]["id"]
        db("UPDATE users SET is_staff = true WHERE id = :'user'", user=account_user)
        role, _ = call(port, "/v1/auth/me", 200, headers=session)
        assert role["user"]["is_staff"] is True
        initial, headers = call(port, ADMIN, 200, headers=session)
        assert initial["cases"] == [] and headers["Cache-Control"] == "private, no-store"
        key, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201, method="POST",
                      headers=session, body={"name": "Billing fixture", "scopes": ["requests:submit", "requests:read"]})
        auth = {"Authorization": "Bearer " + key["token"]}
        call(port, ADMIN, 401, headers=auth)

        def submit(name, *, model="example_image"):
            return call(port, "/v1/image", 202, method="POST",
                        headers={**auth, "Idempotency-Key": token_hex(16)},
                        body={"model": model, "task": "text_to_image", "prompt": name,
                              "count": 1, "aspect_ratio": "1:1"})[0]

        def set_bills(request, amounts, *, unit="megapixel", quantity=2.125, rate=0.04375):
            now = datetime.now(timezone.utc).isoformat()
            with supplier.lock:
                actual = supplier_id(request)
                supplier.billing_rows[actual] = [{
                    "request_id": actual, "endpoint_id": "fal-ai/pricing-fixture", "timestamp": now,
                    "cost_estimate_nano_usd": amount, "unit": unit, "output_units": quantity,
                    "unit_price": rate, "percent_discount": 10,
                } for amount in amounts]

        def recheck(request, *, overdue=False):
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

        def review(row, decision, status=201, origin=None):
            context = dict(session)
            if origin is not None:
                context["Origin"] = origin
            return call(port, f"{ADMIN}/{row['request_id']}/reviews", status, method="POST", headers=context,
                        body={"evidence_revision": row["revision"], "review_version": row["review_version"],
                              "note": "Fixture review from the billed evidence", "decision": decision})[0]

        late = submit("late")
        zero = submit("zero")
        failed = submit("failed-artifact")
        native = submit("native", model="native_credits")
        invalid = submit("ambiguous")
        extra = submit("two billed images")
        different_rate = submit("higher unit rate")
        masked_rate = submit("same total with higher unit rate")
        exact = submit("matches the estimate")
        malformed = submit("missing billed quantity")
        old_connector = submit("legacy connector without billing ID")
        slow = submit("slow billing pages")
        supplier.old_receipts.add(old_connector["id"])
        set_bills(old_connector["id"], [88_000_000])
        set_bills(zero["id"], [0])
        set_bills(failed["id"], [94_000_000])
        set_bills(invalid["id"], [101_000_000, 102_000_000])
        set_bills(extra["id"], [160_000_000], unit="image", quantity=2, rate=0.08)
        set_bills(different_rate["id"], [100_000_000], unit="image", quantity=1, rate=0.1)
        set_bills(masked_rate["id"], [80_000_000], unit="image", quantity=1, rate=0.1)
        set_bills(exact["id"], [80_000_000], unit="image", quantity=1, rate=0.08)
        with supplier.lock:
            supplier.billing_rows[supplier_id(malformed["id"])] = [{"request_id": supplier_id(malformed["id"])}]
        supplier.bad_artifacts.add(failed["id"])
        worker()
        worker()
        wait_for_status(port, failed, auth, "failed", 20)
        for receipt in (late, zero, native, invalid, extra, different_rate, masked_rate, exact, malformed, old_connector, slow):
            wait_for_status(port, receipt, auth, "succeeded", 20)

        assert case(zero["id"], "variance")["amount_usd_nanos"] == "0"
        assert case(failed["id"], "variance")["amount_usd_nanos"] == "94000000"
        assert case(invalid["id"], "ambiguous_charge")["amount_usd_nanos"] is None
        assert case(malformed["id"], "ambiguous_charge")["evidence"]["reason"] == "invalid_billing_row"
        usage_drift = case(extra["id"], "variance")["evidence"]["comparison"]
        assert usage_drift["quantity_changed"] is True and usage_drift["unit_rate_changed"] is False
        assert usage_drift["repriced_at_billed_quantity_usd_nanos"] == "160000000"
        rate_drift = case(different_rate["id"], "variance")["evidence"]["comparison"]
        assert rate_drift["quantity_changed"] is False and rate_drift["unit_rate_changed"] is True
        masked = case(masked_rate["id"], "variance")
        assert masked["amount_usd_nanos"] == masked["estimated_usd_nanos"]
        assert masked["evidence"]["comparison"]["unit_rate_changed"] is True
        assert case(exact["id"], "matched")["amount_usd_nanos"] == "80000000"
        recheck(native["id"], overdue=True)
        native_case = case(native["id"], "native_charge_only")
        assert native_case["evidence"] == {"source": "connector_charge", "unit": "credit", "quantity": "1.25"}
        recheck(old_connector["id"], overdue=True)
        assert case(old_connector["id"], "missing_handle")["amount_usd_nanos"] is None
        with supplier.lock:
            assert all(supplier_id(native["id"]) not in ids for ids in supplier.billing_reads)
            assert all(supplier_id(old_connector["id"]) not in ids for ids in supplier.billing_reads)
            assert all(all(value.startswith("fal_") for value in ids) for ids in supplier.billing_reads)

        # A feed with an invalid pagination chain cannot supply settlement evidence.
        partial = submit("cyclic feed")
        wait_for_status(port, partial, auth, "succeeded", 20)
        set_bills(partial["id"], [105_000_000])
        with supplier.lock:
            supplier.cursor_cycles.add(supplier_id(partial["id"]))
        recheck(partial["id"])
        assert case(partial["id"], "source_error")["amount_usd_nanos"] is None
        with supplier.lock:
            supplier.cursor_cycles.clear()

        recheck(late["id"], overdue=True)
        missing = case(late["id"], "missing_charge")
        assert missing["amount_usd_nanos"] is None
        review(missing, "closed", 409)
        review(missing, "acknowledged", 403, "https://invalid.example")
        review(missing, "acknowledged")

        workers.close()
        set_bills(late["id"], [115_000_000])
        recheck(late["id"])
        worker()
        billed = case(late["id"], "variance")
        assert billed["amount_usd_nanos"] == "115000000" and billed["review_status"] == "open"
        assert billed["evidence"]["provider_request_id"] == supplier_id(late["id"])
        assert billed["evidence"]["charge"]["output_units"] == "2.125"
        assert billed["evidence"]["charge"]["unit"] == "megapixel"
        assert billed["evidence"]["comparison"]["basis"] == "incomparable_meter"
        review(missing, "price_review", 409)
        with ThreadPoolExecutor(max_workers=2) as pool:
            concurrent = [pool.submit(review, billed, "price_review", (201, 409)) for _ in range(2)]
            postings = [result.result() for result in concurrent]
        assert sum(item.get("decision") == "price_review" for item in postings) == 1
        recheck(late["id"])
        eventually(lambda: db("SELECT next_check_at > clock_timestamp() + interval '30 minutes' "
                              "FROM gateway_cost_reconciliation WHERE request_id = :'request'",
                              request=late["id"]) == "t", "billing event replay")
        assert db("SELECT count(*) FROM gateway_supplier_settlements WHERE request_id = :'request'",
                  request=late["id"]) == "1"
        unchanged = case(late["id"], "variance")
        assert unchanged["revision"] == billed["revision"] and unchanged["review_status"] == "price_review"
        db_amount = db("SELECT amount_usd_nanos FROM gateway_supplier_settlements WHERE request_id = :'request'",
                       request=late["id"])
        assert db_amount == "115000000"

        set_bills(late["id"], [138_000_000])
        recheck(late["id"])
        conflict = case(late["id"], "conflicting_charge")
        assert conflict["review_status"] == "open" and conflict["amount_usd_nanos"] == "115000000"
        assert conflict["evidence"]["charge"]["amount_usd_nanos"] == "138000000"
        alarms, _ = call(port, ADMIN, 200, headers=session)
        assert alarms["cases"][0]["request_id"] == late["id"]
        assert alarms["worker"]["fal_healthy"] is True
        history, _ = call(port, f"{ADMIN}/{late['id']}/reviews", 200, headers=session)
        assert [entry["decision"] for entry in history["reviews"]] == ["price_review", "acknowledged"]
        assert history["evidence"][0]["state"] == "conflicting_charge"
        assert supplier.jobs[late["id"]] == 1
        print("PASS exact fal settlements, pagination guard, native credits, missing charge alert and staff authorization")
        print("PASS replay across replicas, failed-output charge, concurrent price review and changed billing evidence")
        workers.close()
        verify_review_authority(port, db, hold, conflict)
        verify_settlement_authority(port, db, hold, session, account, project, late["id"])

        # Put both cases into the same batch on a single worker.
        db("UPDATE gateway_cost_reconciliation SET next_check_at = clock_timestamp() + interval '1 hour'")
        previous = db("SELECT checked_at FROM gateway_cost_reconciliation WHERE request_id = :'request'",
                      request=native["id"])
        set_bills(slow["id"], [105_000_000])
        with supplier.lock:
            supplier.slow_billing_id = supplier_id(slow["id"])
        recheck(slow["id"])
        recheck(native["id"])
        draining = worker()
        assert supplier.slow_billing_started.wait(12), "No fal billing page was requested"
        eventually(lambda: db("""SELECT checked_at > :'previous'::timestamptz
                               FROM gateway_cost_reconciliation WHERE request_id = :'request'""",
                              previous=previous, request=native["id"]) == "t",
                   "native evidence to settle while the first fal page is held", timeout=3)
        draining.terminate()
        assert draining.wait(timeout=13) == 0
        assert case(slow["id"], "source_error")["amount_usd_nanos"] is None
        assert db("SELECT count(*) FROM gateway_supplier_settlements WHERE request_id = :'request'",
                  request=slow["id"]) == "0"
        assert db("SELECT fal_healthy FROM gateway_cost_reconciliation_backfill") == "f"
        print("PASS native evidence progressed during fal paging; the batch deadline drained without posting partial charges")

        workers.close()
        request = exact["id"]
        with supplier.lock:
            supplier.held_billing_id = supplier_id(request)
        recheck(request)
        try:
            worker()
            assert supplier.held_billing_started.wait(12), "No in-flight billing read for correction"
            correction = {"expected_revision": 1, "amount_usd_nanos": "105000000",
                          "evidence_ref": "revised-fixture-invoice"}
            posting, _ = call(port, f"/v1/projects/{project}/requests/{request}/settlements?account_id={account}",
                              201, method="POST", headers={**session, "Idempotency-Key": "newer-invoice"},
                              body=correction)
            assert posting["revision"] == 2 and posting["delta_usd_nanos"] == "25000000"
            set_bills(request, [105_000_000])
            with supplier.lock:
                supplier.held_billing_id = None
        finally:
            supplier.release_billing.set()
        updated = case(request, "variance")
        assert updated["amount_usd_nanos"] == "105000000"
        assert updated["evidence"]["charge"]["amount_usd_nanos"] == "105000000"
        assert db("""SELECT count(*) FROM gateway_cost_reconciliation_history
                  WHERE request_id = :'request' AND state IN ('conflicting_charge', 'ambiguous_charge')""",
                  request=request) == "0"
        assert db("SELECT count(*) FROM gateway_supplier_settlements WHERE request_id = :'request'",
                  request=request) == "2"
        print("PASS a settlement correction superseded an in-flight lookup and triggered a fresh check")

        workers.close()
        db("UPDATE gateway_cost_reconciliation SET next_check_at = clock_timestamp() + interval '1 hour'")
        throttled = slow["id"]
        continued = native["id"]
        with supplier.lock:
            supplier.slow_billing_id = None
            supplier.billing_throttle = (supplier_id(throttled), 429, "120")
        recheck(throttled)
        worker()
        eventually(lambda: db("""
            SELECT fal_retry_at BETWEEN clock_timestamp() + interval '50 seconds'
                                    AND clock_timestamp() + interval '60 seconds'
                   AND NOT fal_healthy FROM gateway_cost_reconciliation_backfill
        """) == "t", "fal to publish a capped cooldown", timeout=10)

        def deferred(id):
            return db("""
                SELECT c.next_check_at = b.fal_retry_at
                FROM gateway_cost_reconciliation c CROSS JOIN gateway_cost_reconciliation_backfill b
                WHERE c.request_id = :'request'
            """, request=id) == "t"

        eventually(lambda: deferred(throttled), "the throttled case to retain its retry time", timeout=5)
        assert db("SELECT count(*) FROM gateway_supplier_settlements WHERE request_id = :'id'",
                  id=throttled) == "0", "An earlier page must not produce a partial posting"
        workers.close()
        with supplier.lock:
            supplier.billing_throttle = None
            previous_reads = len(supplier.billing_reads)
        last_check = db("SELECT fal_checked_at FROM gateway_cost_reconciliation_backfill")
        native_seen = db("SELECT checked_at FROM gateway_cost_reconciliation WHERE request_id = :'id'", id=continued)

        # A manual correction wakes a different fal case during the saved pause.
        set_bills(request, [110_000_000])
        call(port, f"/v1/projects/{project}/requests/{request}/settlements?account_id={account}",
             201, method="POST", headers={**session, "Idempotency-Key": "invoice-during-cooldown"},
             body={"expected_revision": 2, "amount_usd_nanos": "110000000", "evidence_ref": "fixture-cooldown"})
        recheck(continued)
        worker()
        worker()
        eventually(lambda: deferred(request), "replacement workers to honor the saved cooldown", timeout=10)
        eventually(lambda: db("""SELECT checked_at > :'previous'::timestamptz
                              FROM gateway_cost_reconciliation WHERE request_id = :'id'""",
                              previous=native_seen, id=continued) == "t",
                   "native billing to progress during the fal cooldown", timeout=5)
        with supplier.lock:
            assert len(supplier.billing_reads) == previous_reads
        assert db("SELECT fal_checked_at FROM gateway_cost_reconciliation_backfill") == last_check
        assert case(request, "variance")["amount_usd_nanos"] == "105000000"

        # Move the disposable clock deadline into the past to exercise recovery.
        db("UPDATE gateway_cost_reconciliation_backfill SET fal_retry_at = clock_timestamp()")
        recheck(request)
        recheck(throttled)
        eventually(lambda: db("SELECT amount_usd_nanos FROM gateway_cost_reconciliation WHERE request_id = :'id'",
                              id=request) == "110000000", "a new check after the pause", timeout=10)
        assert case(throttled, "variance")["amount_usd_nanos"] == "105000000"
        assert db("SELECT count(*) FROM gateway_supplier_settlements WHERE request_id = :'id'", id=throttled) == "1"
        print("PASS a paged 429 paused all fal workers across restart and discarded partial evidence; other billing progressed")

        with supplier.lock:
            supplier.billing_throttle = (supplier_id(throttled), 503, None)
        recheck(throttled)
        eventually(lambda: db("""
            SELECT fal_retry_at BETWEEN clock_timestamp() + interval '22 seconds'
                                    AND clock_timestamp() + interval '30 seconds'
                   AND NOT fal_healthy FROM gateway_cost_reconciliation_backfill
        """) == "t", "fal 503 to use the default delay", timeout=10)
        eventually(lambda: deferred(throttled), "the 503 lookup to defer its lease", timeout=5)
        assert case(throttled, "variance")["amount_usd_nanos"] == "105000000"
        print("PASS a 503 without a retry hint used the default pause and preserved the posted amount")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tc-cost-reconcile-") as temporary:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(temporary),
                 verification=verify, with_owner=True)


if __name__ == "__main__":
    main()
