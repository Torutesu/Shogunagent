# ShogunAgent

**Your agents share one memory of your work, and know when it is out of date.**

Tell Claude Code that the deadline moved. Tomorrow, ask Codex. It can answer, and show you the sentence that changed it.

![shogun demo: the newest document says June 18, ShogunAgent answers June 24 and quotes the mail that changed it](docs/diagrams/demo.svg)

Taking the newest document gets this wrong, because someone opened the old brief again on Wednesday. ShogunAgent keeps what each source said, sees that Tuesday's mail *changed* it, and answers with the source.

- **One store for every agent.** Claude Code, Codex, Cursor and Claude Desktop read and write the same encrypted file on your machine.
- **Says where it got it.** Every answer has the event and the quote. When sources disagree and nothing explains why, it says so instead of guessing.
- **Cannot act behind your back.** Sending, posting and paying wait for your approval, whichever agent asks.
- **Local.** No account, no telemetry, and no model call unless you set one up. Apache-2.0.

## Try it

```sh
curl -fsSL https://raw.githubusercontent.com/Torutesu/Shogunagent/main/install.sh | sh
shogun demo
```

macOS and Linux (glibc 2.35 or later), arm64 and x86_64. The script checks the download's SHA-256 and puts `shogun` and `shogun-api` in `~/.local/bin`; if that folder is not on your `PATH`, it prints the full command to use. The demo uses synthetic text in a throwaway store, takes about a second and deletes it.

<a id="build-from-source"></a>

<details><summary>Build from source</summary>

```sh
git clone https://github.com/Torutesu/Shogunagent.git && cd Shogunagent
cargo build --release --locked -p shogun-core -p shogun-cli \
  --features shogun-core/daemon-server --bin shogun-api --bin shogun
./target/release/shogun demo
```

The build needs Rust, a C/C++ toolchain and a few GB of disk (on Linux also `clang` and `pkg-config`).

</details>

## Connect your agents

```sh
shogun connect claude-code --auto
shogun connect codex --auto
```

`connect` starts your local server, creates your store in `~/.shogunagent` and adds ShogunAgent to the client. Also: `cursor`, `claude-desktop`. `shogun disconnect <client>` undoes it. To update, run the install script again: your store is kept, and the running server is replaced the next time a client uses it.

| | What happens |
|---|---|
| `connect <client>` | The agent gets tools to look things up and to save what it learned. It decides when. |
| `connect claude-code --auto`, `connect codex --auto` | Nothing to remember to ask for. Every prompt gets what the store holds about it, and a new session starts from the last answer in that folder. Your prompts and the agent's final answers are saved to the local store. In Codex, trust the two new hooks when it asks. |

Then use any of it from the terminal: `shogun recall "Kestrel deadline"`.

`shogun status` says whether it runs, which clients are connected and when each last saved something. See what is stored with `shogun records`, and take it back out with `shogun forget 42`, `--last 2h`, `--older-than 90d` or `--by cursor`. It shows what it will remove and asks first. What was derived only from those records goes too.

To back up or move the store, run `shogun stop` and copy the whole `~/.shogunagent` folder. It holds `db.key`, the only key that opens the store, so keep the copy somewhere private.

**Know before you connect.** The store is encrypted and stays on your machine, but what an agent reads from it goes to that agent's model provider, like anything else in its context. A connected client reads the whole store until you limit it: `shogun access cursor own` leaves Cursor only what it saved, `shogun access cursor codex` adds what Codex saved, and `shogun access` lists the limits. The limit covers reads through ShogunAgent. It is not a sandbox: an agent that can run commands or read files as you can still reach the store. Back up `~/.shogunagent/db.key`: nothing else opens the store.

## What it can and cannot tell you

| Sources say | You get |
|---|---|
| "The deadline moved from June 18 to June 24" | June 24, and June 18 marked outdated however late it turns up again |
| Two dates, no explanation | A conflict, with both sources |
| "Can we move it to June 24?" | No change: a question is not a decision |

