"""Interactive, session-scoped macOS watcher. No persistent app grants."""
import json
import os
import re
import subprocess
import sys
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


@contextmanager
def child(command):
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                          cwd=ROOT) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.terminate()


def policy_call(proc, data):
    proc.stdin.write(json.dumps(data) + "\n")
    proc.stdin.flush()
    return json.loads(proc.stdout.readline())


def route(request, allowed, policy, persist):
    bundle = request.get("bundle")
    if bundle not in allowed:
        return False
    op = request["op"]
    if op == "forget":
        allowed.remove(bundle)
    result = policy_call(policy, request)
    if op != "snapshot" or not result:
        return bool(result)
    persist(f"Untrusted AX {result['kind']} from {bundle}:\n{result['text']}")
    print("Saved change from", bundle, flush=True)
    return True


def watch(bundles, project, persist):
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
    allowed = set(bundles)
    with child([exe]) as policy:
        for bundle in allowed:
            if not policy_call(policy, {"op": "allow", "bundle": bundle}):
                raise SystemExit("Excluded app: " + bundle)
        print("Every 2 seconds, read foreground window text (including drafts and possibly offscreen "
              "text) from:", ", ".join(sorted(allowed)))
        print("Changes persist in the local demo store under", project,
              "and are available to both clients. Filters can miss sensitive data. "
              "Use synthetic data. Menu: Pause / Revoke / Stop. Ctrl+C stops.")
        if input("Type WATCH to allow this session: ") != "WATCH":
            return
        with child(["swift", "scripts/watch-context.swift", *sorted(allowed)]) as sampler:
            for line in sampler.stdout:
                reply = route(json.loads(line), allowed, policy, persist)
                sampler.stdin.write(json.dumps(reply) + "\n")
                sampler.stdin.flush()
            if sampler.wait():
                raise SystemExit("Watcher stopped. Check Accessibility access.")
