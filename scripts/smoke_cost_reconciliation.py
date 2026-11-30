"""Verify supplier reconciliation, durable alerts, and staff review on disposable services."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from datetime import datetime, timezone
import json
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory
from urllib.parse import parse_qs, urlsplit

from postgres_tools import postgres_bin
from smoke_cell_faults import Connector, ConnectorHandler, eventually, serve
from smoke_connector_recovery import wait_for_status
from smoke_workflow_contract import HOST, ROOT, call, command, loopback_port, ready, rehearse, service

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
        more = cycle or (bool(rows) and "cursor" not in query)
        return self.reply(200, {
            "billing_events": rows,
            "has_more": more,
            "next_cursor": "duplicate-page" if more else None,
        })


def supplier_id(request):
    return "fal_" + request.removeprefix("req_")


def verify(gateway, directory, settings, session, account, project):
    database = urlsplit(settings["DATABASE_URL"])
    assert database.hostname == HOST
    pg_env = dict(settings, PGHOST=HOST, PGPORT=str(database.port), PGUSER=database.username,
                  PGPASSWORD=database.password, PGDATABASE="postgres", PGOPTIONS="-c statement_timeout=5000")
    psql = postgres_bin() / "psql"

    def db(statement, **values):
        args = [argument for name, value in values.items() for argument in ("-v", f"{name}={value}")]
        path = directory / "cost-assert.sql"
        path.write_text(statement + ";\n")
        return command(psql, "-XqwAt", "-v", "ON_ERROR_STOP=1", *args, "-f", path, cwd=directory, env=pg_env)

    supplier = Connector()
    supplier.RequestHandlerClass = Supplier
    supplier.billing_key = token_hex(28)
    supplier.billing_reads = []
    supplier.billing_rows = {}
    supplier.cursor_cycles = set()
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
            workers.enter_context(service(f"cost-worker-{worker_port}", [gateway], directory,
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
        for receipt in (late, zero, native, invalid, extra, different_rate, masked_rate, exact, malformed, old_connector):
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tc-cost-reconcile-") as temporary:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(temporary), verification=verify)


if __name__ == "__main__":
    main()
