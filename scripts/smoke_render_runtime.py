"""Run the Render image against disposable PostgreSQL with verified TLS."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
import os
from pathlib import Path
import re
from secrets import token_hex
import signal
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep

from postgres_tools import create_tls_files, postgres_bin
from smoke_authenticated_gateway import (
    Gateway, admit, origin, verify_artifact, verify_evidence, verify_revision,
    verify_saved_receipt, wait_for_result,
)
from smoke_workflow_contract import FIXTURES, HOST, ROOT, call, command, loopback_port, provision, ready, service


def connector_receipt(token):
    request_id = "req_render_" + token_hex(16)
    headers = {"Authorization": f"Bearer {token}", "Idempotency-Key": request_id}
    body = {"version": 1, "request_id": request_id, "model": "example-image",
            "input": {"kind": "image", "prompt": "Render restart check", "count": 1, "aspect_ratio": "4:3"}}

    def submit(payload):
        result, _ = call(4019, "/v1/jobs", 200, method="POST", headers=headers, body=payload)
        assert result["version"] == 1 and result["request_id"] == request_id
        return result["outcome"]

    with ThreadPoolExecutor(max_workers=2) as workers:
        accepted, replay = workers.map(submit, (body, body))
    assert accepted == replay and accepted["status"] == "accepted"
    changed = {**body, "input": {**body["input"], "count": 2}}
    assert submit(changed) == {"status": "uncertain"}
    path = f"/v1/jobs/{accepted['handle']}"
    return path, headers


def read_connector_output(path, headers):
    call(4019, path, 401)
    job, _ = call(4019, path, 200, headers=headers)
    assert job == {"version": 1, "handle": path.rsplit("/", 1)[-1], "status": "succeeded"}
    png, media = call(4019, path + "/artifacts/0", 200, headers=headers)
    assert media.get_content_type() == "image/png" and png.startswith(b"\x89PNG\r\n\x1a\n")
    call(4019, path + "/artifacts/1", 404, headers=headers)
    return sha256(png).digest()


def verify(image, revision, directory):
    env = {"PATH": os.environ["PATH"], "LC_ALL": "C"}

    def run(*args, settings=env):
        return command(*args, cwd=directory, env=settings)

    ca, key, certificate = create_tls_files(directory, run)
    pg = postgres_bin()
    cluster, password_file = directory / "pg", directory / "password"
    password, runtime_password, connector_password = (token_hex(24) for _ in range(3))
    password_file.write_text(password + "\n")
    run(pg / "initdb", "-D", cluster, "--no-locale", "--encoding=UTF8", "--auth=scram-sha-256",
        "--username=tokencraft", "--pwfile", password_file)
    password_file.unlink()
    db_port, port = loopback_port(), loopback_port()
    pg_env = dict(env, PGHOST="localhost", PGPORT=str(db_port), PGUSER="tokencraft", PGPASSWORD=password,
                  PGSSLMODE="verify-full", PGSSLROOTCERT=str(ca), TOKENCRAFT_RUNTIME_APP_PASSWORD=runtime_password,
                  TOKENCRAFT_EXAMPLE_ROLE_PASSWORD=connector_password)

    def pg_ready():
        return subprocess.run([pg / "pg_isready", "-q", "-t", "1", "-d", "postgres"],
                              env=pg_env, timeout=3, check=False).returncode == 0

    db_command = [pg / "postgres", "-D", cluster, "-h", HOST, "-p", str(db_port),
                  "-c", "unix_socket_directories=", "-c", "ssl=on",
                  "-c", f"ssl_cert_file={certificate}", "-c", f"ssl_key_file={key}"]
    mounted_ca = "/tmp/fixture-ca.pem"
    # The two processes share a Linux runner's loopback. The gateway and cluster both bind only to loopback.
    docker = ("docker", "run", "--pull", "never", "--network", "host", "--cap-drop", "ALL",
              "--security-opt", "no-new-privileges",
              "--mount", f"type=bind,source={ca},target={mounted_ca},readonly", "--env", "DATABASE_URL")

    def database_url(user, secret):
        return f"postgresql://{user}:{secret}@localhost:{db_port}/postgres?sslmode=verify-full&sslrootcert={mounted_ca}"

    console = "https://console.example.test"
    connector_token = token_hex(32)
    runtime = dict(APP_BASE_URL=console, TOKENCRAFT_LISTEN_IP=HOST, PORT=str(port), SESSION_SECRET=token_hex(32),
                   TOKENCRAFT_DEMO_PAYLOAD_KEY=token_hex(32), TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE=connector_token,
                   TOKENCRAFT_EXAMPLE_CONNECTOR_DATABASE_URL=database_url("tokencraft_example", connector_password))
    settings = dict(env, **runtime, DATABASE_URL=database_url("tokencraft_runtime", runtime_password))
    forwarded = [argument for name in runtime for argument in ("--env", name)]
    address = origin(f"http://{HOST}:{port}")

    @contextmanager
    def start():
        instance = run(*docker, "--detach", *forwarded, image, settings=settings)
        try:
            deadline = monotonic() + 25
            while True:
                try:
                    if ready(port):
                        call(4019, "/v1/jobs/" + "0" * 64, 401)
                        break
                except (OSError, RuntimeError):
                    pass
                if monotonic() >= deadline or run("docker", "inspect", "--format", "{{.State.Running}}", instance) != "true":
                    raise RuntimeError("The Render image did not become ready")
                sleep(0.2)
            verify_revision(address, None, revision)
            yield
            run("docker", "stop", "--time", "25", instance)
            if run("docker", "inspect", "--format", "{{.State.ExitCode}}", instance) != "0":
                raise RuntimeError("The Render launcher did not drain and stop cleanly")
        except Exception:
            print(run("docker", "logs", instance), flush=True)
            raise
        finally:
            run("docker", "rm", "--force", instance)

    with service("postgres", db_command, directory, env, pg_ready, shutdown=signal.SIGINT):
        owner = dict(env, DATABASE_URL=database_url("tokencraft", password), FOUNDATION_ENV="staging")
        run(*docker, "--rm", "--env", "FOUNDATION_ENV", "--entrypoint", "admin-cli", image, "migrate", settings=owner)
        run(pg / "psql", "-Xqw", "-d", "postgres", "-v", "ON_ERROR_STOP=1", "-v", "runtime_role=tokencraft_runtime",
            "-f", FIXTURES / "create-runtime-role.sql", "-f", ROOT / "deploy/postgres/grant-runtime.sql", settings=pg_env)
        roles = directory / "example-role.sql"
        roles.write_text(
            "\\getenv connector_password TOKENCRAFT_EXAMPLE_ROLE_PASSWORD\n"
            "CREATE ROLE tokencraft_example LOGIN PASSWORD :'connector_password';\n",
            encoding="ascii",
        )
        run(pg / "psql", "-Xqw", "-d", "postgres", "-v", "ON_ERROR_STOP=1",
            "-v", "connector_role=tokencraft_example", "-f", roles,
            "-f", ROOT / "deploy/postgres/grant-example-connector.sql", settings=pg_env)
        limited = run(pg / "psql", "-XqAtw", "-d", "postgres", "-c", """
            SELECT has_table_privilege(current_user, 'tokencraft_example.jobs', 'INSERT')
                AND NOT has_table_privilege(current_user, 'tokencraft_example.jobs', 'UPDATE, DELETE')
                AND NOT has_table_privilege(current_user, 'public.gateway_requests', 'SELECT')
        """, settings=dict(pg_env, PGUSER="tokencraft_example", PGPASSWORD=connector_password))
        assert limited == "t", "The example connector login must only have receipt access"
        isolated = run(pg / "psql", "-XqAtw", "-d", "postgres", "-c", """
            SELECT NOT has_table_privilege('tokencraft_runtime', 'tokencraft_example.jobs', 'SELECT, INSERT')
        """, settings=pg_env)
        assert isolated == "t", "The gateway runtime login should not access the connector job store"
        with start():
            verified = run(pg / "psql", "-XqAtw", "-d", "postgres", "-c", """
                SELECT count(DISTINCT usename) = 2 AND bool_and(ssl)
                FROM pg_stat_ssl JOIN pg_stat_activity USING (pid)
                WHERE usename IN ('tokencraft_runtime', 'tokencraft_example')
            """, settings=pg_env)
            assert verified == "t", "The gateway and connector logins must both connect over TLS"
            session, account, project = provision(port, origin=console)
            key_record, _ = call(port, f"/v1/projects/{project}/service-principals?account_id={account}", 201,
                                 method="POST", headers=session, body={
                                     "name": "Render release check",
                                     "scopes": ["requests:submit", "requests:read", "usage:read"],
                                 })
            gateway = Gateway(address, key_record["token"], None, private_api=True, revision=revision)
            run_id = "render-smoke-" + token_hex(16)
            request_id, path, trace_id = admit(gateway, gateway, run_id)
            wait_for_result(gateway, path)
            verify_artifact(gateway, path)
            verify_evidence(gateway, request_id, path, run_id, trace_id)
            saved = verify_saved_receipt(gateway, request_id)
            connector_path, connector_headers = connector_receipt(connector_token)
            output_digest = read_connector_output(connector_path, connector_headers)
        with start():
            assert read_connector_output(connector_path, connector_headers) == output_digest
            assert verify_saved_receipt(gateway, request_id) == saved, "A restart changed the saved result or trace"
    print("PASS verified PostgreSQL TLS, settled gateway replay, and accepted connector receipt recovery across Render restart")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image")
    parser.add_argument("revision")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.revision):
        parser.error("revision must be a full lowercase Git SHA")
    with TemporaryDirectory(prefix="tokencraft-render-") as directory:
        verify(args.image, args.revision, Path(directory))


if __name__ == "__main__":
    main()
