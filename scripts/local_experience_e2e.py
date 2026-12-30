"""End-to-end check of the first minutes with ShogunAgent: demo, start, connect, mcp, hook.

Drives the real `shogun` and `shogun-api` in a temporary HOME with synthetic text. Clients are
stand-ins that record how they were called; no model, no network, no real client settings.

    cargo build -p shogun-cli --bin shogun
    cargo build --profile fast -p shogun-core --features daemon-server --bin shogun-api
    python3 scripts/local_experience_e2e.py
"""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
SHOGUN = Path(os.environ.get("SHOGUN_BIN", TARGET / "debug/shogun"))
API = Path(os.environ.get("SHOGUN_API_BIN", TARGET / "fast/shogun-api"))
SECRET = "sk-ant-api03-" + "A1b2C3d4" * 6
results = []


def check(label, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + label + ("" if ok else f" ({detail})"))
    results.append(bool(ok))


class Home:
    def __init__(self, tmp):
        self.home = Path(tmp) / "home"
        self.project = self.home / "work/kestrel-app"
        self.project.mkdir(parents=True)
        self.store = self.home / ".shogunagent"
        fake = self.home / "bin"
        fake.mkdir()
        for name in ("claude", "codex"):
            path = fake / name
            path.write_text('#!/bin/sh\nprintf "%s\\n" "$0 $*" >> "$HOME/clients.log"\n')
            path.chmod(0o755)
        self.env = {"HOME": str(self.home), "PATH": f"{fake}:/usr/bin:/bin", "SHOGUN_API_BIN": str(API),
                    "TMPDIR": tmp}

    def run(self, *args, stdin="", **env):
        return subprocess.run([str(SHOGUN), *args], input=stdin, capture_output=True, text=True,
                              timeout=60, env=dict(self.env, **env))

    def hook(self, event, session, client="claude-code", **fields):
        body = {"session_id": session, "cwd": str(self.project), "hook_event_name": event, **fields}
        done = self.run("hook", client, stdin=json.dumps(body))
        assert done.returncode == 0, done.stderr
        return done.stdout

    def ask(self, session, prompt):
        return self.hook("UserPromptSubmit", session, prompt=prompt)

    def pid(self):
        return int((self.store / "pid").read_text())


def main():
    for binary in (SHOGUN, API):
        if not binary.exists():
            raise SystemExit(f"Missing {binary}. Build it first (see the module docstring).")
    with tempfile.TemporaryDirectory() as tmp:
        home = Home(tmp)
        try:
            demo(home, tmp)
            clients(home)
            access(home)
            forgetting(home)
            automatic(home)
            lifecycle(home, tmp)
        finally:
            home.run("stop")
    print(f"{sum(results)}/{len(results)} checks passed")
    return 0 if all(results) else 1


def demo(home, tmp):
    done = home.run("demo")
    check("demo answers with the changed deadline and its source",
          done.returncode == 0 and "ShogunAgent answers    June 24" in done.stdout
          and "moved from June 18 to June 24" in done.stdout, done.stdout + done.stderr)
    check("demo leaves no store and no server", not list(Path(tmp).glob("shogun-demo-*")) and not home.store.exists())


