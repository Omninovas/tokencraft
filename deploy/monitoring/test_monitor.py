"""Offline coverage of operator configuration, telemetry, alerts, and policy wiring."""

import base64
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import tempfile
from threading import Thread
import time
import unittest
from unittest.mock import patch
from http.client import HTTPConnection, HTTPMessage
from urllib.error import HTTPError

from autoscaling_snapshot import snapshot as scaling_snapshot
from history import History
from monitor import Collector, Console, Handler, evaluate, metrics
from sources import gpu_sample, load_config, observe_target, probe_url, replica_sample, sample_database

HERE = Path(__file__).parent
CAPACITY_TOKEN = "a" * 64
PLUGIN_TOKEN = "p" * 64
POLICY = {
    "consecutive_samples": 2,
    "queue_seconds": 60,
    "publication_seconds": 120,
    "webhook_seconds": 300,
    "failure_percent": 25,
    "minimum_outcomes": 10,
}


def sample():
    return {
        "window_seconds": 900, "database_primary": True, "truncated": False, "provider": {}, "compute": {},
        "eligible": 2, "oldest_eligible_seconds": 75, "database_connections_available": 20,
        "provider_work": {
            "submit": {"eligible": 2, "oldest_seconds": 75},
            "poll": {"eligible": 1, "oldest_seconds": 95},
            "lookup": {"eligible": 0, "oldest_seconds": None},
        },
        "publication": [], "request_queues": [], "workflow_queues": [],
        "delivery_queues": [], "workflow_outcomes": {},
    }


