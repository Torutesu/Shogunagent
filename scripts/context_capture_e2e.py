"""End-to-end check of the Rust context watcher against the real local server. Synthetic data only.

Runs anywhere the Rust workspace builds (no Mac needed). `shogun-context-watch run --replay` reads
scripted screens on stdin in place of the macOS Accessibility sampler; everything after the read is
the production path: the Rust capture session, the control file, the retry queue and the loopback
`capture.ingest` sink. A second identity (a different agent) then reads the context back over MCP.
No model is called.

What it checks (the automated halves of manual Tests 1-3 and 6 in docs/context-capture.md):
  1. A granted app's window is stored without selection or a save action, with provenance.
  2. A June 18 -> June 24 change is stored; reopening the June 18 version stores nothing new.
  3. Ungranted apps, secret text and fields, a paused or locked session, a revoked app and a lost
     Accessibility permission never reach the store, the reader, or the server log.
  6. A save that fails while the server is down is retried after the restart and not duplicated.
  Also: a second watcher on the same store is refused (it cannot reset a running one's controls),
  the user's exclusions file applies to a running watcher, and `capture.set_paused` or
  `capture_exclusions.set` sent by another agent stop the watcher's writes at the store.

    cargo build --profile fast -p shogun-core --features daemon-server --bin shogun-api
    cargo build -p shogun-core --features desktop --bin shogun-context-watch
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

sys.path.insert(0, str(Path(__file__).resolve().parent))
import local_context as local  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
API = Path(os.environ.get("SHOGUN_API_BIN", TARGET / "fast/shogun-api"))
WATCH = Path(os.environ.get("CONTEXT_WATCH_BIN", TARGET / "debug/shogun-context-watch"))
APP, OTHER, VAULT = "com.example.Notes", "com.example.Mail", "com.example.Vault"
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


class Watch:
    """The Rust watcher in replay mode: one screen in, one outcome line out."""

    def __init__(self, store, port, project):
        self.store = store
        self.proc = subprocess.Popen(
            [str(WATCH), "run", "--replay", "--store", str(store), "--project", project, "--port", str(port),
             "--token-file", str(store / "mac"), "--bundle", APP, "--bundle", OTHER],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.clock = int(time.time() * 1000) - 3_600_000

    def screen(self, **screen):
        self.clock += 1_000
        screen.setdefault("ts_ms", self.clock)
        self.proc.stdin.write(json.dumps(screen, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()
        return json.loads(self.proc.stdout.readline())

    def control(self, *args):
        subprocess.run([str(WATCH), *args, "--store", str(self.store)], check=True, capture_output=True)

    def close(self):
        self.proc.stdin.close()
        self.proc.wait(timeout=10)


def check(label, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + label + (f" ({detail})" if detail and not ok else ""), flush=True)
    return ok


def main():
    for binary in (API, WATCH):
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
                results += run(server, store, port)
            finally:
                server.stop()
        leaked = [p for p in store.glob("*.json") if any(s in p.read_text(encoding="utf-8")
                                                          for s in ("Mercury", "Mira", "6月", CODENAME))]
        results.append(check("journal and control files hold no text", not leaked, str(leaked)))
        log_text = log_path.read_text()
        results.append(check("server log holds no captured text or secret",
                             all(s not in log_text for s in (FAKE_SECRET, CODENAME, "Mira", "6月"))))
    print(f"{sum(results)}/{len(results)} checks passed")
    return 0 if all(results) else 1


def run(server, store, port):
    results = []
    project = "Mercury" + secrets.token_hex(3)
    watch = Watch(store, port, project)
    brief = {"bundle": APP, "title": "Mercury brief", "document": "file:///synthetic/mercury.txt"}
    v1 = "Project Mercury\n担当者 Mira\n提出期限 6月18日\n提出形式 PDF"
    mail = {"bundle": OTHER, "title": "Re: Mercury"}
    v2 = "Project Mercuryの提出期限は\n6月18日から6月24日に変更された。"
    saved = lambda o: o["outcome"] == "saved"  # noqa: E731
    try:
        # Test 1: continuous capture, no selection, no save action.
        o = watch.screen(**brief, text=v1)
        results.append(check("T1 granted window stored automatically", saved(o) and o["kind"] == "checkpoint", o))
        o = watch.screen(**brief, text=v1)
        results.append(check("T1 unchanged window not stored twice", o["outcome"] == "unchanged", o))
        # Test 2: a correction in another app, then the old document again.
        o = watch.screen(**mail, text=v2)
        results.append(check("T2 correction stored", saved(o), o))
        o = watch.screen(**brief, text=v1)
        results.append(check("T2 reopened June 18 document stores nothing", o["outcome"] in ("unchanged", "revisit"), o))
        o = watch.screen(bundle="com.example.Copy", title="Mercury (old copy)", text=v1)
        results.append(check("T2 ungranted copy of the old text refused", o["outcome"] == "skipped", o))
        # Test 3: privacy.
        o = watch.screen(bundle=VAULT, title="Vault", text=CODENAME)
        results.append(check("T3 ungranted app refused", o == {"outcome": "skipped", "reason": "not_granted", "saved": 2}, o))
        o = watch.screen(**brief, text=v1 + "\nDeploy key " + FAKE_SECRET + "\nReviewer: Ken")
        results.append(check("T3 secret line stored redacted", saved(o) and o["kind"] == "addition", o))
        o = watch.screen(**brief, text=v1 + "\n" + CODENAME + " locked", locked=True)
        results.append(check("T3 locked screen stores nothing", o["outcome"] == "skipped", o))
        watch.control("pause")
        o = watch.screen(**brief, text=v1 + "\n" + CODENAME + " paused")
        results.append(check("T3 paused session stores nothing", o["outcome"] == "skipped", o))
        watch.control("resume")
        watch.control("revoke", "--bundle", OTHER)
        o = watch.screen(**mail, text=CODENAME + " after revoke")
        results.append(check("T3 revoked app stores nothing", o == {"outcome": "skipped", "reason": "not_granted", "saved": 3}, o))
        second = subprocess.run(
            [str(WATCH), "run", "--replay", "--store", str(store), "--project", project, "--port", str(port),
             "--token-file", str(store / "mac"), "--bundle", APP],
            input="", capture_output=True, text=True, timeout=30)
        results.append(check("T3 a second watcher on the store is refused",
                             second.returncode != 0 and "Another watcher" in second.stderr, second.stderr))

        # Test 6: the server goes away mid-session; the change is retried under the same key.
        server.stop()
        pending = dict(brief, text=v1 + "\nReviewer: Ken\nBudget: unknown")
        o = watch.screen(**pending)
        results.append(check("T6 save while server down is not committed", o["outcome"] == "save_failed", o))
        server.start()
        o = watch.screen(**pending)
        results.append(check("T6 retried after restart", saved(o) and o["kind"] == "addition", o))
        o = watch.screen(**pending)
        results.append(check("T6 committed change not stored again", o["outcome"] == "unchanged", o))
        # The store's own controls, set over MCP by another agent: the watcher's gates still pass.
        agent = local.bridge.Bridge(f"http://127.0.0.1:{port}/mcp", store / "codex")
        local.call(agent, "capture_exclusions.set", apps=[APP], websites=[])
        o = watch.screen(**brief, text=v1 + "\n" + CODENAME + " excluded at the store")
        results.append(check("T3 app excluded over MCP is refused at the store", o["outcome"] == "refused", o))
        (store / "principals" / "e2e" / "exclusions.json").unlink()
        resume_at = int(time.time() * 1000) + 3_600_000
        local.call(agent, "capture.set_paused", paused=True, resume_at_ms=resume_at)
        o = watch.screen(**brief, text=v1 + "\n" + CODENAME + " paused at the store")
        results.append(check("T3 pause over MCP refuses the watcher at the store",
                             o["outcome"] == "refused" and o["saved"] == 4, o))
        (store / "exclusions.json").write_text(json.dumps({"apps": [APP], "websites": []}))
        o = watch.screen(**brief, text=v1 + "\n" + CODENAME + " excluded")
        results.append(check("T3 app excluded by the user while running stores nothing",
                             o == {"outcome": "skipped", "reason": "excluded", "saved": 4}, o))
        o = watch.screen(**brief, text=v1 + "\n" + CODENAME + " untrusted", trusted=False)
        results.append(check("T3 lost Accessibility permission stops the watcher", o["outcome"] == "stopped", o))
        results.append(check("exactly four writes stored", o["saved"] == 4, o))
    finally:
        watch.close()

    # The reader is a different agent identity on the same principal.
    reader = local.bridge.Bridge(f"http://127.0.0.1:{port}/mcp", store / "codex")

    def search(query):
        return json.dumps(local.call(reader, "memory.search", query=query, limit=50), ensure_ascii=False)

    recall = json.dumps(local.call(reader, "memory.recall", query="Project Mercury 提出期限", budget_tokens=4000),
                        ensure_ascii=False)
    reviewer = search("Reviewer Ken")
    everything = recall + reviewer + search(CODENAME) + search("Deploy key") + search("Mercury")
    results.append(check("reader retrieves the June 24 correction", "6月24日" in recall))
    results.append(check("reader sees provenance", "[provenance kind=" in everything and "ax://" in everything))
    results.append(check("reader finds the line stored next to the secret", "Reviewer: Ken" in reviewer))
    results.append(check("reader never sees ungranted, locked, paused, revoked or untrusted text",
                         CODENAME not in everything))
    results.append(check("reader never sees the secret", FAKE_SECRET not in everything))
    results += supersession(reader)
    return results


def supersession(reader):
    """Which deadline and format stand, over documents the store has never seen before."""
    results = []

    def say(key, text):
        local.call(reader, "memory.ingest", events=[{"content": text, "title": key}], source="synthetic",
                   actor="agent:synthetic", thread_key=key, namespace="world", idempotency_key="supersession-" + key)

    def recall(query):
        return local.call(reader, "memory.recall", query=query, budget_tokens=4000)["result"]

    def standing(query, attribute):
        found = [r for r in recall(query)["revisions"] if r["attribute"] == attribute]
        if len(found) != 1:
            return None
        r = found[0]
        return (r["status"], r["current"] and r["current"]["value"], {s["value"] for s in r["superseded"]},
                {s["value"] for s in r["conflicting"]})

    old_copy = "Project Mercury\n古い提案メモ\n提出期限: 6月18日"
    say("old-copy", old_copy)
    results.append(check("T5 old document first seen after the correction does not win",
                         standing("Project Mercury 提出期限", "deadline") == ("changed", "6月24日", {"6月18日"}, set()),
                         standing("Project Mercury 提出期限", "deadline")))
    outdated = [e for e in recall("Project Mercury 提出期限")["evidence"] if old_copy in e["excerpt"]]
    results.append(check("T5 the old document is marked outdated in the evidence",
                         len(outdated) == 1 and [o["current"] for o in outdated[0]["outdated"]] == ["6月24日"], outdated))
    say("format", "Mercuryの提出形式がPDFからPowerPointに変更されました。")
    results.append(check("T5 changed format replaces the old one",
                         standing("Mercury 提出形式", "format") == ("changed", "PowerPoint", {"PDF"}, set()),
                         standing("Mercury 提出形式", "format")))
    say("proposal", "Mercuryの提出期限を6月24日から7月1日に変更したいです。")
    results.append(check("T5 a proposed change changes nothing",
                         standing("Project Mercury 提出期限", "deadline") == ("changed", "6月24日", {"6月18日"}, set())))
    say("venus-a", "The Venus deadline is June 18.")
    say("venus-b", "The Venus deadline is June 30.")
    results.append(check("T5 unexplained disagreement is a conflict, not a guess",
                         standing("Venus deadline", "deadline") == ("conflicting", None, set(), {"June 18", "June 30"}),
                         standing("Venus deadline", "deadline")))
    say("back", "The Mercury deadline moved from June 24 back to June 18.")
    results.append(check("T5 a real change back is followed",
                         standing("Project Mercury 提出期限", "deadline") == ("changed", "June 18", {"June 24"}, set()),
                         standing("Project Mercury 提出期限", "deadline")))
    return results


if __name__ == "__main__":
    sys.exit(main())
