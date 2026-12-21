"""Interactive, session-scoped macOS watcher. No persistent app grants.

The Swift sampler reads the frontmost window of a granted app. Every decision about what is stored
is made by the Rust capture session (crates/shogun-core/src/capture/context_session.rs) through the
context_policy adapter. This module only routes messages and performs the write:

    observe -> (write) -> confirm -> memory.ingest -> commit     (baseline moves only here)
                                       \\-> failure -> retry queue -> abort after MAX_ATTEMPTS

A failed write never moves the baseline, and the same change is retried under the same
idempotency key, so the store replays instead of duplicating. Pause, revoke, stop, screen lock and
lost Accessibility permission suspend the session; a write prepared earlier fails `confirm` and is
dropped without being sent.
"""
import json
import os
import re
import subprocess
import sys
import time
from collections import OrderedDict
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MAX_ATTEMPTS = 3
MAX_QUEUE = 16


@contextmanager
def child(command, cwd=ROOT):
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                          cwd=cwd) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.terminate()


def policy_call(proc, data):
    proc.stdin.write(json.dumps(data) + "\n")
    proc.stdin.flush()
    return json.loads(proc.stdout.readline())


class Router:
    """Routes sampler requests to the policy and owns the retry queue. `persist(write)` raises on
    failure and returns on success; `call(data)` talks to the policy adapter."""

    def __init__(self, call, persist, log=print):
        self.call = call
        self.persist = persist
        self.log = log
        self.queue = OrderedDict()  # id -> [write, attempts]
        self.saved = 0

    def _send(self, write):
        if self.call({"op": "confirm", "id": write["id"]}) is not True:
            self.queue.pop(write["id"], None)
            self.call({"op": "abort", "id": write["id"]})
            return False
        try:
            self.persist(write)
        except Exception:  # noqa: BLE001 - any failure keeps the baseline; retried below
            entry = self.queue.setdefault(write["id"], [write, 0])
            entry[1] += 1
            if entry[1] >= MAX_ATTEMPTS or len(self.queue) > MAX_QUEUE:
                self.queue.pop(write["id"], None)
                self.call({"op": "abort", "id": write["id"]})
                self.log("Save failed; the change will be captured again when the window is read.")
            return False
        self.queue.pop(write["id"], None)
        if self.call({"op": "commit", "id": write["id"]}) is not True:
            self.log("Saved, but the local journal could not be updated.")
        self.saved += 1
        self.log("Saved", write["kind"], "from", write["metadata"]["application"])
        return True

    def retry(self, skip=None):
        for write, _ in list(self.queue.values()):
            if write["id"] != skip:
                self._send(write)

    def route(self, request):
        op = request.get("op")
        if op in ("allow", "field"):
            return self.call(request) is True
        if op in ("revoke", "suspend", "resume", "stop"):
            if op in ("revoke", "suspend", "stop"):
                self.queue.clear()  # never send what was read before the stop
            return bool(self.call(request))
        if op == "observe":
            decision = self.call(request) or {}
            is_write = decision.get("decision") == "write"
            # Earlier failed writes first; a re-observed change counts as its own retry.
            self.retry(skip=decision.get("id") if is_write else None)
            return self._send(decision) if is_write else False
        return False


def watch(bundles, project, persist, store):
    pattern = r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,119}"
    if not bundles or not all(re.fullmatch(pattern, value or "") for value in [project, *bundles]):
        raise SystemExit("Specify --project and at least one exact --bundle ID.")
    if sys.platform != "darwin" or not sys.stdin.isatty() or not sys.stdout.isatty():
        raise SystemExit("Use an interactive macOS terminal.")
    if subprocess.run(["swift", str(ROOT / "scripts/selected-context.swift"), "--check"]).returncode:
        raise SystemExit("Accessibility permission required.")
    subprocess.run(["cargo", "build", "--locked", "--profile", "fast", "-p", "shogun-core",
                    "--features", "desktop", "--example", "context_policy"], cwd=ROOT, check=True)
    exe = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "fast/examples/context_policy"
    journal = store / ("journal-" + project + ".json")
    command = [str(exe), "--project", project, "--actor", "agent:mac", "--journal", str(journal)]
    with child(command) as policy:
        call = lambda data: policy_call(policy, data)  # noqa: E731
        for bundle in bundles:
            reply = call({"op": "grant", "bundle": bundle})
            if reply is not True:
                raise SystemExit("Excluded app: " + bundle)
        print("Every 2 seconds, read foreground window text (including drafts and possibly offscreen "
              "text) from:", ", ".join(sorted(set(bundles))))
        print("Changes persist in the local demo store under", project,
              "and are available to every client of this store. Filters can miss sensitive data. "
              "Use synthetic data. Menu: Pause / Revoke / Stop. Ctrl+C stops.")
        if input("Type WATCH to allow this session: ") != "WATCH":
            return
        router = Router(call, persist)
        with child(["swift", "scripts/watch-context.swift", *sorted(set(bundles))]) as sampler:
            try:
                for line in sampler.stdout:
                    reply = router.route(json.loads(line))
                    sampler.stdin.write(json.dumps(reply) + "\n")
                    sampler.stdin.flush()
            finally:
                router.queue.clear()
                call({"op": "stop"})
            if sampler.wait():
                raise SystemExit("Watcher stopped. Check Accessibility access.")


def ingest_arguments(write, project):
    """memory.ingest arguments for one prepared write (provenance in the body and the receipt)."""
    return {
        "source": "context-watch",
        "actor": "agent:mac",
        "thread_key": project,
        "namespace": "world",
        "idempotency_key": write["idempotency_key"],
        "metadata": write["metadata"],
        "events": [{
            "content": write["content"],
            "kind": write["kind"],
            "title": write["title"],
            "ts_ms": write["ts_ms"] if write.get("ts_ms", 0) > 0 else int(time.time() * 1000),
        }],
    }
