import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch, MagicMock
import local_context as local


class ContextTest(unittest.TestCase):
    def test_restart_private_keys(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory) / "store"
            local.initialize(folder)
            keys = {p.name: p.read_bytes() for p in folder.iterdir()}
            self.assertEqual(len(set(keys.values())), 4)
            local.initialize(folder)
            self.assertEqual(keys, {p.name: p.read_bytes() for p in folder.iterdir()})
            (folder / "mac").chmod(0o644)
            with self.assertRaises(SystemExit):
                local.initialize(folder)

    def test_missing_revision(self):
        with patch.object(local, "save"), patch.object(local, "call", return_value={}):
            with self.assertRaises(SystemExit):
                local.verify(None, None)

    def test_auth_failure(self):
        conn = MagicMock()
        conn.request.return_value = {"error": {"message": "HTTP 401"}}
        with self.assertRaisesRegex(SystemExit, "Token rejected"):
            local.call(conn, "profile.whoami")

    def test_capture_cancel(self):
        with patch.object(local, "call") as call, patch("sys.stdin.isatty", return_value=True), \
                patch("sys.stdout.isatty", return_value=True), patch("time.sleep"), \
                patch("subprocess.check_output", return_value=b"fixture"), patch("builtins.input", return_value="no"):
            with self.assertRaisesRegex(SystemExit, "Cancelled"):
                local.capture(None, "local.fixture", "test")
            call.assert_called_once_with(None, "profile.whoami")

    def test_read_only_config(self):
        conn = local.bridge.Bridge("http://127.0.0.1:7478/mcp", "demo")
        config = local.codex_override(local.bridge.configuration("codex", conn), True)
        self.assertIn("memory.get_events", config)
        self.assertNotIn("memory.ingest", config)
