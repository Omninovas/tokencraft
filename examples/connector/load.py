"""Measure a bounded batch against the bundled TokenCraft connector."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
import json
from math import ceil, isfinite
from random import uniform
from secrets import token_hex
from threading import Event, Lock
from time import monotonic, sleep
from typing import NamedTuple
from urllib.parse import urlencode, urlsplit


CLIENTS = ("load_client_a", "load_client_b")
IMAGE = {
    "model": "example_image",
    "task": "text_to_image",
    "prompt": "Synthetic connector load check",
    "count": 1,
    "aspect_ratio": "4:3",
}


class HttpError(RuntimeError):
    def __init__(self, path, status, code, retry_after):
        reason = f" ({code})" if code else ""
        super().__init__(f"{path.split('?')[0]} returned HTTP {status}{reason}")
        self.status = status
        self.code = code
        self.retry_after = retry_after


class AdmissionPacer:
    def __init__(self, rate):
        self.interval = 1 / rate
        self.next_attempt = 0.0
        self.lock = Lock()

    def wait(self, deadline):
        with self.lock:
            now = monotonic()
            attempt = max(now, self.next_attempt)
            if attempt >= deadline:
                return False
            if attempt > now:
                sleep(attempt - now)
            now = monotonic()
            if now >= deadline:
                return False
            self.next_attempt = now + self.interval
            return True


class RequestSample(NamedTuple):
    identifier: str
    client: str
    admission_seconds: float
    accepted_response_seconds: float
    terminal_seconds: float
    admission_retries: Counter[str]
    polls: int
    unchanged: int


def call(address, path, *, body=None, headers=None, expected=(200,)):
    connection = HTTPConnection(*address, timeout=8)
    headers = dict(headers or {})
    if body is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(body).encode()
    try:
        connection.request("GET" if body is None else "POST", path, body, headers)
        response = connection.getresponse()
        if response.status not in expected:
            code = None
            if response.status in (429, 503):
                try:
                    code = json.loads(response.read())["error"]["code"]
                except (ValueError, KeyError, TypeError):
                    pass
            raise HttpError(path, response.status, code, response.getheader("Retry-After"))
        raw = response.read()
        return json.loads(raw) if raw else None, response.headers
    finally:
        connection.close()


def read(address, path, headers, deadline, *, busy, expected=(200,)):
    while monotonic() < deadline:
        try:
            return call(address, path, headers=headers, expected=expected)
        except HttpError as error:
            if error.status != 503 or error.code not in ("database_busy", busy):
                raise
            try:
                delay = int(error.retry_after or "")
            except ValueError:
                raise error from None
            if delay <= 0 or monotonic() + delay >= deadline:
                raise
            sleep(delay)
    raise RuntimeError("load check reached its deadline before completing a read")


def provision(address):
    _, headers = call(address, "/v1/auth/signup", expected=(201,), body={
        "email": f"load-{token_hex(8)}@example.test",
        "password": token_hex(24),
        "display_name": "Disposable load check",
    })
    session = {"Cookie": headers["Set-Cookie"].split(";", 1)[0]}
    accounts, _ = call(address, "/v1/accounts", headers=session)
    account = accounts["accounts"][0]["account_id"]
    query = urlencode({"account_id": account})
    project, _ = call(address, f"/v1/projects?{query}", headers=session,
                      expected=(201,), body={"name": "Connector load check"})
    project = project["id"]
    key, _ = call(address, f"/v1/projects/{project}/service-principals?{query}",
                  headers=session, expected=(201,), body={
                      "name": "Load check",
                      "scopes": ["requests:submit", "requests:read", "usage:read"],
                  })
    return {"Authorization": f"Bearer {key['token']}"}


def request_history(address, bearer, deadline, **filters):
    received = set()
    after = None
    while True:
        query = urlencode({**filters, "after": after} if after else filters)
        page, _ = read(address, f"/v1/requests?{query}", bearer, deadline,
                       busy="request_history_capacity")
        for row in page["requests"]:
            if row["id"] in received:
                raise RuntimeError("request history repeated a request ID")
            received.add(row["id"])
            yield row
        next_after = page["next_after"]
        if not next_after:
            return
        if next_after == after or not page["requests"]:
            raise RuntimeError("request history cursor made no progress")
        after = next_after


QUEUE_STATES = ("queued", "running", "awaiting_reconciliation")


def queues(address, bearer, deadline):
    return {status: sum(1 for _ in request_history(address, bearer, deadline, status=status))
            for status in QUEUE_STATES}


def observe(address, bearer, done, deadline):
    peaks = dict.fromkeys(QUEUE_STATES, 0)
    samples = 0
    while not done.is_set():
        for status, count in queues(address, bearer, deadline).items():
            peaks[status] = max(peaks[status], count)
        samples += 1
        done.wait(0.25)
    return {"samples": samples, "peak": peaks}


def submit(address, headers, deadline, pacer):
    retries = Counter()
    while monotonic() < deadline:
        if pacer is not None and not pacer.wait(deadline):
            break
        start = monotonic()
        try:
            receipt, _ = call(address, "/v1/image", body=IMAGE, expected=(202,), headers=headers)
        except HttpError as error:
            if error.status == 429 and error.code in ("active_request_limit", "submission_rate_limit"):
                delay = max(0.1, int(error.retry_after or "1"))
            elif error.status == 503 and error.code == "database_busy":
                try:
                    delay = int(error.retry_after or "")
                except ValueError:
                    raise error from None
                if delay <= 0:
                    raise
            else:
                raise
            # Keep the original idempotency key and intent when retrying admission.
            retries[error.code] += 1
            delay += uniform(0, 0.25)
            if monotonic() + delay >= deadline:
                break
            sleep(delay)
        else:
            return receipt, monotonic() - start, retries
    raise RuntimeError(f"load check reached its deadline before admission after {sum(retries.values())} retries")


def execute(address, bearer, client, deadline, pacer):
    start = monotonic()
    headers = {
        **bearer,
        "Idempotency-Key": token_hex(16),
        "X-TokenCraft-Client-Ref": client,
    }
    receipt, accepted_response, retries = submit(address, headers, deadline, pacer)
    admitted = monotonic()
    identifier = receipt["id"]
    path = receipt["status_url"]
    if path not in (f"/v1/model-requests/{identifier}", f"/v1/requests/{identifier}"):
        raise RuntimeError("unexpected request status URL")
    headers = dict(bearer)
    polls = 0
    unchanged = 0
    while monotonic() < deadline:
        value, reply = read(address, path, headers, deadline, busy="status_read_busy", expected=(200, 304))
        polls += 1
        if value is None:
            unchanged += 1
        elif value["status"] == "succeeded":
            return RequestSample(identifier, client, admitted - start, accepted_response,
                                 monotonic() - start, retries, polls, unchanged)
        elif value["status"] not in {"queued", "running"}:
            raise RuntimeError(f"image request reached unexpected status {value['status']}")
        if reply.get("ETag"):
            headers["If-None-Match"] = reply["ETag"]
        sleep(min(2, max(0.1, float(reply.get("Retry-After", "1")))))
    raise RuntimeError("load check timed out while polling")


def verify_client(address, bearer, client, expected, deadline):
    received = set()
    for row in request_history(address, bearer, deadline, client_ref=client):
        if row["client_ref"] != client:
            raise RuntimeError(f"invalid history page for {client}")
        received.add(row["id"])
    if received != expected:
        raise RuntimeError(f"history did not match admitted requests for {client}")
    query = urlencode({"client_ref": client})
    usage, _ = read(address, f"/v1/usage?{query}", bearer, deadline, busy="usage_capacity")
    totals = usage["totals"]
    if any(totals[field] != len(expected) for field in ("requests", "succeeded", "completed_outputs")):
        raise RuntimeError(f"usage did not match terminal requests for {client}")


def latency(values):
    values = sorted(values)
    return {name: round(1_000 * values[ceil(len(values) * rank) - 1], 1)
            for name, rank in (("p50", 0.5), ("p95", 0.95), ("max", 1))}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--api", default="http://localhost:4000")
    parser.add_argument("--requests", type=int, default=64)
    parser.add_argument("--concurrency", type=int, default=12)
    parser.add_argument("--admission-rate", type=float, metavar="REQUESTS_PER_SECOND",
                        help="Pace admission attempts across all clients, including retries.")
    options = parser.parse_args()
    url = urlsplit(options.api)
    if (url.scheme != "http" or url.hostname not in {"localhost", "127.0.0.1"}
            or url.username is not None or url.path not in {"", "/"} or url.query or url.fragment):
        parser.error("--api must be a loopback HTTP origin")
    if not 1 <= options.requests <= 256 or not 1 <= options.concurrency <= 32:
        parser.error("use 1–256 requests and 1–32 concurrent clients")
    rate = options.admission_rate
    if rate is not None and (not isfinite(rate) or rate <= 0 or not isfinite(1 / rate)):
        parser.error("--admission-rate must be a positive finite rate")
    pacer = AdmissionPacer(rate) if rate is not None else None
    address = ("127.0.0.1", url.port or 80)

    ready, _ = call(address, "/ready")
    catalog, _ = call(address, "/v1/catalog/offers")
    offers = [(row["id"], row["provider"], row["adapter"]) for row in catalog["offers"]]
    if not ready.get("ready") or offers != [("example_image", "self_hosted", "connector_queue")]:
        parser.error("start the bundled connector with tokencraft dev")

    bearer = provision(address)
    done = Event()
    start = monotonic()
    deadline = start + 180
    with ThreadPoolExecutor(max_workers=options.concurrency + 1) as pool:
        watcher = pool.submit(observe, address, bearer, done, deadline)
        try:
            calls = (CLIENTS[index % len(CLIENTS)] for index in range(options.requests))
            records = list(pool.map(lambda client: execute(address, bearer, client, deadline, pacer), calls))
        finally:
            done.set()
        queue = watcher.result()
    elapsed = monotonic() - start
    if len({row.identifier for row in records}) != len(records):
        raise RuntimeError("independent submissions returned duplicate request IDs")
    client_counts = {}
    for client in CLIENTS:
        expected = {row.identifier for row in records if row.client == client}
        verify_client(address, bearer, client, expected, deadline)
        client_counts[client] = len(expected)
    if any(queues(address, bearer, deadline).values()):
        raise RuntimeError("request queue remained active after completion")
    admission_retries = Counter()
    for row in records:
        admission_retries.update(row.admission_retries)
    print(json.dumps({
        "requests": len(records),
        "concurrency": options.concurrency,
        "admission_rate_per_second": rate,
        "catalog_revision": catalog["revision"],
        "elapsed_seconds": round(elapsed, 2),
        "completed_per_second": round(len(records) / elapsed, 2),
        "admission_ms": latency([row.admission_seconds for row in records]),
        "accepted_response_ms": latency([row.accepted_response_seconds for row in records]),
        "admission_retries": dict(sorted(admission_retries.items())),
        "terminal_observed_ms": latency([row.terminal_seconds for row in records]),
        "polls": sum(row.polls for row in records),
        "polls_not_modified": sum(row.unchanged for row in records),
        "queue": queue,
        "verified_client_totals": client_counts,
    }, indent=2))


if __name__ == "__main__":
    main()