def clients(home):
    lines = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize",
         "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    script = "".join(json.dumps(line) + "\n" for line in lines)
    racing = [subprocess.Popen([str(SHOGUN), "mcp", "--client", "codex"], env=home.env, stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE, text=True) for _ in range(6)]
    for process in racing:
        process.stdin.write(script)
        process.stdin.close()
    replies = [[json.loads(line) for line in process.stdout] for process in racing]
    for process in racing:
        process.wait(30)
    check("six clients starting at once share one server and all get answers",
          all([r.get("id") for r in one] == [1, 2] and "result" in one[1] for one in replies), replies)
    names = {tool["name"] for tool in replies[0][1]["result"]["tools"]}
    check("the bridge lists the core tools and only them",
          {"memory.recall", "memory.ingest", "state.commitments.list", "handoff.create"} <= names and len(names) < 30, names)
    # What Codex 0.180 sends first. It drops the server when the reply lacks a field of this version.
    first = {"jsonrpc": "2.0", "id": 0, "method": "server/discover",
             "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}}
    done = subprocess.run([str(SHOGUN), "mcp", "--client", "codex"], env=home.env, input=json.dumps(first) + "\n",
                          capture_output=True, text=True, timeout=30)
    found = json.loads(done.stdout)["result"]
    check("a client that starts with server/discover gets the specified reply",
          "2026-07-28" in found.get("supportedVersions", []) and found.get("resultType") == "complete", found)

    done = home.run("ingest", json.dumps({"source": "cli", "actor": "agent:cli", "idempotency_key": "one",
                                          "events": [{"content": "The Osprey deadline is May 3."}]}))
    check("plain commands use the local store", done.returncode == 0, done.stderr)
    os.kill(home.pid(), signal.SIGKILL)
    time.sleep(0.2)
    found = home.run("recall", "Osprey deadline")
    check("after a crash the next command starts the server and the data is there", "May 3" in found.stdout, found.stderr)
    modes = {p.name: oct(p.stat().st_mode & 0o777) for p in home.store.iterdir() if p.is_file()}
    check("keys, tokens and logs are owner-only", set(modes.values()) == {"0o600"}, modes)

    home.run("connect", "claude-code")
    home.run("connect", "codex")
    log = (home.home / "clients.log").read_text()
    token = (home.store / "codex.token").read_text().strip()
    check("connect uses the clients' own commands and passes no token",
          "claude mcp add --scope user shogunagent -- " in log and "codex mcp add shogunagent -- " in log and token not in log, log)
    config = home.home / ".cursor/mcp.json"
    config.parent.mkdir()
    before = {"mcpServers": {"other": {"command": "x"}}}
    config.write_text(json.dumps(before))
    home.run("connect", "cursor")
    check("connect keeps the user's other servers", set(json.loads(config.read_text())["mcpServers"]) == {"other", "shogunagent"})
    home.run("disconnect", "cursor")
    check("disconnect puts the settings back", json.loads(config.read_text()) == before)

    fresh = dict(home.env, SHOGUN_HOME=str(home.home / "fresh"))
    first = subprocess.run([str(SHOGUN), "access", "cursor", "own"], env=fresh, capture_output=True, text=True, timeout=60)
    subprocess.run([str(SHOGUN), "stop"], env=fresh, capture_output=True, timeout=60)
    check("a limit can be set before anything is saved", "cursor          reads only what it saved" in first.stdout,
          first.stdout + first.stderr)


def access(home):
    def ask(client, tool, arguments):
        call = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}
        return home.run("mcp", "--client", client, stdin=json.dumps(call) + "\n").stdout

    def save(client, text):
        return ask(client, "memory.ingest", {"source": "t", "actor": client, "idempotency_key": text, "events": [{"content": text}]})

    save("codex", "The Heron budget is 40 units.")
    save("claude-code", "The Heron reviewer is Tamsin.")
    save("cursor", "The Heron slides are drafted.")
    heron = {"query": "Heron"}
    check("a connected client reads everything by default", "Tamsin" in ask("cursor", "memory.recall", heron))
    done = home.run("access", "cursor", "codex")
    check("access shows what each client reads", "cursor          reads what it saved, and what codex saved" in done.stdout
          and "codex           reads everything" in done.stdout, done.stdout + done.stderr)
    limited = ask("cursor", "memory.recall", heron)
    check("a limited client reads the named writer and itself only",
          "40 units" in limited and "drafted" in limited and "Tamsin" not in limited, limited)
    check("tools that mix writers are refused", "source_not_allowed" in ask("cursor", "state.commitments.list", {}))
    home.run("access", "cursor", "own")
    home.run("stop")
    own = ask("cursor", "memory.search", heron)
    check("the limit survives a restart", "drafted" in own and "40 units" not in own and "Tamsin" not in own, own)
    check("other clients are not affected", "Tamsin" in ask("codex", "memory.recall", heron))
    home.run("access", "cursor", "all")
    check("lifting it restores everything", "Tamsin" in ask("cursor", "memory.recall", heron))
    wrong = home.run("access", "cursor", "codx")
    check("a typo changes nothing and says so", wrong.returncode == 2 and "unknown client" in wrong.stderr, wrong.stderr)


