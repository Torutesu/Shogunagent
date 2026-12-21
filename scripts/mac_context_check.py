"""One-command Mac check of the context watcher. Synthetic data only; nothing leaves the machine.

    python3 scripts/mac_context_check.py

What it does, in a temporary store that is deleted at the end:
  1. builds `shogun-api` and `shogun-context-watch` (fast profile) and checks the Accessibility
     permission of this terminal without reading any text;
  2. starts the local server and the real watcher, granted only TextEdit;
  3. drives TextEdit with AppleScript: a synthetic brief (June 18), then a correction (June 24),
     then text written while paused and after a revoke, which must never be stored;
  4. reads the store back as a second agent identity and checks what is (and is not) there;
  5. samples the watcher's CPU and memory while it runs.

It opens one new TextEdit document and closes it without saving. macOS asks once to let this
terminal control TextEdit (Automation). Screen lock and removing the Accessibility permission are
not automated; see docs/context-capture.md for those manual checks.
"""
import json
import os
import platform
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import local_context as local  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
API = TARGET / "fast/shogun-api"
WATCH = TARGET / "fast/shogun-context-watch"
APP = "com.apple.TextEdit"
CODENAME = "Codename-" + secrets.token_hex(4)
V1 = "Project Mercury\n担当者 Mira\n提出期限 6月18日\n提出形式 PDF"
V2 = "Project Mercury\n担当者 Mira\n提出期限 6月24日\n提出形式 PDF"
SETTLE = 4.0  # seconds for the watcher to notice a change (2 s refresh, plus AX events)


def build():
    for features, binary in (("daemon-server", "shogun-api"), ("desktop", "shogun-context-watch")):
        subprocess.run(["cargo", "build", "--locked", "--profile", "fast", "-p", "shogun-core",
                        "--features", features, "--bin", binary], cwd=ROOT, check=True)