Today this covers deadlines and submission formats, in English and Japanese, by fixed rules ([exact rules and limits](docs/context-capture.md#which-value-stands-supersession)). Everything else is found by search and returned as dated evidence. People, projects and commitments as reviewed state need the [processing step](docs/memory-processing.md), which does call a model.

[Client setup by hand](docs/local-agent-setup.md) · [API reference](docs/api/core-tools.md) · [Server by hand](docs/manual-setup.md) · [Releases](https://github.com/Torutesu/Shogunagent/releases) · [日本語](README.ja.md)

## What is available

As of `v0.3.0`. This is a local developer preview; source availability, published artifacts and hosted services are separate milestones.

| Path | Available now | Start here |
|---|---|---|
| Source build | Rust engine on Linux and macOS; latest onboarding scripts live in this checkout | [Try it](#try-it) |
| Binaries | `v0.3.0` archives and SHA-256 files for macOS and Linux (**glibc 2.35+**), arm64 and x86_64. Not notarized by Apple | The [install script](#try-it), or [download the release](https://github.com/Torutesu/Shogunagent/releases/tag/v0.3.0) and verify its checksum |
| Container | Public `ghcr.io/torutesu/shogunagent:v0.3.0`, Linux AMD64 and ARM64 | `docker pull ghcr.io/torutesu/shogunagent:v0.3.0`, then [deployment configuration](deploy/README.md) |
| CLI and SDK packages | Code is available; npm `shogunagent`, npm `@shogunagent/sdk` and PyPI `shogunagent` are **not published** | Use the source guides linked below; `npx`/`pip` are not the current install path |
| Hosted API and integrations | Gateway, billing and connector implementations are in the repository; public hosted access is not verified | Operator configuration and provider credentials are required; a configured hostname is not a live service |

The bridge and walkthrough scripts require a checkout. There is no Windows build; use WSL. The separate [ShogunAI Mac app](docs/MIGRATION.md) provides device capture; this server does not capture your screen or meetings.

## Other ways to connect

With a [server started by hand](docs/manual-setup.md), check MCP without making a model call:

```sh
python3 scripts/mcp-local-bridge.py \
  --token-file "$PWD/.shogun-demo/api.token" --check
```

Expect PASS for initialization, tool listing and identity. Follow [the client setup guide](docs/local-agent-setup.md) to generate configuration for Claude Code, Cursor, Codex or Claude Desktop. The bridge reads a protected token file and supplies the server's per-request MCP headers; generated configuration contains paths, not token values. Review proposed settings and preserve other MCP servers.

**Permissions depend on the connection.** This bridge preserves the bearer's permissions, including writes allowed by the demo token. The older [Node CLI stdio adapter](packages/cli/README.md) is read-only and requires an existing single-store database plus its matching key. Its automatic `connect` command writes an npm-based configuration, so it is not the source-only bridge setup above.

| Integration | Repository guide |
|---|---|
| Local MCP clients | [Connection, configuration and troubleshooting](docs/local-agent-setup.md) |
| REST / HTTP MCP | [Core tools](docs/api/core-tools.md), [MCP transport](docs/memory-api-mcp.md) |
| TypeScript / Python | [TypeScript SDK](packages/sdk-ts/README.md), [Python SDK](packages/sdk-py/README.md); framework adapters are source packages |
| Agent handoff | [Create/accept contracts](docs/api/handoff.md) |
| Export and portability | [Export v2](docs/api/export-v2.md), [conversion tools](packages/interop/README.md) |
| Router / connectors | [Router](apps/router/README.md), [connector format](apps/router/connectors/schema.md) |

## From sources to reviewed state

```mermaid
flowchart LR
  A[Agent updates / configured connectors] --> B[Encrypted store per principal]
  B --> C[Source search and recall]
  B --> D[Configured review and consolidation]
  D --> E[People / projects / commitments / open loops]
  E --> F[Context packs / evidence / handoffs]
  C --> F
  F --> G[REST / MCP / CLI]
```

- **Rust owns the data.** Sources, state, provenance and permission decisions live in the engine. Each principal has a separate SQLCipher store.
- **Processing is explicit.** The production review path needs a configured Batch relay credential; the basic quickstart runs without it. Review uses completed hourly windows, and extracted people/projects need evidence in two hourly sessions before normal visibility. A one-shot `--dream-tick` command is not a scheduler.
- **Evidence and confidence matter.** Recall separates dated source history from eligible current state. Reviewed loop claims require matching source quotes; historical imported provenance can lack a quote. Low-confidence candidates are not authoritative facts.
- **Actions have permission tiers.** L1 includes reads and permitted local ingest; L2 operations require confirmation; L3 external actions require human approval. Authentication and scope checks still apply to free reads. An approved action is not proof of successful external delivery.
- **Hosting is another layer.** `apps/api` handles gateway authentication, metering and relay; it is designed not to retain request/response bodies. Optional extraction sends eligible content to the configured provider path. Local storage alone does not mean every configured operation stays offline.

For a reproducible engine demonstration:

```sh
cargo run --locked -p shogun-core --features daemon-server --example maya_handoff
```

This runs real ingestion, review parsing, provenance checks, recall and handoff with **scripted model responses**. It makes no provider call or external send. [The state walkthrough](docs/local-state-walkthrough.md) explains this replay and the separate credentialed processing path.

## Verification and limitations

Use [current CI results](https://github.com/Torutesu/Shogunagent/actions) for the exact revision being evaluated; static test totals do not describe every checkout.

| Evidence | What it establishes | What it does not establish |
|---|---|---|
| [Local setup and onboarding audit](apps/web/VERIFICATION.md) | Fresh-store ingest, recall, restart, auth/replay checks; bridge protocol checks and recorded client connection attempts | Universal client compatibility or successful model-driven tools in every named app |
| [State-quality regression suite](docs/state-quality-eval.md) | Changed deadlines, completion, snooze/wake, provenance, restart and isolation under controlled responses | Real-model extraction accuracy; default CI uses hand-authored answers |
| [Maya replay](docs/local-state-walkthrough.md) | Source-backed state and receiving-agent scratch through the engine | Live model output, hosted relay operation or automatic production scheduling |
| [Retrieval benchmarks](docs/benchmarks/README.md) | Results for the named datasets and configurations | A competitor ranking or a general multilingual quality guarantee |
| Website playground, graph and laptop scenes | Illustrative browser workflows using synthetic data | A shipped desktop dashboard or a connection to your store |

A development smoke on 27 October used six actual **gpt-6-luna** completions against source equivalent to [commit `a26089f`](https://github.com/Torutesu/Shogunagent/commit/a26089f72a7a6c95b5a50c8203b7f0795e712756). One English synthetic scenario passed initial commitment, changed deadline and completion checks using the production request settings. That was a narrow local evaluation through an API test adapter, not the deployed relay or an accuracy benchmark. Earlier alternate-profile failures were retained; no fresh live-model evaluation is implied for current `main`. See [the evaluation guide](docs/state-quality-eval.md) for the distinction between deterministic tests and opt-in live runs; live calls require an authorized account and can consume quota.

The later [Codex context-sharing verification](docs/codex-context-verification.md) records four fresh Codex CLI 0.164.0 sessions making seven actual MCP calls: save a source, restart the engine, retrieve it in a fresh session, and interpret an explicit deadline revision. The [setup-prompt acceptance test](docs/setup-prompt-acceptance.md) records four accepted work sessions and 11 MCP calls using the project configuration produced by the setup agent. After correcting an unnecessary-write policy, final status reads did not ingest their answers as new evidence.

These were synthetic scenarios on macOS using a previously built server from `4e8210f`, not a fresh build of current main. Recall's `facts` and `items` remained empty: the model interpreted retrieved source history, without testing typed-state extraction, Batch processing, typed handoffs or production deployment. Setup required a separate engine terminal and client restart; the final prompt was repaired and retested in the existing test project, not installed again on a completely blank machine. The isolated Codex success supersedes the earlier failed tool attempt; it does not establish that the ordinary client configuration was repaired. [Earlier client checks](apps/web/VERIFICATION.md#observed-client-results) still leave Claude/Cursor model-driven use and Claude Desktop unverified.

Known launch limits:

- Public hosted access, production relay processing, connector OAuth flows, billing and external delivery need separate operator validation. The payment rail in source is a stub.
- The website's new quickstart returned 404 during the latest public check; use this README and repository guides until deployment is verified.
- Model output can be rejected for unsupported quotes or malformed data. Search matches words. To find reworded questions or answers in another language, run `shogun models fetch --model multilingual-e5-small` (about 490 MB with the ONNX Runtime it runs on; [setup and measurements](docs/embedding-model-setup.md)).
- Published Linux artifacts do not establish Windows or macOS binary support. Platform-specific client behavior still needs testing on the intended machine.

## Project direction

ShogunAgent develops the state and permission engine from [ShogunAI](docs/MIGRATION.md) for agents and self-hosted services. The focus is shared work state, source evidence, portable exports and controlled actions. The engine is Apache-2.0; operating it can still incur infrastructure and model costs. Hosted prices in source are estimates, not an available checkout offer.

Mem0, Graphiti/Zep, Letta and Supermemory have overlapping capabilities. Typed state, temporal retrieval and local deployment are not exclusive differentiators; compare specific editions and evaluate with the same harness before claiming superiority. The product strategy is in [docs/strategy.md](docs/strategy.md) ([日本語](docs/strategy.ja.md)). Product plans and owner decisions live in the [implementation plan](docs/implementation-plan.md), [decision records](docs/decisions/) and [research](research_notes/). Directory submissions, provider registrations, legal/operator details and hosted rollout are separate launch work.

## Develop and contribute

Read [CONTRIBUTING.md](CONTRIBUTING.md) and [CLAUDE.md](CLAUDE.md) before changing the engine. Use Node.js 22+ and the pinned pnpm version for the JavaScript workspace. The contribution guide lists full workspace checks; focused offline checks include:

```sh
python3 -m unittest discover -s scripts -p 'test_mcp_local_bridge.py'
cargo run --locked -p shogun-core --features daemon-server --example maya_handoff
node scripts/gen-llms-txt.mjs --check
```

README changes feed generated agent documentation. Regenerate it with `node scripts/gen-llms-txt.mjs --write`; do not edit generated files by hand. Update [README.ja.md](README.ja.md) in the same change so the two stay in step.

| Directory | Responsibility |
|---|---|
| `crates/` | Rust engine, encrypted storage, state processing, interfaces and evaluation harnesses |
| `apps/api/`, `apps/router/` | Gateway/relay and tool routing |
| `apps/web/` | Static website and synthetic demos; source is distinct from deployment |
| `packages/cli`, `packages/sdk-ts`, `packages/sdk-py` | CLI, SDKs and framework adapters |
| `docs/`, `deploy/` | API contracts, setup, benchmarks and deployment runbooks |
| `scripts/`, `fuzz/`, `packages/conformance` | Guards, generators, fuzz targets and protocol checks |

[Security policy](SECURITY.md) · [License](LICENSE) · [Migration history](docs/MIGRATION.md)
