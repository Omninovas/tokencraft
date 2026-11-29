"""Verify that the Render launcher supervises and shuts down its child processes."""

import os
from pathlib import Path
from secrets import token_hex
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
import unittest


ROOT = Path(__file__).resolve().parents[1]
CHILD = r"""
import os
from pathlib import Path
import signal
import sys
import time

executable = Path(__file__)
name = executable.name
root = executable.parent.parent
if name == 'tokencraft':
    (root / 'connector-environment').write_text('\n'.join(os.environ.keys()))
    (root / 'connector-arguments').write_text('\n'.join(sys.argv[1:]))

def terminate(*_):
    if name == 'api-gateway':
        if (root / 'stall-gateway').exists():
            return
        time.sleep(0.3)
        (root / 'gateway-drained').write_text(str(not (root / 'connector-stopped').exists()))
        if (root / 'failed-drain').exists():
            sys.exit(1)
    elif name == 'tokencraft':
        (root / 'connector-stopped').touch()
    else:
        (root / 'initializer-stopped').touch()
    sys.exit(0)

signal.signal(signal.SIGTERM, terminate)
signal.signal(signal.SIGUSR1, lambda *_: sys.exit(0))
(root / (name + '.pid')).write_text(str(os.getpid()))
while True:
    signal.pause()
"""


class RenderLauncherTest(unittest.TestCase):
    def start(self, root, *, initialize=False, durable_connector=False):
        launcher = root / "serve-render-demo.sh"
        shutil.copy2(ROOT / "scripts/serve-render-demo.sh", launcher)
        binaries = root / "bin"
        binaries.mkdir()
        for name in ("admin-cli", "api-gateway", "tokencraft"):
            child = binaries / name
            child.write_text(f"#!{sys.executable}\n" + CHILD)
            child.chmod(0o700)
        environment = {
            "PATH": os.pathsep.join((str(binaries), "/usr/bin", "/bin")),
            "TMPDIR": str(root),
            "DATABASE_URL": "postgresql://example.invalid",
            "APP_BASE_URL": "https://console.example.test",
            "SESSION_SECRET": token_hex(32),
            "TOKENCRAFT_DEMO_PAYLOAD_KEY": token_hex(32),
            "TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE": token_hex(32),
        }
        if "BASH_ENV" in os.environ:
            environment["BASH_ENV"] = os.environ["BASH_ENV"]
        if initialize:
            environment["TOKENCRAFT_RENDER_MIGRATE_ON_START"] = "true"
        if durable_connector:
            environment["TOKENCRAFT_EXAMPLE_CONNECTOR_DATABASE_URL"] = "postgresql://connector.example.invalid"
        launcher = subprocess.Popen(["bash", launcher], cwd=root, env=environment,
                                    start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(self.reap, launcher)
        deadline = monotonic() + 5
        names = ("admin-cli",) if initialize else ("api-gateway", "tokencraft")
        while launcher.poll() is None and monotonic() < deadline:
            if all((root / f"{name}.pid").exists() for name in names):
                return launcher
            sleep(0.02)
        self.fail(f"The Render launcher did not start {', '.join(names)}")

    @staticmethod
    def reap(launcher):
        try:
            os.killpg(launcher.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        launcher.communicate(timeout=5)

    def test_shutdown_drains_gateway_before_stopping_connector(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            launcher = self.start(root)
            launcher.terminate()
            _, error = launcher.communicate(timeout=5)
            self.assertEqual(launcher.returncode, 0, error)
            self.assertEqual((root / "gateway-drained").read_text(), "True")
            self.assertTrue((root / "connector-stopped").exists())
            names = set((root / "connector-environment").read_text().splitlines())
            self.assertIn("TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE", names)
            self.assertTrue(names.isdisjoint({"DATABASE_URL", "SESSION_SECRET", "TOKENCRAFT_DEMO_PAYLOAD_KEY",
                                              "TOKENCRAFT_EXAMPLE_CONNECTOR_DATABASE_URL"}))
            storage = (root / "connector-arguments").read_text().splitlines()[1]
            self.assertFalse(Path(storage).exists())

    def test_postgres_connector_receives_its_own_credentials(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            launcher = self.start(root, durable_connector=True)
            launcher.terminate()
            _, error = launcher.communicate(timeout=5)
            self.assertEqual(launcher.returncode, 0, error)
            names = set((root / "connector-environment").read_text().splitlines())
            self.assertIn("TOKENCRAFT_EXAMPLE_CONNECTOR_DATABASE_URL", names)
            self.assertTrue(names.isdisjoint({"DATABASE_URL", "SESSION_SECRET", "TOKENCRAFT_DEMO_PAYLOAD_KEY"}))
            self.assertEqual((root / "connector-arguments").read_text().splitlines(),
                             ["example-connector", "--postgres"])

    def test_unexpected_clean_exit_fails_the_launcher(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            launcher = self.start(root)
            os.kill(int((root / "api-gateway.pid").read_text()), signal.SIGUSR1)
            _, error = launcher.communicate(timeout=5)
            self.assertEqual(launcher.returncode, 1, error)
            self.assertTrue((root / "connector-stopped").exists())

    def test_shutdown_is_bounded_with_a_stalled_gateway(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "stall-gateway").touch()
            launcher = self.start(root)
            launcher.terminate()
            _, error = launcher.communicate(timeout=26)
            self.assertEqual(launcher.returncode, 1, error)
            self.assertIn(b"api-gateway did not stop", error)
            self.assertTrue((root / "connector-stopped").exists())

    def test_gateway_drain_failure_fails_the_launcher(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "failed-drain").touch()
            launcher = self.start(root)
            launcher.terminate()
            _, error = launcher.communicate(timeout=5)
            self.assertEqual(launcher.returncode, 1, error)
            self.assertTrue((root / "connector-stopped").exists())

    def test_shutdown_interrupts_schema_initialization_before_starting_services(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            launcher = self.start(root, initialize=True)
            launcher.terminate()
            _, error = launcher.communicate(timeout=5)
            self.assertEqual(launcher.returncode, 0, error)
            self.assertTrue((root / "initializer-stopped").exists())
            self.assertFalse((root / "api-gateway.pid").exists())
            self.assertFalse((root / "tokencraft.pid").exists())


if __name__ == "__main__":
    unittest.main()
