"""Watcher routing tests. The end-to-end cases drive the real Rust policy adapter when it is built:

    cargo build -p shogun-core --features desktop --example context_policy
    CONTEXT_POLICY_BIN=target/debug/examples/context_policy python3 -m unittest scripts/test_context_watch.py
"""
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock

from context_watch import Router, ingest_arguments, policy_call

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("CONTEXT_POLICY_BIN",
                          ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "debug/examples/context_policy"))
MERCURY = "Project Mercury\n担当者 Mira\n提出期限 6月18日\n提出形式 PDF"
MERCURY_NEW = "Project Mercury\n担当者 Mira\n提出期限 6月24日\n提出形式 PDF"


class FakePolicy:
    def __init__(self):
        self.calls = []
        self.confirm = True

    def __call__(self, data):
        self.calls.append(data)
        op = data["op"]
        if op == "observe":
            return {"decision": "write", "id": "ctx_1", "idempotency_key": "ctx_1", "kind": "ax_checkpoint",
                    "title": "t", "content": "c", "ts_ms": 1, "metadata": {"application": "a"}}
        if op == "confirm":
            return self.confirm
        return True

    def ops(self):
        return [c["op"] for c in self.calls]


class RouterUnitTest(unittest.TestCase):
    def test_commit_only_after_successful_persist(self):
        policy, persist = FakePolicy(), Mock()
        self.assertTrue(Router(policy, persist, log=Mock()).route({"op": "observe"}))
        self.assertEqual(policy.ops(), ["observe", "confirm", "commit"])

    def test_failed_persist_never_commits_and_aborts_after_retries(self):
        policy, persist = FakePolicy(), Mock(side_effect=RuntimeError("offline"))
        router = Router(policy, persist, log=Mock())
        for _ in range(3):
            self.assertFalse(router.route({"op": "observe"}))
        self.assertNotIn("commit", policy.ops())
        self.assertIn("abort", policy.ops())
        self.assertEqual(router.queue, {})

    def test_refused_confirm_is_never_sent(self):
        policy, persist = FakePolicy(), Mock()
        policy.confirm = False
        self.assertFalse(Router(policy, persist, log=Mock()).route({"op": "observe"}))
        persist.assert_not_called()

    def test_suspend_clears_retry_queue(self):
        policy, persist = FakePolicy(), Mock(side_effect=RuntimeError("offline"))
        router = Router(policy, persist, log=Mock())
        router.route({"op": "observe"})
        self.assertEqual(len(router.queue), 1)
        router.route({"op": "suspend"})
        self.assertEqual(router.queue, {})

    def test_ingest_arguments_carry_provenance(self):
        write = {"idempotency_key": "ctx_1", "metadata": {"source_ref": "ax://a/b#c"}, "content": "x",
                 "kind": "ax_addition", "title": "Doc", "ts_ms": 42}
        args = ingest_arguments(write, "Mercury")
        self.assertEqual(args["idempotency_key"], "ctx_1")
        self.assertEqual(args["events"][0]["ts_ms"], 42)
        self.assertEqual(args["metadata"]["source_ref"], "ax://a/b#c")
        self.assertEqual(args["actor"], "agent:mac")


@unittest.skipUnless(BIN.exists(), "context_policy example not built")
class RealPolicyTest(unittest.TestCase):
    def start(self, journal):
        proc = subprocess.Popen([str(BIN), "--project", "Mercury", "--journal", str(journal)],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.addCleanup(proc.kill)
        call = lambda data: policy_call(proc, data)  # noqa: E731
        self.assertTrue(call({"op": "grant", "bundle": "com.example.Notes"}))
        return call

    def test_mercury_update_and_stale_reopen(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / "journal.json"
            call = self.start(journal)
            stored = []
            router = Router(call, stored.append, log=Mock())
            obs = {"op": "observe", "bundle": "com.example.Notes", "title": "Mercury brief"}
            self.assertTrue(router.route({**obs, "text": MERCURY}))
            self.assertFalse(router.route({**obs, "text": MERCURY}))  # unchanged
            self.assertTrue(router.route({**obs, "text": MERCURY_NEW}))
            self.assertFalse(router.route({**obs, "text": MERCURY}))  # old version reopened
            self.assertEqual(len(stored), 2)
            self.assertIn("6月18日", stored[0]["content"])
            self.assertIn("6月24日", stored[1]["content"])
            self.assertEqual(stored[1]["metadata"]["base_revision"], stored[0]["metadata"]["revision"])
            raw = journal.read_text()
            self.assertNotIn("Mercury", raw)
            self.assertNotIn("Mira", raw)

            # Restart: the unchanged latest view is not stored again.
            call2 = self.start(journal)
            router2 = Router(call2, stored.append, log=Mock())
            self.assertFalse(router2.route({**obs, "text": MERCURY_NEW}))
            self.assertEqual(len(stored), 2)

    def test_failed_save_is_retried_with_the_same_key(self):
        with tempfile.TemporaryDirectory() as tmp:
            call = self.start(Path(tmp) / "journal.json")
            keys = []

            def flaky(write):
                keys.append(write["idempotency_key"])
                if len(keys) == 1:
                    raise RuntimeError("server restarting")

            router = Router(call, flaky, log=Mock())
            obs = {"op": "observe", "bundle": "com.example.Notes", "title": "Mercury", "text": MERCURY}
            self.assertFalse(router.route(obs))
            self.assertTrue(router.route(obs) or len(keys) >= 2)
            self.assertEqual(len(set(keys)), 1)
            self.assertFalse(router.route(obs))  # committed now: unchanged

    def test_privacy_gates(self):
        with tempfile.TemporaryDirectory() as tmp:
            call = self.start(Path(tmp) / "journal.json")
            persist = Mock()
            router = Router(call, persist, log=Mock())
            secret = {"op": "observe", "bundle": "com.example.Vault", "title": "x", "text": "Codename Falcon"}
            self.assertFalse(router.route(secret))  # not granted
            self.assertNotEqual(call({"op": "grant", "bundle": "com.apple.Passwords"}), True)
            self.assertFalse(router.route({"op": "field", "role": "AXSecureTextField", "hints": []}))
            obs = {"op": "observe", "bundle": "com.example.Notes", "title": "Doc", "text": "Falcon draft"}
            router.route({"op": "suspend"})
            self.assertFalse(router.route(obs))
            router.route({"op": "resume"})
            router.route({"op": "revoke", "bundle": "com.example.Notes"})
            self.assertFalse(router.route(obs))
            persist.assert_not_called()
            status = call({"op": "status"})
            self.assertEqual(status["granted"], [])


if __name__ == "__main__":
    unittest.main()