class Sources(unittest.TestCase):
    def test_cell_drain_observation_requires_bounded_unscoped_counts(self):
        cell = {"providers": ["fal"], "pg_service": "fixture", "reserved_connections": 0}
        data = sample()
        drain = {"unresolved_requests": 5001, "active_workflows": 2, "pending_webhooks": 0}
        with patch("sources.subprocess.run") as psql:
            psql.return_value.returncode = 0

            def read(scope=None):
                psql.return_value.stdout = json.dumps(data)
                return sample_database("psql", cell, [], {}, scope or {})["sample"]

            self.assertNotIn("maintenance", read())
            data["maintenance"] = {"paused": True, "drain": drain}
            self.assertEqual(read()["maintenance"]["drain"], drain)
            with self.assertRaisesRegex(ValueError, "invalid cell admission"):
                read({"account": "acct_fixture"})
            drain["unresolved_requests"] = 5002
            with self.assertRaisesRegex(ValueError, "invalid cell drain"):
                read()
            data["maintenance"] = {"paused": False, "drain": None}
            self.assertIs(read()["maintenance"]["paused"], False)

    def test_example_parses_without_reading_private_sources(self):
        with patch.dict(os.environ, TOKENCRAFT_CAPACITY_TOKEN=CAPACITY_TOKEN, TOKENCRAFT_MONITOR_FAL=PLUGIN_TOKEN):
            config = load_config(HERE / "settings.example.json")
        self.assertEqual(config["cells"]["dev-cell"]["providers"], ["fal", "kinovi", "openrouter", "self_hosted"])
        self.assertEqual(config["targets"][2]["token"], PLUGIN_TOKEN)

    def test_compute_example_imports_the_gateway_stack_without_network(self):
        config = load_config(HERE / "settings.compute.example.json")
        targets = config["targets"]
        self.assertEqual([target["target"] for target in targets], ["primary", "standby"])
        self.assertEqual([target["url"] for target in targets],
                         ["http://127.0.0.1:4031/v1/models", "http://127.0.0.1:4032/v1/models"])
        for target in targets:
            self.assertEqual((target["cell"], target["provider"], target["stack"], target["cloud"], target["region"]),
                             ("dev-cell", "self_hosted", "local-chat", "local", "workstation"))
            self.assertEqual(target["expected_models"], ["local-chat"])
            self.assertIsNone(target["token"])
        self.assertEqual([target["id"] for target in targets], [
            target["id"] for target in load_config(HERE / "settings.compute.example.json")["targets"]
        ])

    def test_profile_overrides_keep_inference_credentials_out_of_health_checks(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            catalog = directory / "catalog.json"
            bindings = directory / "bindings.json"
            settings = directory / "settings.json"
            catalog.write_text(json.dumps({"version": 1, "offers": [
                {"provider": "self_hosted", "adapter": "openai_compatible_chat", "local_binding": "chat",
                 "upstream_model": model} for model in ("text-v2", "text-v1")
            ]}))
            bindings.write_text(json.dumps({"version": 1, "cell": "east", "bindings": [{
                "name": "chat", "targets": [
                    {"id": "primary", "endpoint": "https://provider.example/v1/chat/completions",
                     "key_env": "TOKENCRAFT_LOCAL_CHAT_KEY_PROVIDER", "zone": "east-a",
                     "location": {"cloud": "private", "region": "east"}},
                ],
            }]}))
            override = {"provider": "self_hosted", "stack": "chat", "target": "primary",
                        "id": "chat-east", "url": "https://status.example/ready", "token_env": "FIXTURE_PROBE"}
            cell = {"id": "east", "providers": ["self_hosted"], "compute_profile": {
                "catalog": "catalog.json", "bindings": "bindings.json", "probes": [override]}}
            data = {"version": 1, "cells": [cell], "targets": []}
            settings.write_text(json.dumps(data))
            with patch.dict(os.environ, {"FIXTURE_PROBE": PLUGIN_TOKEN, "TOKENCRAFT_LOCAL_CHAT_KEY_PROVIDER": "unread"}):
                target = load_config(settings)["targets"][0]
            self.assertEqual((target["id"], target["url"], target["token"]),
                             ("chat-east", "https://status.example/ready", PLUGIN_TOKEN))
            self.assertNotIn("expected_models", target)
            override["verify_models"] = True
            settings.write_text(json.dumps(data))
            with patch.dict(os.environ, {"FIXTURE_PROBE": PLUGIN_TOKEN}):
                target = load_config(settings)["targets"][0]
            self.assertEqual(target["expected_models"], ["text-v1", "text-v2"])
            result, _ = observe_target(target, lambda *_: (200, b'{"data":[{"id":"text-v1"},{"id":[]}]}'))
            self.assertEqual((result["status"], result["signals"]["missing_models"]), ("degraded", 1))
            result, _ = observe_target(target, lambda *_: (200, b'{"data":[{"id":"text-v1"},{"id":"text-v2"}]}'))
            self.assertEqual((result["status"], result["signals"]["missing_models"]), ("up", 0))
            self.assertNotIn("text-v1", json.dumps(result))

            override["target"] = "retired"
            settings.write_text(json.dumps(data))
            with self.assertRaisesRegex(ValueError, "override does not match"):
                load_config(settings)
            cell["id"] = "different"
            settings.write_text(json.dumps(data))
            with self.assertRaisesRegex(ValueError, "home cell must match"):
                load_config(settings)

            binding_data = json.loads(bindings.read_text())
            del binding_data["cell"]
            bindings.write_text(json.dumps(binding_data))
            cell["id"] = "dev-cell"
            override["target"] = "primary"
            settings.write_text(json.dumps(data))
            with patch.dict(os.environ, {"FIXTURE_PROBE": PLUGIN_TOKEN}):
                self.assertEqual(load_config(settings)["targets"][0]["cell"], "dev-cell")

    def test_remote_http_url_credentials_and_query_rejected(self):
        for url in ("http://private.example/ready", "https://a:b@example.test/ready",
                    "https://example.test/ready?secret=x", "https://example.test/ready#secret",
                    "https://example.test:0/ready", "https://example.test/health\\other"):
            with self.subTest(url=url), self.assertRaises(ValueError):
                probe_url(url)
        self.assertEqual(probe_url("http://[::1]:4000/ready").hostname, "::1")

    def test_replica_exposes_only_expected_checks_and_binding_shape(self):
        payload = json.dumps({"ready": True, "role": "worker", "instance_id": "d" * 32,
                              "provider_tasks": 4, "provider_capacity": 16,
                              "checks": {"migrations": "ready", "large_private_field": "not fetched",
                                         "database": {"untrusted": True}}, "local_bindings": ["f" * 64]})
        ready, signals, bindings = replica_sample(payload, "worker")
        self.assertTrue(ready)
        self.assertEqual(signals["checks"], {"migrations": "ready"})
        self.assertEqual(signals["instance_id"], "d" * 32)
        self.assertEqual(bindings["local"], ["f" * 64])
        with self.assertRaises(ValueError):
            replica_sample(payload, "gateway")

    def test_read_capacity_signals_export_known_aggregate_metrics(self):
        target = {"id": "gateway-a", "cell": "lab", "kind": "gateway",
                  "url": "http://127.0.0.1:4000/internal/capacity", "token": "fixture"}
        original = {"ready": True, "role": "api"}
        reports = {"usage_reports_active": 2, "usage_reports_capacity": 4,
                   "usage_reports_rejected_total": 21, "usage_reports_timed_out_total": 2,
                   "request_history_active": 2, "request_history_capacity": 2,
                   "request_history_rejected_total": 3, "request_history_timed_out_total": 1}

        def probe(payload):
            return observe_target(target, lambda *_: (200, json.dumps(payload).encode()))[0]

        result = probe({**original, **reports, "project_id": "private-fixture"})
        self.assertEqual(result["status"], "up")
        for key, value in reports.items():
            self.assertEqual(result["signals"][key], value)
        self.assertNotIn("private-fixture", json.dumps(result))
        snapshot = {"observed_at": 100, "targets": {"gateway-a": result}, "cells": {}}
        text = "\n".join(metrics(snapshot, [], False))
        labels = 'cell="lab",target="gateway-a",kind="gateway"'
        for key, value in reports.items():
            kind = "counter" if key.endswith("_total") else "gauge"
            self.assertIn(f"# TYPE tokencraft_monitor_{key} {kind}", text)
            self.assertIn(f"tokencraft_monitor_{key}{{{labels}}} {value}", text)

        older = probe(original)
        self.assertEqual(older["status"], "up")
        self.assertTrue(reports.keys().isdisjoint(older["signals"]))
        for invalid in ({"usage_reports_active": 5}, {"usage_reports_capacity": None},
                        {"usage_reports_rejected_total": True}, {"usage_reports_timed_out_total": -1},
                        {"request_history_active": 3}, {"request_history_timed_out_total": -1}):
            self.assertEqual(probe({**original, **reports, **invalid})["status"], "unknown")
        with self.assertRaisesRegex(ValueError, "requires an API role"):
            replica_sample(json.dumps({**original, **reports, "role": "worker"}), "worker")

    def test_plugin_probe_and_upstream_model_check_are_distinct(self):
        remote = "https://example.test/internal/monitoring"
        plugin = {"id": "plugin-a", "cell": "lab", "kind": "plugin", "provider": "fal",
                  "url": remote, "token": PLUGIN_TOKEN}
        result, _ = observe_target(plugin, lambda *_: (204, b""))
        self.assertEqual(result["status"], "up")
        self.assertNotIn("token", result)
        self.assertNotIn("url", result)
        result, _ = observe_target(plugin, lambda *_: (202, b""))
        self.assertEqual((result["status"], result["reason"]), ("unknown", "plugin_contract"))
        compute = dict(plugin, kind="compute", id="a", expected_model="image")
        result, _ = observe_target(compute, lambda *_: (200, b'{"data":[{"id":"other"}]}'))
        self.assertEqual((result["status"], result["reason"]), ("degraded", "model_unavailable"))

        def throttled(*_):
            raise HTTPError(remote, 429, "", {}, None)

        self.assertEqual(observe_target(plugin, throttled)[0]["reason"], "rate_limited")

    def test_gpu_invalid_sentinel_and_mig_do_not_pollute_physical_gpu(self):
        result = gpu_sample(b"""
DCGM_FI_DEV_GPU_UTIL{gpu="0",UUID="GPU-a"} 58
DCGM_FI_DEV_GPU_UTIL{gpu="0",UUID="GPU-a",GPU_I_ID="5"} 100
DCGM_FI_DEV_GPU_UTIL{gpu="1",UUID="GPU-b"} 9223372036854775794
DCGM_FI_DEV_FB_USED{gpu="0",UUID="GPU-a"} 400
DCGM_FI_DEV_FB_USED{gpu="1",UUID="GPU-b"} 500
DCGM_FI_DEV_GPU_TEMP{gpu="1",UUID="GPU-b"} NaN
""")
        self.assertEqual(result, {"gpu_utilization_percent": 58, "gpu_memory_used_mib": 900, "gpu_count": 2})


class Recording(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(prefix="tokencraft-monitor-")
        self.addCleanup(folder.cleanup)
        self.history = History(Path(folder.name, "state.sqlite"), 300)

    def record(self, timestamp, bad):
        properties = {
            "observed_at": timestamp, "targets": {"lab.2": {"status": "down" if bad else "up", "latency_ms": 3}},
            "cells": {"east": {"sample": {"provider": {"fal": {"p95_total_seconds": 6}}},
                               "scopes": {"review.1": {"sample": {"provider": {"fal": {"p95_total_seconds": 4}}}}}}},
        }
        self.history.record(properties, {"probe/lab.2": ("Fixture outage", bad)}, 2, 15)

    def test_incident_survives_restart_and_unknown_does_not_resolve(self):
        self.record(100, True)
        self.record(115, True)
        self.history = History(self.history.path, 300)
        self.record(130, None)
        self.record(145, False)
        snapshot, incidents = self.history.overview()
        self.assertEqual(snapshot["observed_at"], 145)
        self.assertIsNone(incidents[0]["resolved_at"])
        self.record(160, False)
        _, incidents = self.history.overview()
        self.assertEqual(incidents[0]["resolved_at"], 160)
        report = self.history.series("probe_latency", 100, 30, "lab.2")
        self.assertEqual(report["availability"], {"up": 3, "degraded": 0, "down": 2, "unknown": 0})
        self.assertEqual(len(report["points"]), 3)
        report = self.history.series("request_p95", 100, 30, "east", "fal", "review.1")
        self.assertEqual([point["value"] for point in report["points"]], [4, 4, 4])

    def test_retention_does_not_break_time_series_or_incident_resumes(self):
        self.record(100, True)
        self.record(200, True)
        self.assertFalse(self.history.overview()[1])
        self.record(215, True)
        self.record(600, True)
        report = self.history.series("probe_latency", 0, 30, "lab.2")
        self.assertEqual([point["observed_at"] for point in report["points"]], [600])
        self.assertEqual(self.history.overview()[1][0]["opened_at"], 215)
        with self.assertRaises(ValueError):
            self.record(600, False)

    def test_investigation_upgrade_preserves_legacy_audit_and_scope(self):
        request = "req_" + "1" * 26
        with tempfile.TemporaryDirectory() as root:
            path = Path(root, "legacy.sqlite")
            with closing(sqlite3.connect(path)) as db, db:
                db.executescript("""
                    CREATE TABLE request_investigations (
                        sequence INTEGER PRIMARY KEY,
                        observed_at INTEGER NOT NULL,
                        cell TEXT NOT NULL,
                        scope TEXT NOT NULL,
                        request_id TEXT NOT NULL,
                        outcome INTEGER NOT NULL CHECK (outcome IN (200, 404, 503))
                    );
                    CREATE INDEX request_investigations_scope
                        ON request_investigations (cell, scope, sequence DESC);
                    CREATE INDEX request_investigations_expiry ON request_investigations (observed_at);
                """)
                db.execute("INSERT INTO request_investigations VALUES (9, 100, 'lab', 'team', ?, 200)", (request,))
                db.execute("INSERT INTO request_investigations VALUES (12, 101, 'lab', 'other', ?, 404)", (request,))

            upgraded = History(path, 300)
            upgraded.record_request_investigation(102, "lab", "team", request, 409)
            reopened = History(path, 300)
            self.assertEqual([row["outcome"] for row in reopened.request_investigations(103, "lab", "team")], [409, 200])
            self.assertEqual([row["outcome"] for row in reopened.request_investigations(103, "lab", "other")], [404])
            with closing(reopened.connect()) as db:
                self.assertEqual([row["sequence"] for row in db.execute(
                    "SELECT sequence FROM request_investigations ORDER BY sequence"
                )], [9, 12, 13])


class IntegrationLogic(unittest.TestCase):
    def test_collection_uses_recent_worker_bindings_and_only_exports_aggregates(self):
        with tempfile.TemporaryDirectory() as root, patch("monitor.observe_target") as probe, patch("monitor.sample_database") as db:
            history = History(Path(root, "state.sqlite"), 300)
            target = {"id": "replica", "cell": "lab", "kind": "worker"}
            config = {
                "targets": [target], "alerts": POLICY, "interval_seconds": 15,
                "cells": {"lab": {"providers": ["fal"], "pg_service": "lab",
                                  "reserved_connections": 20, "scopes": {"team": {"account": "acct_test"}}}},
            }
            binding = {"local": [], "connector": ["b" * 64], "poll": ["b" * 64], "lookup": []}
            probe.return_value = (dict(target, status="up", latency_ms=2, signals={}), binding)
            db.side_effect = lambda *_: {"status": "up", "sample": sample()}
            collector = Collector(config, history, "/psql")
            with patch("monitor.time.time", return_value=100):
                collector.collect()
            probe.return_value = (dict(target, status="down", latency_ms=2, signals={}), None)
            with patch("monitor.time.time", return_value=115):
                collector.collect()
            current, incidents = history.overview()
            lab = current["cells"]["lab"]
            self.assertEqual(lab["queue_coverage"], "cached")
            self.assertEqual(lab["sample"]["eligible"], 2)
            self.assertNotIn("acct_test", json.dumps(current))
            self.assertNotIn("b" * 64, json.dumps(current))
            self.assertEqual(incidents[0]["key"], "dispatch/lab")
            self.assertIn('tokencraft_monitor_incident_open{rule="dispatch",subject="lab"} 1',
                          "\n".join(metrics(current, incidents, False)))
            self.assertNotIn("probe_seconds", "\n".join(metrics(current, incidents, True)))
            with patch("monitor.time.time", return_value=301):
                collector.collect()
            current, _ = history.overview()
            self.assertEqual(current["cells"]["lab"]["queue_coverage"], "unknown")
            self.assertIsNone(current["cells"]["lab"]["sample"]["eligible"])

    def test_dispatch_incident_requires_fresh_queue_coverage_to_recover(self):
        alert = 'tokencraft_monitor_incident_open{rule="dispatch",subject="lab"} 1'
        with tempfile.TemporaryDirectory() as root:
            history = History(Path(root, "state.sqlite"), 300)

            def record(at, coverage, count, age, decision, open_incident):
                data = sample()
                data.update(eligible=count, oldest_eligible_seconds=age)
                data["provider_work"]["submit"].update(eligible=count, oldest_seconds=age)
                snapshot = {"observed_at": at, "targets": {}, "cells": {"lab": {
                    "sample": data, "status": "up", "queue_coverage": coverage, "providers": [],
                }}}
                checks = evaluate(snapshot, POLICY)
                self.assertIs(checks["dispatch/lab"][1], decision)
                history.record(snapshot, checks, 2, 15)
                current, _ = history.overview()
                active = history.active_incidents()
                self.assertEqual([item["key"] for item in active], ["dispatch/lab"] if open_incident else [])
                self.assertEqual(alert in "\n".join(metrics(current, active, False)), open_incident)

            record(100, "fresh", 2, 75, True, False)
            record(115, "cached", 2, 75, True, True)
            record(130, "cached", 0, None, None, True)
            record(145, "cached", 1, 10, None, True)
            record(160, "unknown", None, None, None, True)
            record(175, "fresh", 2, None, None, True)
            record(190, "fresh", 0, None, False, True)
            record(205, "fresh", 1, 10, False, False)

    def test_provider_failure_threshold_and_insufficient_traffic(self):
        data = sample()
        data["provider"] = {"fal": {"failed": 3, "uncertain": 1, "succeeded": 6}}
        state = {"targets": {}, "cells": {"lab": {"sample": data, "status": "up", "queue_coverage": "fresh",
                                                "providers": ["fal", "kinovi"]}}}
        alerts = evaluate(state, POLICY)
        self.assertIs(alerts["provider/lab/fal"][1], True)
        self.assertIsNone(alerts["provider/lab/kinovi"][1])

    def test_recovered_fallback_rejections_still_count_against_the_previous_provider(self):
        data = sample()
        data["provider"] = {"alternate": {"failed": 0, "uncertain": 0, "succeeded": 10}}
        data["provider_fallback_rejections"] = {"previous": 10, "sparse": 1}
        snapshot = {"observed_at": 100, "targets": {}, "cells": {"lab": {
            "sample": data, "status": "up", "queue_coverage": "fresh",
            "providers": ["alternate", "previous", "sparse"],
        }}}
        alerts = evaluate(snapshot, POLICY)
        self.assertIs(alerts["provider/lab/previous"][1], True)
        self.assertIs(alerts["provider/lab/alternate"][1], False)
        self.assertIsNone(alerts["provider/lab/sparse"][1])
        self.assertIn('tokencraft_monitor_provider_fallback_rejected{cell="lab",provider="previous"} 10',
                      "\n".join(metrics(snapshot, [], False)))
        self.assertIn('tokencraft_monitor_provider_fallback_rejected{cell="lab",provider="alternate"} 0',
                      "\n".join(metrics(snapshot, [], False)))

        data["truncated"] = True
        self.assertIsNone(evaluate(snapshot, POLICY)["provider/lab/previous"][1])
        data["truncated"] = False
        del data["provider_fallback_rejections"]
        self.assertIsNone(evaluate(snapshot, POLICY)["provider/lab/alternate"][1])

    def test_incomplete_queue_samples_can_alert_but_cannot_resolve_incidents(self):
        data = sample()
        data.update(
            truncated=True,
            publication_pending_capped=True,
            publication=[{"oldest_pending_seconds": 121}],
            workflow_queues_capped=True,
            workflow_queues=[{"overdue": 1}],
            delivery_queues=[{"kind": "webhook_pending", "count": 5001, "oldest_seconds": 301}],
        )
        snapshot = {"targets": {}, "cells": {"lab": {
            "sample": data, "status": "up", "queue_coverage": "unknown", "providers": [],
        }}}
        queue_incidents = {"publication/lab", "workflow/lab", "webhook/lab"}
        with tempfile.TemporaryDirectory() as root:
            history = History(Path(root, "state.sqlite"), 300)

            def record(at, expected):
                checks = evaluate(snapshot, POLICY)
                for key in queue_incidents:
                    self.assertIs(checks[key][1], expected)
                history.record({**snapshot, "observed_at": at}, checks, 2, 15)

            record(100, True)
            record(115, True)
            self.assertEqual({row["key"] for row in history.active_incidents()}, queue_incidents)

            data["publication"][0]["oldest_pending_seconds"] = 0
            data["workflow_queues"][0]["overdue"] = 0
            data["delivery_queues"][0]["oldest_seconds"] = 0
            record(130, None)
            record(145, None)
            self.assertEqual({row["key"] for row in history.active_incidents()}, queue_incidents)

            # Older SQL returned publication counts only for the bounded traffic cohort.
            del data["publication_pending_capped"]
            self.assertIsNone(evaluate(snapshot, POLICY)["publication/lab"][1])

            data.update(publication_pending_capped=False, workflow_queues_capped=False)
            data["delivery_queues"][0]["count"] = 0
            record(160, False)
            record(175, False)
            self.assertEqual(history.active_incidents(), [])

    def test_scale_adapter_requires_matching_inventory_freshness_and_headroom(self):
        obs = {"observed_at": 110, "cells": {"lab": {"sample": sample(), "queue_coverage": "fresh",
               "worker_bindings_uniform": True, "reserved_connections": 20}}, "targets": {
               "api": {"id": "api", "cell": "lab", "kind": "gateway", "status": "up",
                       "signals": {"instance_id": "a" * 32, "sse_readers": 8, "sse_capacity": 32}},
               "work": {"id": "work", "cell": "lab", "kind": "worker", "status": "up",
                        "signals": {"instance_id": "b" * 32, "provider_tasks": 15, "provider_capacity": 16}},
        }}
        source = {"cell": "lab", "observed_at": 108, "database_healthy": True, "reserve_connections": 20,
                  "api": {"replicas": ["api"], "desired": 1, "stable": True, "deployment_version": "x", "cpu_fraction": .6},
                  "worker": {"replicas": ["work"], "desired": 1, "stable": True, "deployment_version": "y"}}
        computed = scaling_snapshot(obs, source, 115)
        self.assertEqual(computed["observed_at"], 108)
        self.assertIsNone(computed["database"]["admissions_paused"])
        self.assertIs(computed["database"]["primary"], True)
        maintenance = obs["cells"]["lab"]["sample"]
        source["database_primary"] = True
        maintenance.pop("database_primary")
        self.assertIs(scaling_snapshot(obs, source, 115)["database"]["primary"], False)
        maintenance["database_primary"] = False
        self.assertIs(scaling_snapshot(obs, source, 115)["database"]["primary"], False)
        maintenance["database_primary"] = True
        for paused in (True, False):
            maintenance["maintenance"] = {"paused": paused}
            source["admissions_paused"] = not paused
            self.assertIs(scaling_snapshot(obs, source, 115)["database"]["admissions_paused"], paused)
        self.assertEqual(computed["worker"]["oldest_ready_age_seconds"], 95)
        self.assertEqual(computed["worker"]["eligible_sample"], 3)
        self.assertFalse(computed["worker"]["provider_headroom"])
        self.assertRegex(computed["api"]["replica_set"], r"^[0-9a-f]{64}$")
        obs["targets"]["alias"] = dict(obs["targets"]["api"], id="alias")
        source["api"].update(desired=2, replicas=["api", "alias"])
        with self.assertRaisesRegex(ValueError, "same replica process"):
            scaling_snapshot(obs, source, 115)
        del obs["targets"]["alias"]
        source["api"].update(desired=1, replicas=["api"])
        instance = obs["targets"]["api"]["signals"].pop("instance_id")
        with self.assertRaisesRegex(ValueError, "valid instance ID"):
            scaling_snapshot(obs, source, 115)
        obs["targets"]["api"]["signals"]["instance_id"] = instance
        with self.assertRaises(ValueError):
            scaling_snapshot(obs, source, 200)
        obs["cells"]["lab"]["queue_coverage"] = "cached"
        with self.assertRaises(ValueError):
            scaling_snapshot(obs, source, 115)

    def test_console_rejects_missing_and_duplicate_authorization(self):
        class Fake(Handler):
            def __init__(self):
                self.path = "/metrics"
                self.headers = HTTPMessage()
                self.server = type("Server", (), {"auth": b"Basic " + base64.b64encode(b"operator:fixture")})()
                self.status = None

            def reply(self, status, *_args):
                self.status = status

        request = Fake()
        request.do_GET()
        self.assertEqual(request.status, 401)
        for _ in range(2):
            request.headers["Authorization"] = request.server.auth.decode()
        request.do_GET()
        self.assertEqual(request.status, 401)

    def test_metrics_keep_open_incidents_when_live_samples_go_stale(self):
        auth = b"Basic " + base64.b64encode(b"operator:fixture")
        incident = b'tokencraft_monitor_incident_open{rule="provider",subject="lab/fal"} 1'
        live_metric = b'tokencraft_monitor_provider_failed{cell="lab",provider="fal"} 3'
        data = sample()
        data["provider"] = {"fal": {"failed": 3}}
        with tempfile.TemporaryDirectory() as root:
            history = History(Path(root, "state.sqlite"), 300)
            server = type("Server", (), {"auth": auth, "history": history, "interval": 15, "assets": {}})()

            class Scrape(Handler):
                def __init__(self, authorized):
                    self.path, self.server = "/metrics", server
                    self.headers = HTTPMessage()
                    if authorized:
                        self.headers["Authorization"] = auth.decode()

                def reply(self, status, body=b"", _content_type=None):
                    self.response = (status, body)

            def scrape(now, authorized=True):
                request = Scrape(authorized)
                with patch("monitor.time.time", return_value=now):
                    request.do_GET()
                return request.response

            def record(at, unhealthy):
                snapshot = {"observed_at": at, "targets": {}, "cells": {"lab": {
                    "status": "up", "sample": data,
                }}}
                history.record(snapshot, {"provider/lab/fal": ("Fixture outage", unhealthy)}, 2, 15)

            record(100, True)
            record(115, True)
            status, fresh = scrape(160)
            self.assertEqual(status, 200)
            self.assertIn(b"tokencraft_monitor_up 1", fresh)
            self.assertIn(live_metric, fresh)
            self.assertIn(incident, fresh)

            self.assertEqual(scrape(161, authorized=False)[0], 401)
            status, stale = scrape(161)
            self.assertEqual(status, 200)
            self.assertIn(b"tokencraft_monitor_up 0", stale)
            self.assertNotIn(b"tokencraft_monitor_provider_failed", stale)
            self.assertIn(incident, stale)

            record(170, False)
            self.assertIn(incident, scrape(170)[1])
            record(185, False)
            self.assertNotIn(incident, scrape(185)[1])

    def test_console_reports_storage_read_failure_and_recovers(self):
        storage_error = sqlite3.OperationalError("private state path")
        with tempfile.TemporaryDirectory() as root:
            history = History(Path(root, "state.sqlite"), 300)
            sample = {"observed_at": int(time.time()), "targets": {}, "cells": {}}
            history.record(sample, {}, 2, 15)
            with Console(("127.0.0.1", 0), "fixture", history, 15, {}, None) as server:
                listener = Thread(target=server.serve_forever)
                listener.start()

                def get(path, expected, *, authorized=True):
                    with closing(HTTPConnection(*server.server_address, timeout=3)) as client:
                        headers = {"Authorization": server.auth.decode()} if authorized else {}
                        client.request("GET", path, headers=headers)
                        response = client.getresponse()
                        body = response.read()
                        self.assertEqual(response.status, expected)
                        self.assertEqual(response.headers.get_all("Cache-Control"), ["private, no-store"])
                        self.assertNotIn(b"private state path", body)
                        return body

                try:
                    with patch.object(history, "connect", side_effect=storage_error):
                        get("/healthz", 401, authorized=False)
                        get("/", 200)
                        self.assertEqual(json.loads(get("/healthz", 503)), {"collector_fresh": False})
                        self.assertEqual(get("/api/overview", 503), b"Monitoring state unavailable")
                        self.assertEqual(get("/metrics", 503), b"Monitoring state unavailable")
                        self.assertEqual(get("/api/history?metric=probe_latency&id=fixture", 503),
                                         b"Monitoring history unavailable")

                    with patch.object(history, "active_incidents", side_effect=storage_error):
                        get("/metrics", 503)
                        self.assertEqual(json.loads(get("/healthz", 200)), {"collector_fresh": True})

                    self.assertEqual(json.loads(get("/api/overview", 200))["snapshot"], sample)
                    self.assertIn(b"tokencraft_monitor_up 1", get("/metrics", 200))
                finally:
                    server.shutdown()
                    listener.join()

    def test_no_trace_export_requires_auth_and_audits_final_status(self):
        auth = b"Basic " + base64.b64encode(b"operator:fixture")
        request = "req_" + "0" * 26
        record = {"request_id": request, "trace_id": None, "admission_span_id": None}
        with tempfile.TemporaryDirectory() as root, patch("monitor.inspect_request", return_value=record) as inspect:
            history = History(Path(root, "state.sqlite"), 300)
            server = type("Server", (), {
                "auth": auth, "history": history, "psql": "/psql",
                "cells": {
                    "lab": {"pg_service": "fixture", "scopes": {"team": {"account": "fixture"}}},
                    "probes-only": {"pg_service": None, "scopes": {}},
                },
            })()

            class Request(Handler):
                def __init__(self, path, credential):
                    self.path, self.server = path, server
                    self.headers = HTTPMessage()
                    if credential:
                        self.headers["Authorization"] = credential.decode()

                def reply(self, status, body=b"", _content_type=None):
                    self.response = (status, body)

            def call(path, credential=auth):
                incoming = Request(path, credential)
                incoming.do_GET()
                return incoming.response

            lookup = "/api/requests/" + request
            query = "?cell=lab&scope=team"
            export = lookup + "/otlp" + query
            audit = "/api/investigations" + query
            self.assertEqual(call(export, None)[0], 401)
            self.assertEqual(call(audit, None)[0], 401)
            inspect.assert_not_called()

            status, diagnostic = call(lookup + query)
            self.assertEqual((status, json.loads(diagnostic)), (200, record))
            status, unavailable = call(export)
            self.assertEqual((status, json.loads(unavailable)), (409, {"error": "request_trace_unavailable"}))
            status, report = call(audit)
            self.assertEqual(status, 200)
            self.assertEqual([row["outcome"] for row in json.loads(report)["investigations"]], [409, 200])
            self.assertEqual(call(export, auth + b"invalid")[0], 401)
            self.assertEqual(inspect.call_count, 2)
            self.assertEqual(call(lookup + "?cell=probes-only")[0], 503)
            _, probe_audit = call("/api/investigations?cell=probes-only")
            self.assertEqual([row["outcome"] for row in json.loads(probe_audit)["investigations"]], [503])


if __name__ == "__main__":
    unittest.main()
