# Run the server by hand

`shogun start` does all of this for you ([README](../README.md)). Use these steps to see the parts, or to call the API without the CLI.

## Save and recall a source

[Two-client setup and optional macOS selection preview](local-context.md)

This local example uses **synthetic text, no model calls and no hosted account**. It proves authenticated storage and retrieval. It does not automatically extract the rich people/project/commitment state shown in the website illustrations.

Prerequisites: Git, Rust stable, a native C/C++ toolchain, Python 3 and curl. Linux builds also need `clang` and `pkg-config`; macOS needs its command-line developer tools. Allow several GB of disk space for compilation. Node/pnpm are not needed for this Rust/REST example.

### 1. Build the server

```sh
git clone https://github.com/Torutesu/Shogunagent.git
cd Shogunagent
cargo build --release --locked -p shogun-core \
  --features daemon-server --bin shogun-api --bin shogun-mcp
```

If `CARGO_TARGET_DIR` is set, use its `release` directory instead of `./target/release` below. With a verified Linux archive, you can use its extracted `shogun-api` executable instead; keep a checkout for the documentation and client bridge.

### 2. Create private evaluation keys

Run once from the repository root. This refuses an existing `.shogun-demo` directory and never replaces existing keys. The directory is excluded from Git.

```sh
(
  set -eu
  umask 077
  mkdir .shogun-demo
  python3 - <<'PY'
import os, secrets
for name, size in [('db.key', 32), ('api.token', 24)]:
    fd = os.open('.shogun-demo/' + name,
                 os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'w') as out:
        out.write(secrets.token_hex(size) + '\n')
PY
)
```

Keep both files private. The database key is needed to reopen the encrypted store; replacing it does not reset or unlock an existing store. Do not paste keys or tokens into client configuration, chat, logs or Git.

### 3. Start the local server

```sh
(
  set -eu
  export SHOGUN_DB_KEY_DEMO="$(cat .shogun-demo/db.key)"
  export SHOGUN_PRINCIPAL_TOKENS="demo:$(cat .shogun-demo/api.token):website-demo"
  export SHOGUN_API_PORT=7464
  ./target/release/shogun-api \
    --multi "$PWD/.shogun-demo/principals" --key-provider env
)
```

Leave this terminal running. The API listens on `127.0.0.1:7464`; it is not a graphical dashboard. Multi-principal mode provisions the encrypted `demo` store on first authenticated access. The environment key provider is for evaluation; production key providers and networking are covered in the [deployment guide](../deploy/README.md).

### 4. Save a detail, then recall it

In a **second terminal**, enter the same repository directory and run:

```sh
(
  set -eu
  SHOGUN_DEMO_TOKEN="$(cat .shogun-demo/api.token)"
  curl --fail-with-body --silent --show-error \
    http://127.0.0.1:7464/v1/memory/ingest \
    -H "Authorization: Bearer $SHOGUN_DEMO_TOKEN" \
    -H 'Content-Type: application/json' \
    --data '{"source":"website-demo","actor":"agent:website-demo","thread_key":"kestrel-demo","idempotency_key":"kestrel-demo-v1","events":[{"content":"The Kestrel demo codeword is violet."}]}'
  printf '\n'
  curl --fail-with-body --silent --show-error \
    http://127.0.0.1:7464/v1/memory/recall \
    -H "Authorization: Bearer $SHOGUN_DEMO_TOKEN" \
    -H 'Content-Type: application/json' \
    --data '{"query":"Kestrel","budget_tokens":1000}'
  printf '\n'
)
```

**Success:** ingestion reports one inserted event, and recall's source evidence contains “The Kestrel demo codeword is violet.” Repeating the same ingestion returns a replay without inserting another event. Empty typed-state `items` at this stage are expected: searchable source history and reviewed state are different outputs.

Stop the server with Ctrl+C. Restart with step 3 and the same key files to keep using the stored data; do not repeat key initialization.

| If you see… | Check… |
|---|---|
| Connection refused | The server is running in the first terminal and the port matches |
| Port already in use | Stop the conflicting process or choose another `SHOGUN_API_PORT` and update the URLs |
| HTTP 401 | Use the private token file that configured this server |
| `.shogun-demo` already exists | Reuse it with its original keys, or choose a separate evaluation directory throughout |
| Sources appear but no people/projects | Configure processing; do not treat a successful ingest as completed extraction |

