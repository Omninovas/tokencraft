"""Check direct chat offer evidence, threshold admission, and exact scope."""

import argparse
import json
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory

from smoke_connector_recovery import wait_for_status
from smoke_provider_throttle import database_fixture
from smoke_workflow_contract import ROOT, call, command, provision, ready, rehearse, service


PRIMARY, ALTERNATE = "fixture-chat", "fixture-partner"
WORKLOAD = {"kind": "text", "max_input_tokens": 64, "max_output_tokens": 8}
OPERATION = {"kind": "chat", "features": ["tool_calls", "text_output"]}
DEFINITION = {"model": PRIMARY, "workload": WORKLOAD, "operation": OPERATION}
BASIS = "provider_send_to_completion"


def seed(directory, psql, env, donors, account, project, sibling_project, unrelated):
    script = directory / "chat-route-samples.sql"
    script.write_text("""
        WITH specimens(n, variant) AS (
            SELECT n, CASE WHEN n <= 15 THEN 'success' WHEN n <= 18 THEN 'tool_missing'
                           WHEN n <= 20 THEN 'interrupted' ELSE 'success' END
            FROM generate_series(1, 40) n
            UNION ALL
            VALUES (41, 'other_client'), (42, 'other_project'), (43, 'other_account'),
                   (44, 'wrong_binding'), (45, 'wrong_upstream'), (46, 'wrong_workload'),
                   (47, 'wrong_features'), (48, 'wrong_asset_role'), (49, 'wrong_output'),
                   (50, 'no_send'), (51, 'no_handle'), (52, 'rejected'), (53, 'gateway_failure'),
                   (54, 'different_adapter'), (55, 'too_old'), (56, 'wrong_route'), (57, 'wrong_provider')
        ), fixtures AS MATERIALIZED (
            SELECT n, variant, r.account_id, r.project_id, r.actor_id, r.model, r.offer_id, r.provider,
                   r.adapter, r.quote, r.estimated_usd_nanos, p.binding_digest, p.upstream_model,
                   statement_timestamp() - CASE WHEN variant = 'too_old' THEN interval '8 days'
                       ELSE interval '1 hour' END + n * interval '1 second' AS created,
                   CASE WHEN n BETWEEN 21 AND 40 THEN interval '900 milliseconds'
                        ELSE interval '300 milliseconds' END AS duration
            FROM specimens
            JOIN gateway_requests r ON r.id = CASE WHEN n BETWEEN 21 AND 40 THEN :'alternate' ELSE :'primary' END
            JOIN gateway_provider_runs p ON p.request_id = r.id
        ), inserted AS (
            INSERT INTO gateway_requests (
                id, account_id, project_id, actor_id, idempotency_digest, intent_digest, client_ref,
                model, offer_id, provider, adapter, quote, estimated_usd_nanos,
                created_at, dispatched_at, provider_submit_started_at, succeeded_at, failed_at, uncertain_at
            )
            SELECT 'req_' || lpad(n::text, 26, '0'),
                   CASE WHEN variant = 'other_account' THEN :'other_account' ELSE account_id END,
                   CASE variant WHEN 'other_project' THEN :'sibling_project'
                                WHEN 'other_account' THEN :'other_project' ELSE project_id END,
                   actor_id, lpad(n::text, 64, 'b'), repeat('c', 64),
                   CASE WHEN variant = 'other_client' THEN 'chat-sibling' ELSE 'chat-evidence' END,
                   model, CASE WHEN n = 21 THEN 'fixture-chat' ELSE offer_id END,
                   CASE WHEN variant = 'wrong_provider' THEN 'unexpected-provider' ELSE provider END,
                   CASE WHEN variant = 'different_adapter' THEN 'connector_queue' ELSE adapter END,
                   CASE variant
                       WHEN 'wrong_workload' THEN jsonb_set(quote, '{input,workload,max_output_tokens}', '9')
                       WHEN 'wrong_features' THEN jsonb_set(quote, '{input,operation,features}', '["text_output"]')
                       WHEN 'wrong_asset_role' THEN jsonb_set(quote, '{input,operation,assets}', '[{"kind":"reference_image"}]')
                       WHEN 'wrong_output' THEN jsonb_set(quote, '{candidates,0,applied_output}', '{"format":"png"}')
                       ELSE quote
                   END,
                   estimated_usd_nanos, created, created + interval '50 milliseconds',
                   CASE WHEN variant <> 'no_send' THEN created + interval '200 milliseconds' END,
                   CASE WHEN variant NOT IN ('tool_missing', 'rejected', 'interrupted', 'gateway_failure')
                        THEN created + interval '200 milliseconds' + duration END,
                   CASE WHEN variant IN ('tool_missing', 'rejected') THEN created + interval '1 second' END,
                   CASE WHEN variant IN ('interrupted', 'gateway_failure') THEN created + interval '1 second' END
            FROM fixtures ORDER BY n RETURNING id
        )
        INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, upstream_handle, error_code, route_retries)
        SELECT i.id, CASE WHEN variant = 'wrong_binding' THEN repeat('d', 64) ELSE binding_digest END,
               CASE WHEN variant = 'wrong_upstream' THEN 'unexpected-upstream' ELSE upstream_model END,
               CASE WHEN variant NOT IN ('no_handle', 'rejected') THEN 'chat-handle-' || n END,
               CASE variant WHEN 'tool_missing' THEN 'provider_required_tool_missing'
                            WHEN 'rejected' THEN 'provider_rate_limited'
                            WHEN 'interrupted' THEN 'provider_stream_interrupted'
                            WHEN 'gateway_failure' THEN 'provider_result_unavailable' END,
               CASE WHEN n = 21 THEN '[{"kind":"offer_fallback","decision":{"next_offer_id":"fixture-partner"}}]'::jsonb
                    WHEN variant = 'wrong_route' THEN '[{"kind":"offer_fallback","decision":{"next_offer_id":"other"}}]'::jsonb
                    ELSE '[]'::jsonb END
        FROM inserted i JOIN fixtures f ON substring(i.id FROM 5)::integer = f.n;
    """, encoding="utf-8")
    other_account, other_project = unrelated
    values = {"primary": donors[PRIMARY], "alternate": donors[ALTERNATE], "sibling_project": sibling_project,
              "other_account": other_account, "other_project": other_project}
    variables = [arg for key, value in values.items() for arg in ("-v", f"{key}={value}")]
    command(*psql, *variables, "-f", script, cwd=directory, env=env)

    query = (ROOT / "crates/db-queries/src/gateway_requests/chat_route_performance.sql").read_text()
    probe = directory / "chat-route-probe.sql"
    probe.write_text(rf"""
        SELECT jsonb_agg(jsonb_build_object('id', r.offer_id, 'provider', r.provider, 'binding_digest', p.binding_digest,
            'upstream_model', p.upstream_model, 'applied_output', r.quote #> '{{candidates,0,applied_output}}'))
        AS targets FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
        WHERE r.id IN (:'primary', :'alternate') \gset
        PREPARE chat_outcomes(text,text,text,jsonb,jsonb,int,bigint,jsonb) AS
        {query};
        EXECUTE chat_outcomes(:'account', :'project', 'chat-evidence', :'workload', :'targets', 7, 100, :'cohort');
    """, encoding="utf-8")
    values.update(account=account, project=project, workload=json.dumps(WORKLOAD),
                  cohort=json.dumps({**OPERATION, "asset_roles": {}}))
    variables = [arg for key, value in values.items() for arg in ("-v", f"{key}={value}")]
    rows = command(*psql, *variables, "-f", probe, cwd=directory, env=env).splitlines()
    assert set(rows) == {f"{PRIMARY}|20|15|2|300|0|", f"{ALTERNATE}|20|20|0|900|0|"}, rows
    print("PASS direct chat SQL matches scope, persisted send, acceptance, active route, binding, workload, role and output",
          flush=True)


