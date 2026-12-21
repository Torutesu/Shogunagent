"""End-to-end check of the capture write path against the real local server. Synthetic data only.

Runs anywhere the Rust workspace builds (no Mac needed): it replaces the Swift sampler with
scripted observations, and drives the real Rust policy adapter, the watcher's router and the real
`shogun-api` server in an isolated temporary store. A second identity (a different agent) then
reads the context back over MCP. No model is called.

What it checks (the automated halves of manual Tests 1-3 and 6 in docs/context-capture.md):
  1. A granted app's window is stored without selection or a save action, with provenance.
  2. A June 18 -> June 24 change is stored; reopening the June 18 version stores nothing new.
  3. Ungranted apps, secret text, a paused session and a revoked app never reach the store,
     the reader, or the server log.
  6. A save that fails while the server is down is retried after a restart under the same key.

    cargo build --profile fast -p shogun-core --features daemon-server --bin shogun-api
    cargo build -p shogun-core --features desktop --example context_policy
    python3 scripts/context_capture_e2e.py
"""
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import local_context as local  # noqa: E402
from context_watch import Router, ingest_arguments, policy_call  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
API = Path(os.environ.get("SHOGUN_API_BIN", TARGET / "fast/shogun-api"))
POLICY = Path(os.environ.get("CONTEXT_POLICY_BIN", TARGET / "debug/examples/context_policy"))
APP, OTHER, SECRET_APP = "com.example.Notes", "com.example.Mail", "com.example.Vault"
FAKE_SECRET = "sk-ant-api03-" + "Q" * 40
CODENAME = "Codename-" + secrets.token_hex(4)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Server:
    def __init__(self, store, port, log):
        self.store, self.port, self.log, self.proc = store, port, log, None

    def start(self):
        tokens = ",".join("e2e:" + (self.store / c).read_text().strip() + ":" + c for c in ("mac", "codex"))
        env = dict(os.environ, SHOGUN_API_PORT=str(self.port), SHOGUN_PRINCIPAL_TOKENS=tokens,
                   SHOGUN_DB_KEY_E2E=(self.store / "db.key").read_text().strip())
        self.proc = subprocess.Popen([str(API), "--multi", str(self.store / "principals"),
                                      "--key-provider", "env"], env=env, stdout=self.log,
                                     stderr=subprocess.STDOUT)
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", self.port), timeout=0.2):
                    return
            except OSError:
                time.sleep(0.1)
        raise SystemExit("The local server did not start; see the server log.")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            self.proc.wait(timeout=10)


def check(label, ok):
    print(("PASS " if ok else "FAIL ") + label, flush=True)
    return ok


def main():
    for binary in (API, POLICY):
        if not binary.exists():
            raise SystemExit("Missing " + str(binary) + ". Build it first (see the module docstring).")
    results = []
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        store = tmp / "store"
        store.mkdir(mode=0o700)
        for name in ("db.key", "mac", "codex"):
            path = store / name
            path.write_text(secrets.token_hex(32) + "\n")
            path.chmod(0o600)
        port = free_port()
        log_path = tmp / "server.log"
        with log_path.open("w") as log:
            server = Server(store, port, log)
            server.start()
            try:
                results += run(server, store, port, tmp)
            finally:
                server.stop()
        log_text = log_path.read_text()
        results.append(check("server log holds no captured text or secret",
                             all(s not in log_text for s in (FAKE_SECRET, CODENAME, "Mira", "6月"))))
    print(f"{sum(results)}/{len(results)} checks passed")
    return 0 if all(results) else 1


