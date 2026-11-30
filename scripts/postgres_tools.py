"""Helpers for running disposable PostgreSQL fixtures."""

from contextlib import contextmanager
import os
from pathlib import Path
import shutil
import subprocess


SERVER_TOOLS = ("postgres", "initdb", "pg_ctl", "pg_isready", "createdb", "psql")


@contextmanager
def hold_database_locks(psql, directory, env, statement, *, commit=False):
    with subprocess.Popen(psql, cwd=directory, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as holder:
        try:
            holder.stdin.write(f"SET statement_timeout = '5s';\nBEGIN;\n{statement}\nSELECT 'held';\n")
            holder.stdin.flush()
            assert holder.stdout.readline().strip() == "held"
            yield
            if commit:
                holder.stdin.write("COMMIT;\n")
                holder.stdin.flush()
        finally:
            holder.stdin.close()
            assert holder.wait(timeout=5) == 0


def create_tls_files(directory, run):
    """Issue a short-lived localhost server certificate for a disposable cluster."""
    ca, key, certificate = (directory / name for name in ("ca.pem", "server.key", "server.pem"))
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=Disposable TokenCraft PostgreSQL CA", "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-addext", "subjectKeyIdentifier=hash",
        "-keyout", directory / "ca.key", "-out", ca)
    run("openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
        "-keyout", key, "-out", directory / "server.csr")
    extensions = directory / "extensions"
    extensions.write_text("subjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth\n"
                          "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\n"
                          "authorityKeyIdentifier=keyid,issuer\nsubjectKeyIdentifier=hash\n")
    run("openssl", "x509", "-req", "-in", directory / "server.csr", "-CA", ca, "-CAkey", directory / "ca.key",
        "-CAcreateserial", "-days", "1", "-extfile", extensions, "-out", certificate)
    return ca, key, certificate


def postgres_bin():
    def complete(folder):
        return all((folder / tool).is_file() and os.access(folder / tool, os.X_OK) for tool in SERVER_TOOLS)

    for folder in map(Path, os.get_exec_path()):
        if complete(folder):
            return folder.resolve()

    pg_config = shutil.which("pg_config")
    if pg_config:
        folder = Path(subprocess.check_output([pg_config, "--bindir"], text=True, timeout=5).strip())
        if complete(folder):
            return folder.resolve()
    raise SystemExit("Put a complete PostgreSQL 17 installation or its pg_config on PATH.")