def verify(gateway, directory, settings, session, account, project, *, sql_only=False):
    port = int(settings["API_GATEWAY_PORT"])
    psql, pg_env, _ = database_fixture(directory, settings)
    catalog = json.loads(Path(settings["TOKENCRAFT_CORE_CATALOG"]).read_text())
    for offer in catalog["offers"]:
        if offer["id"] in (PRIMARY, ALTERNATE):
            offer["model"] = PRIMARY
            offer["capabilities"] = [{**OPERATION, "output": {"formats": ["json"]}}]
            price = 1000 if offer["id"] == PRIMARY else 2000
            offer["pricing"].update(usd_nanos_per_1000_input_tokens=price, usd_nanos_per_1000_output_tokens=price)
    catalog_path = directory / "chat-rank-catalog.json"
    catalog_path.write_text(json.dumps(catalog))
    config = dict(settings, TOKENCRAFT_CORE_CATALOG=str(catalog_path), TOKENCRAFT_PROCESS_ROLE="combined")

    def key(client, read=True):
        scopes = ["requests:submit", "requests:read"] if read else ["requests:submit"]
        value, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                        method="POST", headers=session, body={"name": client, "client_ref": client, "scopes": scopes})
        return {"Authorization": "Bearer " + value["token"]}

    def quote(auth, expected=200, *, pin=None, **hints):
        path = "/v1/quotes/scoped" + (f"?pinned_offer_id={pin}" if pin else "")
        return call(port, path, expected, method="POST", headers=auth, body={**DEFINITION, **hints})[0]

    def submit(auth, estimate, *, expected=202, pin=None):
        body = {"quote_id": estimate["id"], "input": estimate["input"],
                "messages": [{"role": "user", "content": "Chat route smoke fixture."}]}
        if pin:
            body["pinned_offer_id"] = pin
        return call(port, "/v1/requests", expected, method="POST",
                    headers={**auth, "Idempotency-Key": token_hex(16)}, body=body)[0]

    with service("chat-route-evidence", [gateway], directory, config, lambda: ready(port)):
        donor_key = key("chat-donor")
        donors = {}
        for offer in (PRIMARY, ALTERNATE):
            accepted = submit(donor_key, quote(donor_key, pin=offer), pin=offer)
            wait_for_status(port, accepted, donor_key, "succeeded", 10)
            donors[offer] = accepted["id"]
        project_row, _ = call(port, f"/v1/projects?account_id={account}", 201, method="POST", headers=session,
                              body={"name": "Other chat evidence project"})
        _, other_account, other_project = provision(port)
        seed(directory, psql, pg_env, donors, account, project, project_row["id"], (other_account, other_project))
        if sql_only:
            return

        auth = key("chat-evidence")
        compared = quote(auth)
        assert compared["selected_offer_id"] == PRIMARY
        evidence = {row["offer_id"]: row["performance"] for row in compared["candidates"]}
        assert evidence == {
            PRIMARY: {"samples": 20, "succeeded": 15, "unconfirmed": 2, "median_ms": 300, "latency_basis": BASIS},
            ALTERNATE: {"samples": 20, "succeeded": 20, "unconfirmed": 0, "median_ms": 900, "latency_basis": BASIS},
        }
        success = {"min_success_rate_bps": 9_000}
        reliable = quote(auth, offer_thresholds=success)
        assert reliable["selected_offer_id"] == ALTERNATE
        assert any(row["offer_id"] == PRIMARY and row["reason"] == "below_offer_success_rate"
                   for row in reliable["candidates"])
        assert quote(auth, offer_thresholds={"max_median_latency_ms": 500})["selected_offer_id"] == PRIMARY
        assert quote(auth, offer_thresholds={**success, "max_median_latency_ms": 500})["selected_offer_id"] is None
        assert quote(key("chat-sibling"), offer_thresholds=success)["selected_offer_id"] is None
        quote(key("chat-evidence", read=False), 403, offer_thresholds=success)
        accepted = submit(auth, reliable)
        wait_for_status(port, accepted, auth, "succeeded", 10)

        path = f"/v1/routing-policy?account_id={account}"
        policy, _ = call(port, path, 200, headers=session)
        next_policy, _ = call(port, path, 200, method="PUT", headers=session,
                              body={"expected_revision": policy["revision"], "policy": {"route_ranking": "recent_reliability"}})
        ranked = quote(auth)
        assert ranked["selected_offer_id"] == ALTERNATE and ranked["performance_window"]["applied"]
        call(port, path, 200, method="PUT", headers=session, body={
            "expected_revision": next_policy["revision"], "policy": {"route_ranking": "cost_per_completion"},
        })
        priced = quote(auth)
        assert priced["selected_offer_id"] == PRIMARY and not priced["performance_window"]["applied"]
        assert all("cost" not in row["performance"] for row in priced["candidates"])
    print("PASS direct chat scoped quotes apply success and latency thresholds and preserve the separate settled-cost rule",
          flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tokencraft-chat-route-performance-") as directory:
        rehearse(args.gateway.resolve(strict=True), args.admin.resolve(strict=True), Path(directory), verification=verify)


if __name__ == "__main__":
    main()
