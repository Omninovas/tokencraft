"""Serve the same console build in both disposable commerce rehearsals."""

from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import ssl
import subprocess
from threading import Thread
from urllib.parse import urlsplit


@contextmanager
def ingress(gateway_port, console, *, tls=None):
    class Handler(SimpleHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=console, **kwargs)

        def log_message(self, *_):
            pass

        def do_GET(self):
            path = urlsplit(self.path).path
            if path.startswith("/v1/") or path == "/ready":
                return self.forward()
            if not Path(self.translate_path(path)).is_file() and not Path(path).suffix:
                self.path = "/index.html"
            return super().do_GET()

        def forward(self):
            size = int(self.headers.get("Content-Length", "0"))
            request_headers = dict(self.headers)
            request_headers["X-Forwarded-For"] = "127.0.0.1"
            with_headers = {"Transfer-Encoding", "Connection", "Content-Length"}
            upstream = HTTPConnection("127.0.0.1", gateway_port, timeout=15)
            try:
                upstream.request(self.command, self.path, self.rfile.read(size) if size else None, request_headers)
                response = upstream.getresponse()
                body = response.read()
                self.send_response(response.status)
                for key, value in response.getheaders():
                    if key.title() not in with_headers:
                        self.send_header(key, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            finally:
                upstream.close()

        do_POST = do_PUT = do_DELETE = forward

    class FixtureIngress(ThreadingHTTPServer):
        request_queue_size = 64

    with FixtureIngress(("127.0.0.1", 0), Handler) as server:
        if tls:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.minimum_version = ssl.TLSVersion.TLSv1_2
            context.load_cert_chain(tls[0], tls[1])
            server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        yield_scheme = "https" if tls else "http"
        try:
            yield f"{yield_scheme}://localhost:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def check_browser(origin, mode):
    script = Path(__file__).with_name("browser_billing.mjs")
    env = {key: os.environ[key] for key in ("PATH", "PLAYWRIGHT_MODULE", "CHROMIUM_PATH") if key in os.environ}
    subprocess.run(["node", script, origin, mode], env=env, timeout=90, check=True)