def forgetting(home):
    home.run("ingest", json.dumps({"source": "cli", "actor": "agent:cli", "idempotency_key": "f1",
                                   "events": [{"content": "The Plover password hint is\u001b[2J marimba."}]}))
    now = home.run("status")
    check("status says it runs and what is stored", now.returncode == 0 and "running at http://127.0.0.1:" in now.stdout
          and "newest" in now.stdout, now.stdout + now.stderr)
    key, aside = home.store / "db.key", home.store / "aside"
    key.rename(aside)
    lost = home.run("status")
    aside.rename(key)
    check("a store whose key is gone is not taken for no store", lost.returncode == 1 and "db.key is missing" in lost.stderr,
          lost.stdout + lost.stderr)
    listed = home.run("records", "--by", "cli")
    line = next((line for line in listed.stdout.splitlines() if "Plover" in line), "")
    check("records shows what is stored, and its text cannot drive the terminal",
          "cli: The Plover" in line and "\x1b" not in listed.stdout, listed.stdout + listed.stderr)
    record = line.split()[0] if line else "0"
    asked = home.run("forget", record)
    check("forget shows the record and removes nothing without a yes",
          asked.returncode == 1 and "Plover" in asked.stdout and "Add --yes to remove 1 record" in asked.stderr
          and "marimba" in home.run("recall", "Plover").stdout, asked.stdout + asked.stderr)
    done = home.run("forget", record, "--yes")
    check("forget removes it from every answer", done.returncode == 0 and "Removed 1 record" in done.stdout
          and "marimba" not in home.run("recall", "Plover").stdout and "marimba" not in home.run("search", "marimba").stdout
          and "Osprey" in home.run("recall", "Osprey deadline").stdout, done.stdout + done.stderr)
    long_ago = int((time.time() - 100 * 86400) * 1000)
    home.run("ingest", json.dumps({"source": "cli", "actor": "agent:cli", "idempotency_key": "f2", "events": [
        {"content": "The Lapwing budget was teak.", "ts_ms": long_ago}, {"content": "The Lapwing budget is cedar."}]}))
    aged = home.run("forget", "--older-than", "90d", "--yes")
    left = home.run("records", "--by", "cli").stdout
    check("forget --older-than removes the old and keeps the new", "Removed 1 record" in aged.stdout and "teak" not in left
          and "cedar" in left, aged.stdout + aged.stderr + left)
    typo = home.run("forget", "--bye", "codex", "--yes")
    check("forget refuses what it does not understand", typo.returncode == 2 and "--bye" in typo.stderr, typo.stderr)


def automatic(home):
    settings = home.home / ".claude/settings.json"
    done = home.run("connect", "claude-code", "--auto")
    check("--auto says what is saved and what is sent on", "saved to your local encrypted store" in done.stdout
          and "sent to your model provider" in done.stdout, done.stdout + done.stderr)
    check("--auto installs both hooks", set(json.loads(settings.read_text())["hooks"]) == {"UserPromptSubmit", "Stop"})

    first = home.ask("s1", "The Kestrel deadline moved from June 18 to June 24. Update the plan.")
    check("nothing is added when the store knows nothing about it", first == "", first)
    home.hook("Stop", "s1", last_assistant_message="Updated plan.md. Mira reviews Kestrel. The budget is still open. Key " + SECRET)
    again = home.ask("s1", "Who reviews Kestrel and what about the budget?")
    check("a session is not told what it said itself", "Updated plan.md" not in again, again)

    resumed = home.ask("s2", "continue")
    check("a new session starts from the last answer in the folder", "Updated plan.md. Mira reviews Kestrel" in resumed, resumed)
    drafted = home.ask("s3", "Draft the Kestrel status mail with the deadline")
    check("a new session gets the changed deadline with its source",
          "Kestrel deadline is June 24" in drafted and "replacing June 18" in drafted, drafted)
    check("a secret in an answer never comes back", SECRET not in resumed + drafted)
    unrelated = home.ask("s3", "fix the css of the login button")
    check("an unrelated prompt gets nothing", unrelated == "", unrelated)
    check("a slash command is not saved", home.ask("s3", "/clear Kestrel deadline") == "")

    codex = json.loads(home.run("recall", "Kestrel review").stdout)["result"]["evidence"]
    check("another client reads what Claude Code did", any("Mira reviews Kestrel" in e["excerpt"] for e in codex), codex)
    clear = [str(p) for p in home.store.rglob("*") if p.is_file() and b"Kestrel" in p.read_bytes()]
    check("no text is stored in clear", not clear, clear)

    done = home.run("connect", "codex", "--auto")
    check("Codex --auto installs its hooks and says they must be trusted",
          set(json.loads((home.home / ".codex/hooks.json").read_text())["hooks"]) == {"UserPromptSubmit", "Stop"}
          and "trust the 2 new hooks" in done.stdout, done.stdout + done.stderr)
    handed = home.hook("UserPromptSubmit", "c1", client="codex", prompt="continue")
    check("a new Codex session starts from Claude Code's last answer in the folder", "Mira reviews Kestrel" in handed, handed)
    home.hook("Stop", "c1", client="codex", last_assistant_message="Budget for Kestrel approved by Mira.")
    back = home.ask("s5", "continue")
    check("and Claude Code from what Codex answered", "Budget for Kestrel approved" in back, back)
    home.run("access", "codex", "own")
    limited = home.hook("UserPromptSubmit", "c2", client="codex", prompt="Who reviews Kestrel and what about the plan?")
    check("a read limit holds for Codex's hooks", "Updated plan.md" not in limited and "June 24" not in limited, limited)
    home.run("access", "codex", "all")
    home.run("disconnect", "codex")
    check("disconnect removes Codex's hooks", (home.home / ".codex/hooks.json").read_text() == "{}\n")

    bad = home.run("hook", "claude-code", stdin="garbage")
    down = home.run("hook", "claude-code", stdin=json.dumps({"session_id": "x", "cwd": "/", "hook_event_name": "UserPromptSubmit",
                                                             "prompt": "Kestrel"}), SHOGUN_HOME="/proc/none")
    check("a failing hook stays silent and never blocks the prompt",
          (bad.returncode, bad.stdout, down.returncode, down.stdout) == (0, "", 0, ""), (bad, down))
    home.run("disconnect", "claude-code")
    check("disconnect removes the hooks", settings.read_text() == "{}\n")


