"""install.sh against a fake release server on loopback."""
import functools
import hashlib
import http.server
import io
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile
import threading
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "install.sh"
MACHINE = {"amd64": "x86_64", "arm64": "aarch64"}.get(platform.machine(), platform.machine())
TARGET = MACHINE + ("-apple-darwin" if platform.system() == "Darwin" else "-unknown-linux-gnu")
GOOD = "#!/bin/sh\necho '    demo                      See it work'\n"


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_HEAD(self):
        if self.path == "/latest":
            self.send_response(302)
            self.send_header("Location", "/tag/v9.1.0")
            self.end_headers()
        elif self.path == "/tag/v9.1.0":
            self.send_response(200)
            self.end_headers()
        else:
            super().do_HEAD()

    def log_message(self, *args):
        pass


class Install(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), functools.partial(Handler, directory=str(self.root / "www")))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.bin = self.root / "bin"

    def release(self, shogun=GOOD, checksum=None, target=TARGET):
        name = f"shogunagent-v9.1.0-{target}"
        folder = self.root / "www/download/v9.1.0"
        folder.mkdir(parents=True)
        raw = io.BytesIO()
        with tarfile.open(fileobj=raw, mode="w:gz") as tar:
            for command, text in (("shogun", shogun), ("shogun-api", "api"), ("README.md", "x")):
                info = tarfile.TarInfo(f"{name}/{command}")
                info.size, info.mode = len(text), 0o755
                tar.addfile(info, io.BytesIO(text.encode()))
        (folder / f"{name}.tar.gz").write_bytes(raw.getvalue())
        digest = checksum or hashlib.sha256(raw.getvalue()).hexdigest()
        (folder / f"{name}.tar.gz.sha256").write_text(f"{digest}  {name}.tar.gz\n")

    def install(self, **env):
        return subprocess.run(["sh", str(SCRIPT)], capture_output=True, text=True, timeout=30, env={
            "PATH": os.environ["PATH"], "HOME": str(self.root), "SHOGUN_INSTALL_DIR": str(self.bin),
            "SHOGUN_RELEASES_URL": f"http://127.0.0.1:{self.server.server_port}", "NO_PROXY": "127.0.0.1", **env})

    def refused(self, done, why):
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(why, done.stderr)
        self.assertFalse(self.bin.exists(), "nothing installed")

    def test_installs_the_latest_release(self):
        self.release()
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(sorted(p.name for p in self.bin.iterdir()), ["shogun", "shogun-api"])
        self.assertIn("Installed shogun v9.1.0", done.stdout)

    def test_refuses_a_wrong_checksum(self):
        self.release(checksum="0" * 64)
        self.refused(self.install(), "does not match its checksum")

    def test_refuses_a_platform_without_a_build(self):
        self.release(target="sparc-sun-solaris")
        self.refused(self.install(), "no build for " + TARGET)

    def test_refuses_a_build_that_does_not_start(self):
        self.release(shogun="#!/bin/sh\nexit 1\n")
        self.refused(self.install(), "does not start on this system")

    def test_refuses_an_odd_version(self):
        self.refused(self.install(SHOGUN_VERSION="v1/../../x"), "unexpected release name")


if __name__ == "__main__":
    unittest.main()
