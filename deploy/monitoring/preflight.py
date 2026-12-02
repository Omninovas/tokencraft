"""Opt-in execution and latest report for reviewed compute preflight jobs."""

import fcntl
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time

from sources import fields, probe_url, require_id, require_int


REPORT_LIMIT = 64 * 1024
RUN_LIMIT_SECONDS = 600


def load_settings(directory, data, cells):
    if data is None:
        return None
    fields(data, {"origin", "executable", "jobs"}, {"cooldown_seconds"})

    def file(name):
        if not isinstance(name, str) or not name or len(name) > 4096:
            raise ValueError("invalid preflight file reference")
        path = (directory / name).resolve(strict=True)
        if not path.is_file():
            raise ValueError("preflight file reference must name a regular file")
        return path

    raw_origin = data["origin"]
    if not isinstance(raw_origin, str):
        raise ValueError("invalid preflight origin")
    origin = probe_url(raw_origin if raw_origin.endswith("/") else raw_origin + "/")
    if origin.path != "/":
        raise ValueError("preflight origin must be the exact browser origin")
    host = f"[{origin.hostname}]" if ":" in origin.hostname else origin.hostname
    port = "" if origin.port in (None, 443 if origin.scheme == "https" else 80) else f":{origin.port}"
    origin = f"{origin.scheme}://{host}{port}"
    executable = file(data["executable"])
    if not os.access(executable, os.X_OK):
        raise ValueError("preflight executable is not executable")
    jobs = {}
    plans = set()
    if not isinstance(data["jobs"], list) or not 1 <= len(data["jobs"]) <= 32:
        raise ValueError("configure one to 32 preflight jobs")
    for job in data["jobs"]:
        fields(job, {"id", "cell", "catalog", "config", "chat_bindings"}, {"queue_bindings"})
        name = require_id(job["id"], "preflight job id")
        cell = require_id(job["cell"], "preflight cell")
        if name in jobs or cell not in cells:
            raise ValueError("preflight jobs must have unique IDs and a configured cell")
        plan = file(job["config"])
        if plan in plans:
            raise ValueError("configure each preflight plan once")
        plans.add(plan)
        jobs[name] = {
            "cell": cell, "catalog": file(job["catalog"]), "config": plan,
            "chat_bindings": file(job["chat_bindings"]),
            "queue_bindings": file(job["queue_bindings"]) if "queue_bindings" in job else None,
        }
    return {
        "origin": origin, "executable": executable, "jobs": jobs,
        "cooldown": require_int(data.get("cooldown_seconds", 300), "preflight cooldown", 60, 86400),
    }


class Runner:
    def __init__(self, settings, directory):
        self.settings = settings
        self.directory = directory
        self.lock = threading.Lock()
        self.active = None
        self.process = None
        self.thread = None
        self.closed = False
        self.guard = (directory / "preflight.lock").open("ab")
        try:
            fcntl.flock(self.guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            self.guard.close()
            raise ValueError("another preflight runner owns this state directory") from None

    def _path(self, name):
        return self.directory / f"preflight-{name}.json"

    def _read(self, name):
        try:
            with self._path(name).open("rb") as source:
                payload = source.read(REPORT_LIMIT + 4096)
            if len(payload) < REPORT_LIMIT + 4096:
                record = json.loads(payload)
                if (isinstance(record, dict) and type(record.get("started_at")) is int
                        and record.get("state") in ("running", "passed", "failed", "unavailable")):
                    return record
        except (OSError, ValueError):
            pass
        return {"state": "never_run"}

    def _write(self, name, record):
        path = self._path(name)
        with tempfile.NamedTemporaryFile(dir=self.directory, delete=False) as output:
            temporary = Path(output.name)
            try:
                output.write(json.dumps(record, allow_nan=False, separators=(",", ":")).encode())
                output.flush()
                os.fsync(output.fileno())
                os.replace(temporary, path)
            finally:
                temporary.unlink(missing_ok=True)

    def status(self):
        with self.lock:
            result = []
            now = int(time.time())
            for name, job in self.settings["jobs"].items():
                record = self._read(name)
                if record["state"] == "running" and self.active != name:
                    record.update(state="unavailable", reason="run_interrupted")
                retry = max(0, record.get("started_at", 0) + self.settings["cooldown"] - now)
                result.append({"id": name, "cell": job["cell"], **record, "retry_after_seconds": retry})
            return {"enabled": True, "busy": self.active is not None, "jobs": result}

    def start(self, name):
        with self.lock:
            if name not in self.settings["jobs"]:
                return 404, {"error": "unknown_preflight_job"}
            if self.closed or self.active is not None:
                return 409, {"error": "preflight_busy"}
            now = int(time.time())
            retry = self._read(name).get("started_at", 0) + self.settings["cooldown"] - now
            if retry > 0:
                return 429, {"error": "preflight_cooldown", "retry_after_seconds": retry}
            previous = self._read(name).get("report")
            record = {"started_at": now, "state": "running"}
            if previous is not None:
                record["report"] = previous
            try:
                self._write(name, record)
            except OSError:
                return 503, {"error": "preflight_state_unavailable"}
            self.active = name
            self.thread = threading.Thread(target=self._run, args=(name, now, previous), name="compute-preflight")
            try:
                self.thread.start()
            except RuntimeError:
                self.thread = None
                self.active = None
                try:
                    self._write(name, {**record, "state": "unavailable", "reason": "runner_unavailable"})
                except OSError:
                    pass
                return 503, {"error": "runner_unavailable"}
            return 202, {"state": "running", "id": name}

    def _run(self, name, started_at, previous):
        record = {"started_at": started_at, "state": "unavailable", "reason": "runner_failed"}
        if previous is not None:
            record["report"] = previous
        job = self.settings["jobs"][name]
        try:
            with tempfile.TemporaryFile(dir=self.directory) as output:
                env = dict(os.environ, TOKENCRAFT_LOCAL_CHAT_BINDINGS=str(job["chat_bindings"]))
                env.pop("TOKENCRAFT_CONNECTORS", None)
                if job["queue_bindings"] is not None:
                    env["TOKENCRAFT_CONNECTORS"] = str(job["queue_bindings"])
                command = [self.settings["executable"], "catalog", "preflight",
                           "--catalog", job["catalog"], "--config", job["config"]]
                with self.lock:
                    if self.closed:
                        return
                    self.process = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL,
                                                    stdout=output, stderr=subprocess.DEVNULL)
                    process = self.process
                try:
                    exit_code = process.wait(timeout=RUN_LIMIT_SECONDS)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                    record["reason"] = "runner_timeout"
                else:
                    output.seek(0)
                    payload = output.read(REPORT_LIMIT + 1)
                    if payload and len(payload) <= REPORT_LIMIT and exit_code in {0, 1}:
                        report = json.loads(payload)
                        if (isinstance(report, dict) and report.get("version") == 1
                                and (report.get("cell") == job["cell"] or (exit_code == 1
                                     and report.get("configuration") == {"state": "failed", "code": "configuration_invalid"}))
                                and report.get("passed") is (exit_code == 0)):
                            record = {"started_at": started_at, "state": "passed" if exit_code == 0 else "failed",
                                      "report": report}
        except (OSError, ValueError):
            pass
        finally:
            with self.lock:
                try:
                    self._write(name, record)
                except (OSError, ValueError):
                    pass
                self.process = None
                self.active = None

    def close(self):
        with self.lock:
            self.closed = True
            if self.process is not None and self.process.poll() is None:
                self.process.kill()
            thread = self.thread
        if thread is not None:
            thread.join()
        self.guard.close()