def lifecycle(home, tmp):
    """Updates, interrupted starts and slow servers."""
    home.run("stop")
    folder = Path(tmp) / "installed"
    folder.mkdir()
    shogun, api = folder / "shogun", folder / "shogun-api"

    def install():
        for source, target in ((SHOGUN, shogun), (API, api)):
            shutil.copy(source, folder / "new")
            (folder / "new").replace(target)

    env = {k: v for k, v in home.env.items() if k != "SHOGUN_API_BIN"}
    install()
    call = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": {"name": "memory.search", "arguments": {"query": "Osprey"}}}) + "\n"
    with subprocess.Popen([str(shogun), "mcp", "--client", "codex"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True) as bridge:
        def ask():
            bridge.stdin.write(call)
            bridge.stdin.flush()
            return bridge.stdout.readline()
        first, old = ask(), home.pid()
        install()
        second, new = ask(), home.pid()
        third = ask()
        check("an update replaces the running server under an open client",
              all("May 3" in reply for reply in (first, second, third)) and old != new and home.pid() == new, (second, old, new))
        bridge.stdin.close()
    home.run("stop")

    # A launcher killed while the server starts.
    slow = Path(tmp) / "slow-api"
    slow.write_text(f'#!/bin/sh\nsleep 1\nexec "{API}" "$@"\n')
    slow.chmod(0o755)
    launcher = subprocess.Popen([str(SHOGUN), "start"], env=dict(home.env, SHOGUN_API_BIN=str(slow)), stdout=subprocess.DEVNULL)
    time.sleep(0.5)
    launcher.kill()
    launcher.wait()
    began = time.time()
    found = home.run("recall", "Osprey", SHOGUN_API_BIN=str(slow))
    check("an interrupted start does not lock the next client out",
          "May 3" in found.stdout and time.time() - began < 8, (time.time() - began, found.stderr))

    # A server that stops answering.
    os.kill(home.pid(), signal.SIGSTOP)
    began = time.time()
    home.ask("s9", "Osprey deadline")
    waited = time.time() - began
    os.kill(home.pid(), signal.SIGCONT)
    check("a stuck server holds a prompt up for 4 seconds at most", waited < 4, waited)

    decide = home.run("approvals", "decide", "1", "approve")
    check("an operator command says how to run it", decide.returncode == 1 and "SHOGUN_ADMIN_TOKEN=" in decide.stderr, decide.stderr)
    decide = home.run("approvals", "decide", "1", "approve", SHOGUN_ADMIN_TOKEN=(home.store / "admin.token").read_text().strip())
    check("and the operator's token is accepted", "unauthorized" not in decide.stdout + decide.stderr, decide.stdout + decide.stderr)

    (home.home / "bin/claude").unlink()
    alone = home.run("connect", "claude-code", "--auto")
    hooks = json.loads((home.home / ".claude/settings.json").read_text()).get("hooks", {})
    check("--auto works without the claude command and says what is missing",
          len(hooks) == 2 and alone.returncode == 1 and "tools are not connected" in alone.stderr, alone.stderr)


if __name__ == "__main__":
    sys.exit(main())