def textedit(script, *args):
    """Run AppleScript against TextEdit; the text is passed as arguments, never interpolated."""
    subprocess.run(["osascript", "-e", "on run argv", "-e", script, "-e", "end run", *args],
                   check=True, capture_output=True, timeout=30)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Watcher:
    """The real watcher process; collects its JSON status lines (never captured text)."""

    def __init__(self, store, port, project):
        self.lines = []
        self.proc = subprocess.Popen(
            [str(WATCH), "run", "--store", str(store), "--project", project, "--port", str(port),
             "--token-file", str(store / "mac"), "--bundle", APP],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.proc.stdin.write("WATCH\n")
        self.proc.stdin.flush()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.proc.stdout:
            try:
                self.lines.append(json.loads(line))
            except ValueError:
                pass  # the consent text printed before the prompt

    def saved_since(self, index):
        return [o for o in self.lines[index:] if o.get("outcome") == "saved"]

    def mark(self):
        return len(self.lines)


def sample(pid, samples, stop):
    while not stop.is_set():
        out = subprocess.run(["ps", "-o", "%cpu=,rss=", "-p", str(pid)], capture_output=True, text=True)
        parts = out.stdout.split()
        if len(parts) == 2:
            samples.append((float(parts[0]), int(parts[1])))
        stop.wait(2)


def check(results, label, ok):
    print(("PASS " if ok else "FAIL ") + label, flush=True)
    results.append(ok)


def main():
    if platform.system() != "Darwin":
        raise SystemExit("This check needs macOS. On Linux run scripts/context_capture_e2e.py.")
    build()
    if subprocess.run([str(WATCH), "check"], capture_output=True).returncode:
        raise SystemExit("Grant Accessibility to this terminal app in System Settings > Privacy & Security > "
                         "Accessibility, then run again.")
    results = []
    tmp = Path(tempfile.mkdtemp(prefix="shogun-mac-check-"))
    store = tmp / "store"
    store.mkdir(mode=0o700)
    for name in ("db.key", "mac", "codex"):
        path = store / name
        path.write_text(secrets.token_hex(32) + "\n")
        path.chmod(0o600)
    port = free_port()
    tokens = ",".join("check:" + (store / c).read_text().strip() + ":" + c for c in ("mac", "codex"))
    env = dict(os.environ, SHOGUN_API_PORT=str(port), SHOGUN_PRINCIPAL_TOKENS=tokens,
               SHOGUN_DB_KEY_CHECK=(store / "db.key").read_text().strip())
    log = (tmp / "server.log").open("w")
    server = subprocess.Popen([str(API), "--multi", str(store / "principals"), "--key-provider", "env"],
                              env=env, stdout=log, stderr=subprocess.STDOUT)
    watch = None
    stop = threading.Event()
    samples = []
    try:
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
                break
            except OSError:
                time.sleep(0.1)
        project = "MacCheck" + secrets.token_hex(3)
        watch = Watcher(store, port, project)
        threading.Thread(target=sample, args=(watch.proc.pid, samples, stop), daemon=True).start()
        time.sleep(1)

        # Test 1: a granted app is stored with no selection and no save action.
        mark = watch.mark()
        textedit('tell application "TextEdit"\nmake new document with properties {text:item 1 of argv}\n'
                 'activate\nend tell', V1)
        time.sleep(SETTLE)
        check(results, "T1 TextEdit window stored automatically", bool(watch.saved_since(mark)))
        mark = watch.mark()
        time.sleep(SETTLE)
        check(results, "T1 unchanged window not stored again", not watch.saved_since(mark))

        # Test 2: the correction is stored.
        mark = watch.mark()
        textedit('tell application "TextEdit" to set text of document 1 to item 1 of argv', V2)
        time.sleep(SETTLE)
        check(results, "T2 June 24 correction stored", bool(watch.saved_since(mark)))

        # Test 3 (automatable half): paused and revoked text never stored.
        subprocess.run([str(WATCH), "pause", "--store", str(store)], check=True, capture_output=True)
        mark = watch.mark()
        textedit('tell application "TextEdit" to set text of document 1 to item 1 of argv', V2 + "\n" + CODENAME + " paused")
        time.sleep(SETTLE)
        check(results, "T3 nothing stored while paused", not watch.saved_since(mark))
        # Put the stored text back and revoke before resuming, so the paused text is never on
        # screen while capture runs.
        textedit('tell application "TextEdit" to set text of document 1 to item 1 of argv', V2)
        subprocess.run([str(WATCH), "revoke", "--store", str(store), "--bundle", APP], check=True, capture_output=True)
        time.sleep(1)
        subprocess.run([str(WATCH), "resume", "--store", str(store)], check=True, capture_output=True)
        mark = watch.mark()
        textedit('tell application "TextEdit" to set text of document 1 to item 1 of argv', V2 + "\n" + CODENAME + " revoked")
        time.sleep(SETTLE)
        check(results, "T3 nothing stored after revoke", not watch.saved_since(mark))
        subprocess.run([str(WATCH), "stop", "--store", str(store)], check=True, capture_output=True)
        watch.proc.wait(timeout=15)
        check(results, "stop command ends the watcher", watch.proc.returncode == 0)

        # Read back as another agent identity.
        reader = local.bridge.Bridge(f"http://127.0.0.1:{port}/mcp", store / "codex")
        found = json.dumps(local.call(reader, "memory.search", query="Mercury", limit=50), ensure_ascii=False)
        found += json.dumps(local.call(reader, "memory.search", query=CODENAME, limit=50), ensure_ascii=False)
        check(results, "reader (second agent) sees the June 24 correction", "6月24日" in found)
        check(results, "reader sees provenance", "[provenance kind=" in found and "ax://" in found)
        check(results, "reader never sees paused or revoked text", CODENAME not in found)
        log.flush()
        check(results, "server log holds no captured text", CODENAME not in (tmp / "server.log").read_text()
              and "Mira" not in (tmp / "server.log").read_text())
    finally:
        stop.set()
        if watch and watch.proc.poll() is None:
            watch.proc.terminate()
        server.terminate()
        server.wait(timeout=10)
        log.close()
        try:
            textedit('tell application "TextEdit" to close document 1 saving no')
        except (subprocess.SubprocessError, OSError):
            pass
        shutil.rmtree(tmp, ignore_errors=True)

    outcomes = {}
    for line in (watch.lines if watch else []):
        outcomes[line.get("outcome")] = outcomes.get(line.get("outcome"), 0) + 1
    print("watcher outcomes:", json.dumps(outcomes, sort_keys=True))
    if samples:
        cpu = [s[0] for s in samples]
        rss = [s[1] for s in samples]
        print(f"watcher resources over {len(samples)} samples (~{2 * len(samples)} s): "
              f"CPU avg {sum(cpu) / len(cpu):.1f}% max {max(cpu):.1f}%, RSS max {max(rss) / 1024:.1f} MiB")
    print(f"{sum(results)}/{len(results)} checks passed. Manual: screen lock and removing Accessibility.")
    return 0 if results and all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
