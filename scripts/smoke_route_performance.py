"""Verify scoped reliability and settled-cost ranking in a busy project's history."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlsplit

from postgres_tools import hold_database_locks, postgres_bin
from smoke_cell_faults import Connector, eventually, serve
from smoke_workflow_contract import HOST, ROOT, assert_private_response, call, command, ready, rehearse, service


def seed_history(directory, settings, donor):
    db = urlsplit(settings["DATABASE_URL"])
    env = dict(PATH=settings["PATH"], PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
               PGPASSWORD=db.password, PGDATABASE=db.path.lstrip("/"))
    seed = directory / "rank-history.sql"
    seed.write_text("""
        WITH specimens AS MATERIALIZED (
            SELECT n, CASE WHEN n <= 20 THEN 'cheap' ELSE 'steady' END AS kind
            FROM generate_series(1, 40) n
            UNION ALL
            SELECT * FROM (VALUES (41, 'rerouted'), (42, 'wrong_shape'),
                (43, 'wrong_binding'), (44, 'other_client'), (45, 'today'), (46, 'missing_shape'),
                (47, 'other_operation'), (48, 'other_output')) AS variants(n, kind)
            UNION ALL SELECT n, 'noise' FROM generate_series(1000, 2999) n
        ), source AS (
            SELECT r.*, p.binding_digest, p.upstream_model
            FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
            WHERE r.id = :'donor'
        ), fixtures AS MATERIALIZED (
            SELECT n, kind, r.account_id, r.project_id, r.actor_id, r.binding_digest, r.upstream_model,
                   coalesce(r.quote #>> CASE WHEN kind IN ('cheap', 'rerouted', 'noise')
                       THEN '{candidates,0,model}'::text[] ELSE '{candidates,1,model}'::text[] END, r.model) AS model,
                   r.adapter, r.app_ref,
                   CASE WHEN kind = 'other_client' THEN 'client-b' ELSE r.client_ref END AS client_ref,
                   CASE WHEN kind IN ('cheap', 'rerouted', 'noise') THEN 'cheap' ELSE 'steady' END AS offer_id,
                   CASE WHEN kind IN ('cheap', 'rerouted', 'noise') THEN 'self_hosted' ELSE 'fixture_alt' END AS provider,
                   CASE kind
                       WHEN 'noise' THEN jsonb_set(r.quote, '{input,workload,count}', '2')
                       WHEN 'wrong_shape' THEN jsonb_set(r.quote, '{candidates,1,applied_aspect_ratio}', '"4:3"')
                       WHEN 'missing_shape' THEN jsonb_set(r.quote, '{candidates}', 'null')
                       WHEN 'other_operation' THEN jsonb_set(r.quote, '{input,operation}', '{"kind":"image_edit"}')
                       WHEN 'other_output' THEN jsonb_set(r.quote, '{candidates,1,applied_output}', '{"format":"jpeg"}')
                       ELSE jsonb_set(r.quote, '{candidates,0,applied_aspect_ratio}', '"4:3"')
                   END AS quote,
                   CASE WHEN kind = 'today' THEN date_trunc('day', statement_timestamp(), 'UTC')
                        ELSE date_trunc('day', statement_timestamp(), 'UTC')
                             - interval '24 hours' + n * interval '1 second' END AS created,
                   CASE WHEN n BETWEEN 15 AND 17 OR n = 40 THEN 'failed'
                        WHEN n BETWEEN 18 AND 20 THEN 'uncertain' ELSE 'success' END AS outcome
            FROM specimens CROSS JOIN source r
        ), inserted AS (
            INSERT INTO gateway_requests (
                id, account_id, project_id, actor_id, idempotency_digest, intent_digest,
                client_ref, app_ref, model, offer_id, provider, adapter, quote, estimated_usd_nanos,
                created_at, dispatched_at, succeeded_at, failed_at, uncertain_at
            )
            SELECT 'req_' || lpad(n::text, 26, '0'), account_id, project_id, actor_id, lpad(n::text, 64, '0'),
                   repeat('a', 64), client_ref, app_ref, model, offer_id, provider, adapter,
                   CASE WHEN kind = 'cheap' THEN jsonb_set(quote, '{candidates,0,applied_aspect_ratio}', '"1:1"')
                        ELSE quote END,
                   CASE WHEN offer_id = 'cheap' THEN 100 ELSE 200 END,
                   created, created + CASE WHEN kind = 'today' THEN interval '0'
                                           ELSE interval '100 milliseconds' END,
                   CASE WHEN outcome = 'success' THEN created + CASE kind
                        WHEN 'cheap' THEN interval '450 milliseconds'
                        WHEN 'today' THEN interval '0' ELSE interval '1100 milliseconds' END END,
                   CASE WHEN outcome = 'failed' THEN created + interval '1 second' END,
                   CASE WHEN outcome = 'uncertain' THEN created + interval '1 second' END
            FROM fixtures ORDER BY n
            RETURNING id
        )
        INSERT INTO gateway_provider_runs
            (request_id, binding_digest, upstream_model, accepted_at, upstream_handle, error_code, route_retries)
        SELECT i.id, CASE WHEN kind = 'wrong_binding' THEN repeat('b', 64) ELSE binding_digest END,
               upstream_model, created + CASE WHEN kind = 'today' THEN interval '0'
                                              ELSE interval '200 milliseconds' END, 'job_' || n,
               CASE WHEN n = 16 THEN 'connector_job_failed'
                    WHEN n = 17 THEN 'provider_artifact_invalid'
                    WHEN outcome = 'failed' THEN 'provider_generation_failed' END,
               CASE WHEN kind = 'rerouted' THEN '[{"decision":{"next_offer_id":"steady"}}]'::jsonb
                    ELSE '[]'::jsonb END
        FROM inserted i JOIN fixtures f ON substring(i.id FROM 5)::integer = f.n WHERE kind <> 'noise';

        INSERT INTO gateway_supplier_settlements
            (request_id, revision, amount_usd_nanos, delta_usd_nanos, evidence_ref, idempotency_digest)
        SELECT 'req_' || lpad(n::text, 26, '0'), 1, CASE WHEN n <= 20 THEN 100 ELSE 40 END,
               0, 'fixture', repeat('c', 64) FROM generate_series(1, 40) n;
        INSERT INTO gateway_supplier_settlements
            (request_id, revision, amount_usd_nanos, delta_usd_nanos, evidence_ref, idempotency_digest)
        VALUES ('req_00000000000000000000000021', 2, 0, 0, 'fixture-credit', repeat('d', 64));
    """, encoding="utf-8")
    command(postgres_bin() / "psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", f"donor={donor}",
            "-f", seed, cwd=directory, env=env)


@contextmanager
def ranking_api(gateway, directory, settings, *, steady_model="example_image", private_scope=None):
    port = int(settings["API_GATEWAY_PORT"])
    with ExitStack() as stack:
        connector = stack.enter_context(serve(Connector()))
        bindings = directory / "rank-connectors.json"
        bindings.write_text(json.dumps({"version": 1, "bindings": [{
            "name": "example", "revision": "rank-fixture",
            "origin": f"http://{HOST}:{connector.server_port}/", "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE",
        }]}))
        offer = json.loads((ROOT / "examples/connector/catalog.json").read_bytes())["offers"][0]
        catalog = directory / "rank-catalog.json"
        catalog_data = {"version": 1, "offers": [
            {**offer, "id": name, "provider": provider, "model": model,
             "pricing": {**offer["pricing"], "usd_nanos_per_image": price}}
            for name, provider, model, price in [
                ("cheap", "self_hosted", "example_image", 100), ("steady", "fixture_alt", steady_model, 200),
            ]
        ]}
        if private_scope is not None:
            catalog_data["offers"].append({
                **offer, "id": "private", "provider": "fixture_private", "model": "private_image",
                "pricing": {**offer["pricing"], "usd_nanos_per_image": 100},
            })
            catalog_data["connection_access"] = {"fixture_private/connector_queue/example": private_scope}
        catalog.write_text(json.dumps(catalog_data))
        settings = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog), TOKENCRAFT_CONNECTORS=str(bindings),
                        TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=connector.token)
        settings.pop("TOKENCRAFT_LOCAL_CHAT_BINDINGS", None)
        stack.enter_context(service("rank-api", [gateway], directory, settings, lambda: ready(port)))
        yield port, connector


def verify(gateway, directory, settings, session, account, project):
    private_scope = {"account": account, "projects": [project]}
    with ranking_api(gateway, directory, settings, private_scope=private_scope) as (port, connector):
        def create_key(client, *, read=True):
            path = f"/v1/projects/{project}/service-principals?account_id={account}"
            scopes = ["requests:submit", "requests:read"] if read else ["requests:submit"]
            row, _ = call(port, path, 201, method="POST", headers=session,
                          body={"name": client, "client_ref": client, "scopes": scopes})
            return row

        def key(client, *, read=True):
            return {"Authorization": "Bearer " + create_key(client, read=read)["token"]}

        def quote(headers, status=200, **hints):
            return call(port, "/v1/quotes/scoped", status, method="POST", headers=headers, body={
                "model": "example_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "1:1"}, **hints,
            })[0]

        def submit(headers, quoted, status=202):
            return call(port, "/v1/requests", status, method="POST",
                        headers={**headers, "Idempotency-Key": token_hex(16)}, body={
                            "quote_id": quoted["id"], "input": quoted["input"], "image_prompt": "Routing smoke fixture",
                        })[0]

        def policy(ranking, revision):
            call(port, f"/v1/routing-policy?account_id={account}", 200, method="PUT", headers=session,
                 body={"expected_revision": revision, "policy": {"route_ranking": ranking}})

        auth = key("client-a")
        initial = quote(auth)
        assert initial["selected_offer_id"] == "cheap"
        assert "model_rating" not in initial
        public, _ = call(port, "/v1/quotes", 200, method="POST", body=initial["input"])
        assert "model_rating" not in public
        call(port, "/v1/models/example_image/reviews/me", 200, method="PUT", headers=session,
             body={"rating": 8, "review_text": "This text belongs in the model reviews."})
        expected_rating = {"model": "example_image", "rating_count": 1, "average_rating": 8}
        for path, quote_auth in (("/v1/quotes", None), ("/v1/catalog/quotes", None),
                                 ("/v1/quotes/scoped", auth), ("/v1/catalog/quotes/scoped", auth)):
            rated, _ = call(port, path, 200, method="POST", headers=quote_auth, body=initial["input"])
            assert rated["model_rating"] == expected_rating
            assert all("model_rating" not in candidate for candidate in rated["candidates"])
            assert "This text belongs in the model reviews." not in json.dumps(rated)
            if path == "/v1/quotes":
                assert rated["id"] == public["id"]
        blocked = quote(auth, max_total_usd_nanos=0)
        assert blocked["selected_offer_id"] is None and blocked["model_rating"] == expected_rating
        blocked_auto = quote(auth, model="auto", max_total_usd_nanos=0)
        assert blocked_auto["selected_offer_id"] is None and "model_rating" not in blocked_auto

        # Preserve review privacy even if a now-private model once had published ratings.
        database = urlsplit(settings["DATABASE_URL"])
        pg_env = dict(PATH=settings["PATH"], PGHOST=database.hostname, PGPORT=str(database.port),
                      PGUSER=database.username, PGPASSWORD=database.password, PGDATABASE=database.path.lstrip("/"))
        psql = (postgres_bin() / "psql", "-XqAtw", "-v", "ON_ERROR_STOP=1")
        reviews = "/v1/models/example_image/reviews"
        with ThreadPoolExecutor(max_workers=10) as review_clients:
            with hold_database_locks(psql, directory, pg_env, "LOCK TABLE model_reviews IN ACCESS EXCLUSIVE MODE;"):
                origin = {"Origin": "https://docs.example.test"}
                reads = [review_clients.submit(call, port, reviews, 503, headers=origin, timeout=3) for _ in range(10)]

                def waiting_for_reviews():
                    return int(command(*psql, "-c", """
                        SELECT count(*) FROM pg_locks WHERE relation = 'model_reviews'::regclass
                          AND mode = 'AccessShareLock' AND NOT granted;
                    """, cwd=directory, env=pg_env))

                eventually(waiting_for_reviews, "a review read to reach the held lock", timeout=2)
                waiters = 0
                for _ in range(5):
                    waiters = max(waiters, waiting_for_reviews())
                    sleep(0.03)
                print(f"Observed up to {waiters} blocked review reads", flush=True)
                started = monotonic()
                call(port, f"/v1/projects?account_id={account}", 200, headers=session, timeout=2)
                print(f"An independent project read took {(monotonic() - started) * 1000:.1f} ms", flush=True)
                assert waiters == 1
                for result in reads:
                    busy, headers = result.result()
                    assert busy["error"]["code"] == "model_reviews_busy" and headers["Retry-After"] == "2"
                    assert headers["Access-Control-Allow-Origin"] == "*"
                    assert "retry-after" in headers["Access-Control-Expose-Headers"].lower()
                    assert_private_response(headers)
                busy, headers = call(port, reviews + "/me", 503, headers=session, timeout=2)
                assert busy["error"]["code"] == "model_reviews_busy" and headers["Retry-After"] == "2"
                degraded, _ = call(port, "/v1/quotes", 200, method="POST", body=initial["input"], timeout=2)
                assert degraded["id"] == public["id"] and "model_rating" not in degraded
        recovered, _ = call(port, reviews, 200)
        assert recovered["rating_count"] == 1 and recovered["average_rating"] == 8
        assert recovered["reviews"][0]["review_text"] == "This text belongs in the model reviews."
        assert quote(auth)["model_rating"] == expected_rating
        print("PASS review pressure left project and quote reads available and ratings recovered after release")

        assert command(postgres_bin() / "psql", "-XAtw", "-v", "ON_ERROR_STOP=1", "-c", """
            INSERT INTO model_reviews (model, user_id, rating)
            SELECT 'private_image', user_id, rating FROM model_reviews WHERE model = 'example_image'
        """, cwd=directory, env=pg_env) == "INSERT 0 1"
        call(port, "/v1/models/private_image/reviews", 404)
        private = quote(auth, model="private_image")
        assert private["selected_offer_id"] == "private" and "model_rating" not in private
        # An updated public review does not invalidate the original signed dispatch terms.
        donor = submit(auth, initial)["id"]
        seed_history(directory, settings, donor)
        dry_run = {"task": "text_to_image", "model": "example_image", "prompt": "Synthetic preview",
                   "count": 1, "aspect_ratio": "1:1", "dry_run": True}
        floor = {"min_success_rate_bps": 9_000}
        required = {**initial["input"], "offer_thresholds": floor}
        with ThreadPoolExecutor(max_workers=10) as quote_clients:
            with hold_database_locks(psql, directory, pg_env, "LOCK TABLE gateway_provider_runs IN ACCESS EXCLUSIVE MODE;"):
                quotes = [quote_clients.submit(call, port, "/v1/quotes/scoped", 503, method="POST",
                          headers=auth, body=required, timeout=4) for _ in range(10)]

                def waiting_for_evidence():
                    return int(command(*psql, "-c", """
                        SELECT count(*) FROM pg_locks WHERE relation = 'gateway_provider_runs'::regclass
                          AND mode = 'AccessShareLock' AND NOT granted;
                    """, cwd=directory, env=pg_env))

                eventually(waiting_for_evidence, "a quote to reach the held evidence lock", timeout=2)
                waiters = 0
                for _ in range(6):
                    waiters = max(waiters, waiting_for_evidence())
                    sleep(0.04)
                print(f"Observed up to {waiters} blocked routing evidence reads", flush=True)
                started = monotonic()
                call(port, f"/v1/projects?account_id={account}", 200, headers=session, timeout=2)
                print(f"An independent project read took {(monotonic() - started) * 1000:.1f} ms with routing blocked", flush=True)
                assert waiters == 2
                for path, payload in (("/v1/catalog/quotes/scoped", initial["input"]),
                                      ("/v1/image", dry_run), (f"/v1/requests/{donor}/route-preview", {})):
                    busy, headers = call(port, path, 503, method="POST", headers=auth, body=payload, timeout=2)
                    assert busy["error"]["code"] == "routing_evidence_busy" and headers["Retry-After"] == "2"
                    assert_private_response(headers)
                for result in quotes:
                    busy, headers = result.result()
                    assert busy["error"]["code"] == "routing_evidence_busy" and headers["Retry-After"] == "2"
                    assert "id" not in busy
                    assert_private_response(headers)
                plain, _ = call(port, "/v1/quotes", 200, method="POST", body=initial["input"], timeout=2)
                assert plain["id"] == public["id"]

        def routing_signals():
            return call(port, "/internal/capacity", 200,
                        headers={"Authorization": f"Bearer {settings['TOKENCRAFT_CAPACITY_TOKEN']}"})[0]

        eventually(lambda: routing_signals()["routing_evidence_active"] == 0,
                   "the routing slots to return after cancellation", timeout=3)
        signals = routing_signals()
        assert signals["routing_evidence_capacity"] == 2
        assert signals["routing_evidence_rejected_total"] >= 8
        assert signals["routing_evidence_timed_out_total"] == 2
        reliable_only = quote(auth, offer_thresholds=floor, preferred_providers=["self_hosted"])
        assert reliable_only["selected_offer_id"] == "steady"
        assert reliable_only["candidates"][1]["reason"] == "below_offer_success_rate"
        assert reliable_only["input"]["offer_thresholds"] == floor
        with ThreadPoolExecutor(max_workers=12) as healthy_clients:
            burst = [healthy_clients.submit(call, port, "/v1/quotes/scoped", 200, method="POST",
                     headers=auth, body=required, timeout=3) for _ in range(12)]
            for result in burst:
                reply, _ = result.result()
                assert reply["selected_offer_id"] == "steady" and reply["input"]["offer_thresholds"] == floor
        print("PASS required evidence pressure left other reads available and quotes reapplied the original threshold")

        def routing_read_waits():
            return command(*psql, "-c", """
                SELECT EXISTS (
                    SELECT 1 FROM pg_locks WHERE relation = 'gateway_routing_policies'::regclass
                      AND mode = 'AccessShareLock' AND NOT granted
                );
            """, cwd=directory, env=pg_env) == "t"

        def check_revoked_preview(path, payload, caller, revoke):
            call(port, path, 200, method="POST", headers=caller, body=payload)
            with ThreadPoolExecutor(max_workers=1) as clients:
                with hold_database_locks(psql, directory, pg_env,
                                         "LOCK TABLE gateway_routing_policies IN ACCESS EXCLUSIVE MODE;"):
                    pending = clients.submit(call, port, path, 401, method="POST", headers=caller, body=payload, timeout=4)
                    eventually(routing_read_waits, "the preview to reach the held policy table", timeout=2)
                    revoke()
                reply, headers = pending.result(timeout=4)
            assert reply["error"]["code"] == "unauthorized"
            assert not {"id", "recorded", "current", "candidates"} & reply.keys()
            assert_private_response(headers)

        for path, payload in (
            ("/v1/quotes/scoped", required),
            ("/v1/catalog/quotes/scoped", initial["input"]),
            ("/v1/image", dry_run),
            (f"/v1/requests/{donor}/route-preview", {}),
        ):
            credential = create_key("client-a")
            caller = {"Authorization": "Bearer " + credential["token"]}
            key_path = f"/v1/projects/{project}/keys/{credential['id']}?account_id={account}"
            check_revoked_preview(path, payload, caller,
                                  lambda: call(port, key_path, 204, method="DELETE", headers=session))
            call(port, path, 200, method="POST", headers=auth, body=payload)
        print("PASS scoped quotes, media dry runs and saved previews checked current project key access")

        accepted = submit(auth, reliable_only)
        saved, _ = call(port, accepted["status_url"], 200, headers=auth)
        assert saved["quote"]["selected_offer_id"] == "steady"
        fast_only = quote(auth, offer_thresholds={"max_median_latency_ms": 500})
        assert fast_only["selected_offer_id"] == "cheap"
        assert fast_only["candidates"][1]["reason"] == "above_offer_median_latency"
        incompatible = quote(auth, offer_thresholds={**floor, "max_median_latency_ms": 500})
        assert incompatible["selected_offer_id"] is None
        unobserved = quote(key("without-history"), offer_thresholds=floor)
        assert unobserved["selected_offer_id"] is None
        assert all(row["reason"] == "insufficient_offer_evidence" for row in unobserved["candidates"])
        no_read = key("client-a", read=False)
        quote(no_read, 403, offer_thresholds=floor)
        submit(no_read, reliable_only, 403)
        quote(auth, 400, offer_thresholds={"min_success_rate_bps": 10_001})

        policy("recent_reliability", 0)
        reliable = quote(auth)
        assert reliable["selected_offer_id"] == "steady", reliable["performance_window"]
        assert reliable["performance_window"]["applied"] is True
        evidence = {row["offer_id"]: row["performance"] for row in reliable["candidates"]}
        assert evidence == {
            "cheap": {"samples": 20, "succeeded": 14, "unconfirmed": 3, "median_ms": 250},
            "steady": {"samples": 22, "succeeded": 21, "unconfirmed": 0, "median_ms": 900},
        }, evidence
        policy("cost_per_completion", 1)
        economic = quote(auth)
        assert economic["selected_offer_id"] == "steady"
        assert economic["performance_window"]["applied"] is True
        costs = {row["offer_id"]: row["performance"] for row in economic["candidates"]}
        assert costs["cheap"]["cost"] == {"settled": 20, "settled_usd_nanos": "2000"}
        assert costs["steady"]["cost"] == {"settled": 20, "settled_usd_nanos": "760"}
        admit = submit(auth, economic)
        saved, _ = call(port, admit["status_url"], 200, headers=auth)
        assert saved["quote"]["selected_offer_id"] == "steady"
        sibling = quote(key("client-b"))
        assert sibling["selected_offer_id"] == "cheap" and not sibling["performance_window"]["applied"]
        hidden = quote(key("client-a", read=False))
        assert hidden["selected_offer_id"] == "steady" and "performance_window" not in hidden
        assert all("performance" not in candidate for candidate in hidden["candidates"])
        assert quote(auth, preferred_providers=[])["selected_offer_id"] == "cheap"
        declining = quote(auth, preferred_providers=[], offer_thresholds={"min_success_rate_bps": 9_500})
        assert declining["selected_offer_id"] == "steady"
        fail = directory / "record-failure.sql"
        fail.write_text("""
            BEGIN;
            UPDATE gateway_requests SET failed_at = succeeded_at, succeeded_at = NULL
            WHERE id = 'req_00000000000000000000000021';
            UPDATE gateway_provider_runs SET error_code = 'connector_job_failed'
            WHERE request_id = 'req_00000000000000000000000021';
            COMMIT;
        """, encoding="utf-8")
        command(postgres_bin() / "psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", "-f", fail,
                cwd=directory, env=pg_env)
        submit(auth, declining, 409)
        assert connector.jobs == {}
        print("PASS scoped offer thresholds filter and seal eligible choices against changing evidence")
        scope = f"?account_id={account}&project_id={project}"
        check_revoked_preview(f"/v1/requests/{donor}/route-preview{scope}", {}, session,
                              lambda: call(port, "/v1/auth/logout", 200, method="POST", headers=session))
        print("PASS saved route previews checked current browser session access")
    print("PASS pricing, reliability and settled-cost routing through newer requests with different workload, operation or output")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-route-performance-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)


if __name__ == "__main__":
    main()
