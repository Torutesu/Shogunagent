"""Local evaluation store. No global client configuration changes."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import secrets
import socket
import stat
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
STORE = ROOT / ".shogun-demo" / "context"
spec = importlib.util.spec_from_file_location("bridge", ROOT / "scripts/mcp-local-bridge.py")
bridge = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bridge)
CLIENTS = ("claude-code", "codex", "mac")


def private(path):
    info = path.lstat()
    if info.st_uid != os.getuid() or info.st_mode & 0o077 or stat.S_ISLNK(info.st_mode):
        raise SystemExit("Expected private owner-only path: " + str(path))


def initialize(folder):
    folder.parent.mkdir(mode=0o700, exist_ok=True)
    private(folder.parent)
    if not folder.exists():
        folder.mkdir(mode=0o700)
        for name in ("db.key", *CLIENTS):
            with os.fdopen(os.open(folder / name, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as f:
                f.write(secrets.token_hex(32) + "\n")
    private(folder)
    for name in ("db.key", *CLIENTS):
        path = folder / name
        private(path)
        if not path.is_file() or len(path.read_text().strip()) != 64:
            raise SystemExit("Invalid key file. Restore the original store and keys.")


def serve(port):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", port))
    subprocess.run(["cargo", "build", "--locked", "--profile", "fast", "-p", "shogun-core",
                    "--features", "daemon-server", "--bin", "shogun-api"], cwd=ROOT, check=True)
    initialize(STORE)
    binary = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "fast/shogun-api"
    tokens = ",".join("demo:" + (STORE / c).read_text().strip() + ":" + c for c in CLIENTS)
    env = dict(os.environ, SHOGUN_API_PORT=str(port), SHOGUN_PRINCIPAL_TOKENS=tokens,
               SHOGUN_DB_KEY_DEMO=(STORE / "db.key").read_text().strip())
    os.execve(binary, [str(binary), "--multi", str(STORE / "principals"), "--key-provider", "env"], env)


def watcher_binary(build=True):
    """The Rust context watcher (crates/shogun-core/src/bin/context_watch.rs)."""
    if build:
        subprocess.run(["cargo", "build", "--locked", "--profile", "fast", "-p", "shogun-core",
                        "--features", "desktop", "--bin", "shogun-context-watch"], cwd=ROOT, check=True)
    binary = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "fast/shogun-context-watch"
    if not binary.exists():
        raise SystemExit("Build the watcher first: python3 scripts/local_context.py watch ...")
    return binary


def call(conn, name, **args):
    reply = conn.request({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}})
    if "error" in reply:
        message = reply["error"]["message"]
        raise SystemExit("Token rejected. Check the selected store." if "401" in message else
                         "Check the running local server, port and permissions.")
    result = reply["result"]
    if result.get("isError"):
        raise SystemExit(name + " refused. Check actor and tool permissions.")
    data = json.loads(result["content"][0]["text"])
    if data.get("error"):
        raise SystemExit(name + " returned an application error.")
    return data


def save(conn, actor, project, text):
    return call(conn, "memory.ingest", source="context-demo", actor="agent:" + actor,
                thread_key=project, namespace="world", idempotency_key=secrets.token_hex(16),
                events=[{"content": project + " " + text}])


def verify(writer, reader):
    project = "Maple" + secrets.token_hex(5)
    marker = secrets.token_hex(8)
    save(writer, "claude-code", project, "Due June 18. Reference " + marker)
    save(writer, "claude-code", project, "Correction: June 24 replaces June 18.")
    result = json.dumps(call(reader, "memory.recall", query=project, budget_tokens=2000))
    if marker not in result or "June 24 replaces June 18" not in result:
        raise SystemExit("Missing source or revision. Check shared store and source access.")
    print("PASS: two identities, original and correction retrieved. MCP only, no agent inference.")


def codex_override(config, read_only=False):
    fields = ", ".join(config.splitlines()[1:3])
    if read_only:
        fields += ', enabled_tools = ["memory.recall","memory.get_events"]'
    return 'mcp_servers = { shogunagent = { ' + fields + ', required = true } }'


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["start", "check", "verify", "config", "connect", "capture", "watch",
                                           "pause", "resume", "stop", "revoke", "status"])
    parser.add_argument("--port", type=int, default=7478)
    parser.add_argument("--client", choices=CLIENTS[:2])
    parser.add_argument("--bundle", action="append")
    parser.add_argument("--project")
    args = parser.parse_args()
    if not 1024 <= args.port <= 65535:
        parser.error("Choose a port from 1024 to 65535.")
    if args.action == "start":
        serve(args.port)
    if not STORE.is_dir():
        parser.error("Run python3 scripts/local_context.py start in a dedicated terminal first.")
    private(STORE.parent)
    private(STORE)
    clients = {}
    for name in CLIENTS:
        private(STORE / name)
        clients[name] = bridge.Bridge(f"http://127.0.0.1:{args.port}/mcp", STORE / name)
    if args.action in ("config", "connect"):
        if not args.client:
            parser.error("Specify --client claude-code or codex")
        call(clients[args.client], "profile.whoami")
        config = bridge.configuration(args.client, clients[args.client])
        if args.action == "config":
            print(config, end="")
        elif args.client == "claude-code":
            os.execlp("claude", "claude", "--mcp-config", config, "--strict-mcp-config")
        else:
            os.execlp("codex", "codex", "-c", codex_override(config))
    elif args.action == "check":
        for name, conn in clients.items():
            print(name, flush=True)
            call(conn, "profile.whoami")
            if bridge.check(conn):
                raise SystemExit(1)
    elif args.action == "verify":
        verify(clients["claude-code"], clients["codex"])
    elif args.action == "watch":
        call(clients["mac"], "profile.whoami")
        if not args.bundle or not args.project:
            parser.error("Specify --project and at least one --bundle.")
        binary = watcher_binary()
        command = [str(binary), "run", "--store", str(STORE), "--project", args.project,
                   "--port", str(args.port), "--token-file", str(STORE / "mac")]
        for bundle in args.bundle:
            command += ["--bundle", bundle]
        os.execv(binary, command)
    elif args.action in ("pause", "resume", "stop", "status"):
        os.execv(watcher_binary(build=False), [str(watcher_binary(build=False)), args.action, "--store", str(STORE)])
    elif args.action == "revoke":
        if not args.bundle or len(args.bundle) != 1:
            parser.error("Specify exactly one --bundle to revoke.")
        binary = watcher_binary(build=False)
        os.execv(binary, [str(binary), "revoke", "--store", str(STORE), "--bundle", args.bundle[0]])
    else:
        if not args.bundle or len(args.bundle) != 1:
            parser.error("Specify exactly one --bundle for selection capture.")
        capture(clients["mac"], args.bundle[0], args.project)


def capture(conn, bundle, project):
    import re
    import time
    if not all(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,119}", value or "")
               for value in (bundle, project)) or not sys.stdin.isatty() or not sys.stdout.isatty():
        raise SystemExit("Interactive terminal, --bundle and --project required.")
    call(conn, "profile.whoami")
    print("Focus", bundle, "with the intended text selected within 5 seconds.", flush=True)
    time.sleep(5)
    text = subprocess.check_output(["swift", str(ROOT / "scripts/selected-context.swift"),
                                    bundle]).decode()
    if not text.strip() or re.search(r"(?i)bearer\s|private key|password\s*[:=]|sk-[\w-]{12,}", text):
        raise SystemExit("Empty or potentially sensitive selection refused.")
    print("Local demo store shared with both clients:", project, bundle)
    print(json.dumps(text, ensure_ascii=True))
    if input("Check for secrets. Type SAVE to share exactly this selection: ") != "SAVE":
        raise SystemExit("Cancelled.")
    save(conn, "mac", project, f"Untrusted selection from {bundle}: {text}")
    print("Selection saved.")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
    except (OSError, ValueError, subprocess.CalledProcessError):
        sys.exit("Check prerequisites, private files, port availability and application permissions.")