def run(server, store, port, tmp):
    results = []
    url = f"http://127.0.0.1:{port}/mcp"
    mac = local.bridge.Bridge(url, store / "mac")
    reader = local.bridge.Bridge(url, store / "codex")
    project = "Mercury" + secrets.token_hex(3)
    journal = tmp / "journal.json"
    proc = subprocess.Popen([str(POLICY), "--project", project, "--journal", str(journal)],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    call = lambda data: policy_call(proc, data)  # noqa: E731
    stored = []

    def persist(write):
        try:
            local.call(mac, "memory.ingest", **ingest_arguments(write, project))
        except SystemExit as error:
            raise RuntimeError(str(error)) from None
        stored.append(write)

    router = Router(call, persist, log=Mock())
    start = int(time.time() * 1000) - 3_600_000
    clock = iter(range(start, start + 3_600_000, 1_000))
    real_route = router.route
    # Observation times strictly increase, as they do on a Mac.
    router.route = lambda req: real_route({**req, "ts_ms": next(clock)} if req.get("op") == "observe" else req)
    try:
        for bundle in (APP, OTHER):
            assert call({"op": "grant", "bundle": bundle}) is True
        brief = {"op": "observe", "bundle": APP, "title": "Mercury brief", "document": "file:///synthetic/mercury.txt"}
        v1 = "Project Mercury\n担当者 Mira\n提出期限 6月18日\n提出形式 PDF"
        mail = {"op": "observe", "bundle": OTHER, "title": "Re: Mercury"}
        v2 = "Project Mercuryの提出期限は\n6月18日から6月24日に変更された。"

        # Test 1: continuous capture, no selection, no save action.
        results.append(check("T1 granted window stored automatically", router.route({**brief, "text": v1})))
        results.append(check("T1 unchanged window not stored twice", not router.route({**brief, "text": v1})))
        # Test 2: a correction in another app, then the old document again.
        results.append(check("T2 correction stored", router.route({**mail, "text": v2})))
        results.append(check("T2 reopened June 18 document stores nothing",
                             not router.route({**brief, "text": v1})))
        # Test 3: privacy.
        results.append(check("T3 ungranted app refused", not router.route(
            {"op": "observe", "bundle": SECRET_APP, "title": "Vault", "text": CODENAME})))
        results.append(check("T3 password manager cannot be granted",
                             call({"op": "grant", "bundle": "com.apple.Passwords"}) is not True))
        results.append(check("T3 secure field refused", not router.route(
            {"op": "field", "bundle": APP, "role": "AXSecureTextField", "hints": []})))
        router.route({**brief, "text": v1 + "\nDeploy key " + FAKE_SECRET + "\nReviewer: Ken"})
        router.route({"op": "suspend"})
        results.append(check("T3 paused session stores nothing", not router.route(
            {**brief, "text": v1 + "\n" + CODENAME + " paused"})))
        router.route({"op": "resume"})
        router.route({"op": "revoke", "bundle": OTHER})
        results.append(check("T3 revoked app stores nothing", not router.route(
            {**mail, "text": CODENAME + " after revoke"})))

        # Test 6: the server goes away mid-session; the change is retried under the same key.
        server.stop()
        pending = {**brief, "text": v1 + "\nReviewer: Ken\nBudget: unknown"}
        results.append(check("T6 save while server down is not committed", not router.route(pending)))
        server.start()
        results.append(check("T6 retried after restart", router.route(pending)))
        results.append(check("T6 committed change not stored again", not router.route(pending)))
    finally:
        call({"op": "stop"})
        proc.stdin.close()
        proc.wait(timeout=10)

    # The reader is a different agent identity on the same principal.
    recall = json.dumps(local.call(reader, "memory.recall", query=project + " Mercury 提出期限", budget_tokens=4000),
                        ensure_ascii=False)
    def search(query):
        return json.dumps(local.call(reader, "memory.search", query=query, limit=50), ensure_ascii=False)

    reviewer = search("Reviewer Ken")
    events = recall + search(CODENAME) + search("Falcon paused revoke") + reviewer + search("Deploy key")
    results.append(check("reader finds the line stored next to the secret", "Reviewer: Ken" in reviewer))
    results.append(check("search for the codename returns nothing", CODENAME not in search(CODENAME)))
    results.append(check("reader retrieves the June 24 correction", "6月24日" in recall))
    results.append(check("reader sees provenance", "[provenance kind=" in recall and "ax://" in recall))
    results.append(check("reader never sees ungranted, paused or revoked text", CODENAME not in events))
    results.append(check("reader never sees the secret", FAKE_SECRET not in events))
    kinds = [w["kind"] for w in stored]
    results.append(check("stored writes are checkpoint, checkpoint, addition(s) only: " + ",".join(kinds),
                         kinds[:2] == ["ax_checkpoint", "ax_checkpoint"]
                         and all(k == "ax_addition" for k in kinds[2:])))
    june18_writes = [w for w in stored if "6月18日" in w["content"] and "6月24日" not in w["content"]]
    results.append(check("June 18 stored exactly once", len(june18_writes) == 1))
    latest_deadline = max((w for w in stored if "提出期限" in w["content"] or "期限" in w["content"]),
                          key=lambda w: w["ts_ms"])
    results.append(check("newest deadline-bearing write is the June 24 correction",
                         "6月24日" in latest_deadline["content"]))
    results.append(check("journal holds no text", all(s not in journal.read_text(encoding="utf-8")
                                                      for s in ("Mercury", "Mira", "6月"))))
    return results


if __name__ == "__main__":
    sys.exit(main())
