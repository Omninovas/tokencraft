"""Locate a matching suite of PostgreSQL server and client executables."""

import os
from pathlib import Path
import shutil
import subprocess


SERVER_TOOLS = ("postgres", "initdb", "pg_ctl", "pg_isready", "createdb", "psql")


def create_tls_files(directory, run):
    """Issue a short-lived localhost server certificate for a disposable cluster."""
    ca, key, certificate = (directory / name for name in ("ca.pem", "server.key", "server.pem"))
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=Disposable TokenCraft PostgreSQL CA", "-addext", "basicConstraints=critical,CA:TRUE",
        "-keyout", directory / "ca.key", "-out", ca)
    run("openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
        "-keyout", key, "-out", directory / "server.csr")
    extensions = directory / "extensions"
    extensions.write_text("subjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth\n")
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
