#!/usr/bin/env python3
"""The real Codex and Claude Code clients against the local server, with a scripted model.

Each client is installed by you, runs in a throwaway HOME with made-up data, and talks to a model
stand-in on 127.0.0.1 that asks for one `memory.recall` and then answers. So nothing leaves the
machine and nothing is billed. Shows that the client connects, offers the tools to its model, runs
one, and hands the result back; it says nothing about a real model's answers.

    npm install --prefix /tmp/clients @openai/codex @anthropic-ai/claude-code
    PATH=/tmp/clients/node_modules/.bin:$PATH python3 scripts/real_clients_e2e.py

A client that is not on PATH is reported as skipped. Uses SHOGUN_BIN and SHOGUN_API_BIN, else the
debug build.
"""
import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
SHOGUN = Path(os.environ.get("SHOGUN_BIN", TARGET / "debug/shogun"))
API = Path(os.environ.get("SHOGUN_API_BIN", TARGET / "debug/shogun-api"))
FACT = "The Kestrel deadline is June 24."
ASK = json.dumps({"query": "Kestrel deadline"})


def sse(events):
    return "".join(f"event: {name}\ndata: {json.dumps({'type': name, **data})}\n\n" for name, data in events).encode()


def anthropic(body):
    """One Messages API turn: find the tool if it is deferred, call it, then answer."""
    names, said = [t.get("name", "") for t in body.get("tools", [])], json.dumps(body.get("messages", []))
    if "call_recall" in said:
        block, delta, stop = {"type": "text", "text": ""}, {"type": "text_delta", "text": "Kestrel ships June 24."}, "end_turn"
    else:
        tool, ask, call = "mcp__shogunagent__memory_recall", ASK, "call_recall"
        if tool not in names and "ToolSearch" in names and "call_search" not in said:
            tool, ask, call = "ToolSearch", json.dumps({"query": f"select:{tool}"}), "call_search"
        block = {"type": "tool_use", "id": call, "name": tool, "input": {}}
        delta, stop = {"type": "input_json_delta", "partial_json": ask}, "tool_use"
    message = {"id": "msg_1", "type": "message", "role": "assistant", "model": "stand-in", "content": [],
               "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 1, "output_tokens": 1}}
    return sse([("message_start", {"message": message}), ("content_block_start", {"index": 0, "content_block": block}),
                ("content_block_delta", {"index": 0, "delta": delta}), ("content_block_stop", {"index": 0}),
                ("message_delta", {"delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 1}}),
                ("message_stop", {})])


def openai(body):
    """One Responses API turn: call the tool if it is offered, then answer."""
    offered = [(None, t.get("name", "")) if t.get("type") != "namespace" else (t["name"], inner["name"])
               for t in body.get("tools", []) for inner in (t.get("tools") or [{}])]
    recall = next(((space, name) for space, name in offered if name.endswith("memory_recall")), None)
    if recall and "call_recall" not in json.dumps(body.get("input", [])):
        item = {"type": "function_call", "id": "fc_1", "call_id": "call_recall", "name": recall[1], "arguments": ASK}
        item.update({"namespace": recall[0]} if recall[0] else {})
    else:
        item = {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "output_text", "text": "Kestrel ships June 24."}]}
    usage = {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2, "input_tokens_details": None, "output_tokens_details": None}
    return sse([("response.created", {"response": {"id": "r1"}}), ("response.output_item.done", {"output_index": 0, "item": item}),
                ("response.completed", {"response": {"id": "r1", "output": [], "usage": usage}})])


class Model:
    """The stand-in: answers with `turn` and keeps every request body."""

    def __init__(self, turn):
        seen = self.seen = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                self.send_error(404)

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
                count = "count_tokens" in self.path
                if not count:
                    seen.append(body)
                self.send_response(200)
                self.send_header("content-type", "application/json" if count else "text/event-stream")
                self.end_headers()
                self.wfile.write(b'{"input_tokens": 1}' if count else turn(body))

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()


def run(client, home, model):
    env = {"HOME": str(home), "PATH": os.environ["PATH"], "SHOGUN_API_BIN": str(API), "NO_PROXY": "127.0.0.1",
           "CODEX_HOME": str(home / ".codex"), "STANDIN_KEY": "not-a-key", "ANTHROPIC_API_KEY": "sk-ant-not-a-key",
           "ANTHROPIC_BASE_URL": model.url, "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "IS_SANDBOX": "1"}
    work = home / "work"
    work.mkdir()
    do = lambda *argv: subprocess.run(argv, env=env, cwd=work, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=180)
    if client == "codex":
        (home / ".codex").mkdir()
        (home / ".codex/config.toml").write_text(
            'model = "stand-in"\nmodel_provider = "standin"\n[model_providers.standin]\nname = "standin"\n'
            f'base_url = "{model.url}/v1"\nenv_key = "STANDIN_KEY"\nwire_api = "responses"\n')
        # A person trusts the hooks once in the client; nothing here can answer that prompt.
        ask = ["codex", "exec", "--dangerously-bypass-hook-trust", "--skip-git-repo-check", "--sandbox", "read-only"]
    else:
        ask = ["claude", "--allowedTools", "mcp__shogunagent__*", "-p"]
    try:
        connected = do(SHOGUN, "connect", client, "--auto")
        yield "connect", connected.returncode == 0, connected.stderr
        store = home / ".shogunagent"
        event = {"source": "notes", "actor": "cli", "idempotency_key": "fact", "events": [{"content": FACT}]}
        urllib.request.build_opener(urllib.request.ProxyHandler({})).open(urllib.request.Request(
            f"http://127.0.0.1:{(store / 'port').read_text().strip()}/v1/memory/ingest", json.dumps(event).encode(),
            {"Authorization": f"Bearer {(store / 'cli.token').read_text().strip()}", "Content-Type": "application/json"})).read()
        answered = do(*ask, "Draft the Kestrel status mail")
        yield "the client finished its turn", answered.returncode == 0, answered.stderr[-600:]
        first, last = json.dumps(model.seen[:1]), json.dumps(model.seen[-1:])
        yield "its model is told when to use the store", "Check it before work" in first, first[:300]
        yield "its model is offered memory.recall", "memory_recall" in first, ""
        yield "the recall ran and its evidence reached the model", "call_recall" in last and "event_id" in last and FACT in last, last[-600:]
        yield "--auto put the fact in front of the model before any call", FACT in first, ""
        saved = json.loads(do(SHOGUN, "recall", "Kestrel ships").stdout)["result"]["evidence"]
        yield "--auto saved the client's answer", any("Kestrel ships June 24" in e["excerpt"] for e in saved), str(saved)[:600]
    finally:
        do(SHOGUN, "stop")


def main():
    failed = ran = 0
    for client, command, turn in (("codex", "codex", openai), ("claude-code", "claude", anthropic)):
        if not shutil.which(command):
            print(f"SKIP {client}: `{command}` is not on PATH")
            continue
        ran += 1
        version = subprocess.run([command, "--version"], capture_output=True, text=True, stdin=subprocess.DEVNULL).stdout.strip()
        print(f"{client} ({version})")
        with tempfile.TemporaryDirectory(prefix="shogun-clients-") as home:
            for what, ok, detail in run(client, Path(home), Model(turn)):
                print(("PASS " if ok else "FAIL ") + what + ("" if ok else f"\n     {detail}"))
                failed += not ok
    return 1 if failed or not ran else 0


if __name__ == "__main__":
    sys.exit(main())
