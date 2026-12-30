<p align="center">
  <img src="assets/logo.jpeg" alt="RustFox Logo" width="200"/>
</p>

# RustFox — Local-First Telegram AI Assistant

[![CI](https://github.com/chinkan/RustFox/actions/workflows/ci.yml/badge.svg)](https://github.com/chinkan/RustFox/actions)
[![Release](https://img.shields.io/github/v/release/chinkan/RustFox?include_prereleases&sort=semver)](https://github.com/chinkan/RustFox/releases)
[![MIT License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Buy Me a Coffee](https://img.shields.io/badge/buy%20me%20a%20coffee-%E2%98%95-yellow)](https://buymeacoffee.com/chinkan.ai)
[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%E2%9D%A4-pink?logo=github)](https://github.com/sponsors/chinkan)

**What is RustFox?**

An open-source, self-hosted, **local-first** Telegram AI assistant written in Rust. It solves a simple problem: most AI assistants are locked inside proprietary chat UIs with no access to your files, tools, or schedule. RustFox lives in Telegram — your everyday messaging app — runs against a local model on your own machine by default, and acts as a full agentic AI teammate.

**Why RustFox?**

Drop a file, ask a question, schedule a task — RustFox handles it. The default path is a **local model via Ollama** on your own GPU/CPU: no API key, no per-token bill, your files and memory stay on your machine. Cloud providers (OpenRouter, OpenCode, xAI, any OpenAI-compatible endpoint) plug in as an optional fallback chain for when you want a bigger model. It receives your message, calls sandboxed tools (file I/O, command execution, web search via MCP), and loops until done. It remembers context via SQLite + vector RAG, runs skills and sub-agents, and even verifies its own work.

Local models have small context windows, so RustFox is built for them: a zero-config **tool router** keeps only the relevant tool schemas in context (171 tools would otherwise overflow a 49k window), a per-provider **`think` level** stops reasoning models from thinking forever on every iteration, and delegation/verifier budgets keep small models from looping instead of answering.

Single binary. Setup wizard. Runs as systemd/launchd service. `cargo install` and you're running in 2 minutes.

Star the repo ⭐, fork to contribute, or open an issue for feedback.

**docs:** [User docs](https://chinkan.github.io/rustfox-docs/) · [GUIDE.md](docs/GUIDE.md) · [ARCHITECTURE.md](docs/ARCHITECTURE.md) · [CHANGELOG.md](CHANGELOG.md)

## Contents

- [Features](#features)
- [What's new in 1.0.12](#whats-new-in-1012)
- [System requirements](#system-requirements)
- [Quick Start](#quick-start)
- [Configuration](#configuration)
- [Web Portal](#-web-portal)
- [Quick Tool Overview](#quick-tool-overview)
- [Architecture](#architecture)
- [Building & Verifying](#-building--verifying)
- [Contributing](#contributing)

---

## Features

| | |
|---|---|
| 🤖 **AI Agent** | Multi-provider LLM (OpenRouter, local Ollama, any OpenAI-compatible endpoint), agentic loop with tool calling, configurable max iterations, request-layer model fallback chain |
| 🔧 **Built-in Tools** | File read/write, command execution, file sending, task scheduling — all sandboxed |
| 🧩 **MCP Servers** | Connect any MCP-compatible server (Git, Brave Search, GitHub, Filesystem, Threads…) |
| 🧠 **Persistent Memory** | SQLite-backed conversation history, vector embedding search (hybrid + FTS5), RAG |
| 🧬 **Skills & Agents** | Compact `# Available Skills` catalog at startup; full `SKILL.md` on demand via `read_skill_file` (optional line `offset` / `limit`). Subagent skills keep their own model and tool whitelist |
| 🤝 **Agent Layer** | Isolated agentic mini-loops in `agents/` with own model/tools; `invoke_agent`, named `spawn_agents` (pack + whitelist; unknown name errors; omit the name for ad-hoc), zero-trust verifier |
| 🪪 **Multi-Bot / Multi-Persona** | Run several Telegram bots in one process, each bound to its own persona, model, and tool whitelist via `[[bots]]` |
| 🔄 **Task Scheduling** | Cron and one-shot task scheduler with SQLite persistence and a dead-letter rerun queue. A schedule run uses a fresh context and does not write into the main chat; reply-quote that Telegram message to pull the result into the current turn |
| 🌐 **Web Portal** | Built-in browser UI (chat, agents, memory, tasks, settings) served from the same binary — token-auth, loopback by default |
| 📦 **Self-Hosting** | Single binary, 2-min setup wizard, background service (systemd/launchd/Windows Service) |

![RustFox web portal — agents](web/screenshots/03-agents-filtered.png)

### What's new in 1.0.12

The local-model daily-usable release, folding in the v1.0.11 scope. Not a full changelog — see [CHANGELOG.md](CHANGELOG.md#1012--2026-12-30).

| | |
|---|---|
| 🏠 **Local-first by default** | Ollama is the primary path; cloud providers are an optional fallback chain. A 30B-class 4-bit local model on a single 24GB GPU can carry everyday tasks (weather, scheduled-job checks, arXiv digests). |
| 🧭 **Tool router (tool RAG)** | Zero-config lexical routing: when tool schemas would exceed ~25% of the model's window, only core + pinned + retrieved tools are sent (plus `search_tools` to load more on demand). 171 tools no longer overflow a 49k local context. Large-context models keep the full list. |
| 💭 **Provider `think` level** | `think = "low" \| "medium" \| "high" \| "xhigh"` or `think = false` per `[[provider]]`, sent as OpenAI-compatible `reasoning_effort`. Stops local reasoning models defaulting to very deep thinking on every iteration. |
| 🤝 **Delegation & verifier budgets** | Read-only lookups skip the verifier gate; each run caps subagent dispatches (default 3 per subagent, `[agent] max_dispatches_per_subagent`, 0 disables) and verifier dispatches (2), so small models answer instead of looping. Leaked pseudo tool calls are nudged back, then rewritten to an honest residual. |
| 🔁 **Cap, checkpoint & resume** | Interactive turns auto-continue with progress-aware checkpoints; a capped run persists a `[CHECKPOINT]` summary and surfaces its best draft, and a later bare "resume" continues from it. Scheduled publish stays fail-closed. |
| 🎭 **Observation masking & telemetry** | Old tool results become evidence stubs (tool, arguments, size, durable pointer) while recent groups stay verbatim; prompt-budget telemetry is logged and exposed as `promptBudget` in portal `/api/stats`; hard-cap drops leave a deterministic ledger instead of bare amnesia. |
| 🦊 **Pastel fox office** | The portal agents page is a sakura-pastel fox office: roaming foxes with status bubbles, rounded desk cards, phone-friendly. |
| 🛡 **Quota & residual handling** | Provider quota errors are classified instead of retried blindly; quiet auto-continue and residual judgement keep long jobs honest about what finished. |
| 🔢 **Small-model tool hardening** | Numeric tool arguments are coerced by schema (`"3 days"` → `3`), identical failing retries are refused after three attempts, and portal `execute_command` no longer dies on a non-numeric chat id. |

→ Full feature reference: [docs/GUIDE.md](docs/GUIDE.md#advanced-features)

### Agent Lifecycle & Runtime

| Capability | Description |
|------------|-------------|
| **Self-Upgrade** | In-place upgrade ([ADR-0030](docs/adr/0030-selfupgrade-main-or-release.md)): Telegram bare `/selfupgrade` = **auto** (Cargo.toml near exe → source/git; else → latest GitHub release); `/selfupgrade main` = tip-of-main (**requires** source tree — refuse clearly if missing, **no silent clone**); `/selfupgrade release` = latest GitHub binary. Portal Settings: `auto` \| `main` \| `release` (same mapping). Auto-restarts after upgrade. |
| **Model Switching** | Switch models at runtime via `/models`. Interactive picker lets you choose the best model per task: fast/cheap for simple queries, powerful for complex reasoning. |
| **Model Fallback** | Ordered `[fallback] chain` of provider-prefixed model IDs. When the primary model fails (e.g. HTTP 429), RustFox retries down the chain before surfacing an error. |
| **Soul Files** | SOUL.md (persona), AGENTS.md (behaviour), USER.md (preferences). A file that fits is injected whole; over the character budget the prompt gets a visible window — preamble plus the most recent `##` sections — not the entire file ([ADR-0055](docs/adr/0055-soul-visible-window.md)). Use `read_soul_file` for the full text. Session-end self-reflection with `.bak` backups. |

---

### 🪪 Multi-Bot / Multi-Persona

Run **N Telegram bots inside a single process**, each bound to its own persona, model, and tool whitelist. Configure them with a `[[bots]]` array; the legacy single-bot `[telegram]` section is still supported (it synthesizes one bot and is treated as a deprecated migration alias when `[[bots]]` is present).

```toml
[[bots]]
id = "main"
bot_token = "..."              # written by the wizard / secret store
allowed_user_ids = [123456789]
persona = "main"               # agents/<persona>/AGENT.md (+ optional SOUL.md overlay)
# model = "moonshotai/kimi-k2.6"
# tools = ["read_file", "write_file", "execute_command", "invoke_agent"]

[[bots]]
id = "researcher"
bot_token = "..."
allowed_user_ids = [123456789]
persona = "researcher"         # read-heavier defaults; no execute_command / write_file
# tools = ["read_file", "list_files", "remember", "recall",
#          "search_memory", "invoke_agent", "spawn_agents"]
```

**Precedence** for a bot's model and tools: `[[bots]]` fields → `agents/<persona>/AGENT.md` → install defaults.

**Routing & isolation** — when more than one bot is configured, the first non-`default` bot owns Telegram claim/routing; each bot keeps its own conversation context. `invoke_agent` / `spawn_agents` can target a persona by id (`bot=` synonym), with nested peer depth capped at 2 and cycle detection. USER.md stays shared under `RUSTFOX_HOME` (not per-bot); the portal uses the default/shim persona.

> An empty `allowed_user_ids` on any bot is a **hard error at config load** — the process will not start.

See [docs/multi-bot-e2e.md](docs/multi-bot-e2e.md) and [ADR-0010 (decision layer)](docs/adr/0010-decision-layer-interface.md) for design details.

## System requirements

| | |
|---|---|
| **OS** | Linux, macOS, or Windows (see [Windows Smart App Control notes](docs/windows-smart-app-control.md)) |
| **Build from source** | Rust stable (edition 2021), Node.js + npm for the web portal build |
| **Cloud path** | An API key for OpenRouter / OpenCode / xAI / any OpenAI-compatible endpoint |
| **Local path (recommended)** | [Ollama](https://ollama.com) plus a tool-calling model. A 30B-class 4-bit model wants a ~24GB GPU; smaller models run on less VRAM or CPU, slower. 16GB+ system RAM recommended when the model shares memory |
| **Telegram** | A bot token from [@BotFather](https://t.me/BotFather) |

## Quick Start

### 1. Install

**Option A — Download a release (recommended)**

Download from the [Releases page](https://github.com/chinkan/RustFox/releases):

```bash
tar xzf rustfox-*.tar.gz
# Windows: expand the .zip from the Releases page instead
```

> Windows note: release binaries are unsigned today. If Smart App Control or
> SmartScreen blocks `rustfox.exe`, see
> [docs/windows-smart-app-control.md](docs/windows-smart-app-control.md).

**Option B — Build from source (recommended script)**

```bash
git clone https://github.com/chinkan/RustFox && cd RustFox
./scripts/build-all.sh --install
```

`build-all.sh` builds the web portal frontend first (`npm ci` + `vite build`), *then*
the Rust binary — the portal UI is compiled into the binary via `include_dir!`, so
build order matters (see [Building & Verifying](#-building--verifying)). If you don't
need the portal, plain `cargo install --path . --locked` still works.

### 2. Configure

```bash
# Browser wizard
./rustfox --setup

# Or terminal wizard
./rustfox --setup --cli
```

The wizard guides you through provider (Ollama local, or a cloud provider), API key if any, model (shortcut list or any typed `provider/model` id), bot token, and system prompt.

**Local-first (Ollama) in three steps:**

```bash
ollama pull muse-glimmer-1.5   # or any tool-calling model you like
./rustfox --setup              # choose Ollama, keep the defaults
rustfox
```

Or configure it by hand — the two settings that matter for local models:

```toml
default_provider = "ollama"

[[provider]]
name = "ollama"
type = "ollama"
base_url = "http://localhost:11434/v1"
model = "muse-glimmer-1.5"
context_window = 49152   # MUST match what Ollama actually serves
                         # (OLLAMA_CONTEXT_LENGTH / model num_ctx).
                         # RustFox budgets messages + tool schemas
                         # against this number; overstating it makes
                         # Ollama reject prompts as too long.
think = "low"            # reasoning models often default to very deep
                         # thinking; low keeps agent iterations fast.
                         # "medium" | "high" | "xhigh" | false also work.

[fallback]
chain = ["openrouter/moonshotai/kimi-k2.6"]  # optional cloud safety net
```

### 3. Run

```bash
rustfox
# or with a custom config:
rustfox --config /path/to/config.toml
```

### 4. (Optional) Background service

```bash
rustfox install   # Linux (systemd), macOS (launchd), or Windows
rustfox status
```

### Upgrade & ops (self-upgrade + safe upgrade)

**Self-upgrade** ([ADR-0030](docs/adr/0030-selfupgrade-main-or-release.md)):

| Surface | Label | Behaviour |
|---------|-------|-----------|
| Telegram | bare `/selfupgrade` | **auto** — `Cargo.toml` near the exe → source/git; else → latest GitHub release binary |
| Telegram | `/selfupgrade main` | tip-of-`main` source build — **requires** a source tree (`Cargo.toml` near the exe); **refuse clearly** if missing (**no silent clone**) |
| Telegram | `/selfupgrade release` | download latest GitHub release binary |
| Portal Settings | `auto` \| `main` \| `release` | same mapping as Telegram |

**Preference:** if you run from a git clone under systemd/launchd, prefer `/selfupgrade main` (or Portal `main`). Discourage a manual tmp clone → build → `cargo install` unless there is no self-upgrade path.

**Ops — safe upgrade** (before any upgrade / `cargo install`):

1. `rustfox stop` (or `systemctl --user stop rustfox`)
2. Confirm **no stray** `rustfox` processes share the same fox-home (`RUSTFOX_HOME` / `~/.rustfox`)
3. Upgrade (prefer self-upgrade above)
4. Start **once** (`rustfox start` / `systemctl --user start rustfox`, or a single bare start)

**Safe probe:** `rustfox --version` / `rustfox -V` prints the package version and exits 0 (no bot/scheduler start). Prefer `rustfox status` / `systemctl --user status rustfox` for service health. Avoid bare `rustfox` as a probe — that starts the bot.

**#289 / ADR-0046:** one fox-home → exclusive **flock** on `rustfox.lock` (single bot+scheduler). Second start with the same home fail-fast; different `RUSTFOX_HOME` values may run side by side. Service verbs and `--setup` stay unlock-friendly. Stop + kill-all strays before upgrade remains required — flock is a belt, not a replacement. See [ADR-0046](docs/adr/0046-register-start-time-single-instance-flock-and-safe-version.md).

→ Operator detail: [docs/GUIDE.md](docs/GUIDE.md#self-upgrade--ops).

---

## Configuration

| Setting | Description |
|---------|-------------|
| `[[bots]]` | Array of Telegram bots, each with `id`, `bot_token`, `allowed_user_ids`, `persona`, and optional `model` / `tools` overrides |
| `telegram.*` | Legacy single-bot section (deprecated alias when `[[bots]]` is present) |
| `[voice]` | Telegram voice notes: local SenseVoice STT (Cantonese `yue`) by default, optional `qwen3-asr`, voice-mode short reply, opt-in OpenRouter STT, opt-in `[voice].tts` text + `sendVoice`. Typed chat stays text. See [docs/telegram-cantonese-voice.md](docs/telegram-cantonese-voice.md) |
| `[device_ws]` | Opt-in JSON device WebSocket on the portal bind (default off). See [ADR-0056](docs/adr/0056-device-websocket-channel.md) |
| `[switchbot]` | SwitchBot Open API (`enabled` + secret refs). Tools stay off until enabled. Token and secret are set in Portal Settings |
| `openrouter.api_key` | OpenRouter API key ([openrouter.ai/keys](https://openrouter.ai/keys)) |
| `openrouter.model` | Default LLM model ID (`provider/model`; wizard shortcuts or any typed id; default: `moonshotai/kimi-k2.6`) |
| `[[provider]]` | LLM providers (Ollama local first, LM Studio, any OpenAI-compatible endpoint); model strings use `provider/model_id`. Per-provider `context_window` (must match the served window) and `think` (`"low"`…`"xhigh"` or `false`) tune local models |
| `[agent] max_dispatches_per_subagent` | Per-run cap on dispatches to the same subagent (default 3, 0 disables) |
| `[fallback] chain` | Ordered model fallback list, e.g. `["openrouter/…", "ollama/llama3.1"]` |
| `[portal]` | Web portal settings (`enabled`, `port`, `bind`, `token_sha256`) |
| `sandbox.allowed_directory` | Directory for sandboxed file/command operations |
| `mcp_servers` | List of MCP servers to connect (see [GUIDE.md](docs/GUIDE.md#mcp-server-integration)) |

→ Full configuration reference: [docs/GUIDE.md](docs/GUIDE.md#configuration)

### Optional Qwen3-ASR

The default local engine stays SenseVoice. Settings can switch `[voice].engine` to `qwen3-asr` and download the official k2-fsa sherpa-onnx INT8 0.6B pack only after you accept the upstream Apache-2.0 license. A missing pack fails that optional path and does not stop RustFox. Thanks to joe2643, sennett-lau, and the Qwen base model.

---

## 🌐 Web Portal

RustFox can serve a built-in web UI from the **same binary** — no separate frontend
deploy. Open `http://127.0.0.1:8090` in your browser to chat with the agent (live
SSE token streaming), browse memory, manage scheduled tasks and sub-agents, and
inspect your config.

Enable it in `config.toml`:

```toml
[portal]
enabled = true
port = 8090
bind = "127.0.0.1"        # keep loopback/private-network only
token_sha256 = "<sha256>" # hash of your login token (preferred over plaintext)
```

Generate a token + hash:

```bash
python3 -c 'import hashlib,secrets; t=secrets.token_hex(32); print("token:", t); print("token_sha256:", hashlib.sha256(t.encode()).hexdigest())'
```

| Page | What you can do |
|------|-----------------|
| 💬 **Chat** | Talk to the agent in the browser, watch tool calls stream live; history persisted and isolated from Telegram |
| 🧬 **Agents** | Browse configured sub-agents, filter by name |
| 🧠 **Memory** | Search conversation/knowledge store (FTS5 hybrid), browse recent entries |
| 🔄 **Tasks** | List cron/one-shot tasks, view run history, pause/resume |
| ⚙️ **Settings** | Inspect active config (secrets masked) |

> 🔒 The portal is **off by default** and intended for loopback/private networks
> (e.g. a Tailscale IP). Public exposure/TLS is out of scope for now.

---

## Quick Tool Overview

| Tool | Description |
|------|-------------|
| `read_file` / `write_file` / `list_files` | Read, write, and list files within the sandbox |
| `send_file` | Send a file from the sandbox to the current chat |
| `execute_command` | Run shell commands within the sandbox |
| `self_upgrade` | Self-upgrade (ADR-0030): `auto` / `main` / `release` — same mapping as `/selfupgrade`; auto-restart |
| `read_soul_file` / `update_soul_file` / `revert_soul_file` | Read, update (append/replace, `.bak` backup), or restore SOUL.md / AGENTS.md / USER.md |
| `remember` / `recall` / `search_memory` | Store, look up, and search long-term user knowledge |
| `plan_create` / `plan_update` / `plan_view` | Create and track a structured execution plan |
| `read_skill_file` / `write_skill_file` / `reload_skills` | Read (full file, or a 1-based `offset` / `limit` line slice), write, and hot-reload skills |
| `read_agent_file` / `write_agent_file` / `reload_agents` | Read, write, and hot-reload sub-agent definitions |
| `invoke_agent` | Run a predefined agent from `agents/` (or a `[[bots]]` persona via `bot=`) |
| `spawn_agents` | Spawn subagents in parallel. A resolvable `agent` or `name` (agent, skill, or bot) loads that pack and whitelist (same as `invoke_agent`); an unknown name errors. Omit the name for an ad-hoc subagent with `system_prompt`. |
| `switchbot_list_devices` / `switchbot_get_status` / `switchbot_command` / `switchbot_list_scenes` / `switchbot_execute_scene` | SwitchBot Open API. Off until `[switchbot]` is enabled and token + secret resolve |
| `try_new_tech` | Sandboxed experiment — run Rust/JS code and check results |
| `schedule_task` / `list_scheduled_tasks` / `get_scheduled_task_history` / `cancel_scheduled_task` | Create, list, inspect, and cancel cron/one-shot tasks |
| `task_reruns` | Inspect and resolve the dead-letter rerun queue |

→ Full tool reference: [docs/GUIDE.md](docs/GUIDE.md#built-in-tools)

---

## Architecture

RustFox runs an agentic loop: user message → LLM (local Ollama by default, cloud fallback optional) → tool calls → execute → loop until final response. Tools dispatch to built-in functions, MCP servers, or skill/agent directories.

→ Full architecture with source tree and data flow: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)

---

## 🛠 Building & Verifying

### One-command build (portal-safe)

```bash
./scripts/build-all.sh                # web (vite) → dist → cargo build --release
./scripts/build-all.sh --install      # ...then install to ~/.cargo/bin/rustfox
./scripts/build-all.sh --skip-web     # reuse existing web/dist (Rust only)
./scripts/build-all.sh --profile dev  # debug build (faster compile)
```

Why a script? The portal frontend is **embedded into the binary at compile time**
(`include_dir!("web/dist")`). Two traps this guards against:

1. **Build order** — cargo before `vite build` embeds a stale/empty dist → the
   portal renders a white screen. `build-all.sh` enforces web-first and fails
   fast if `web/dist/index.html` is missing.
2. **Stale embedding** — `include_dir!` has no cargo change-fingerprint, so
   updating dist alone won't trigger a rebuild. The script touches the embedding
   module to force re-embedding.

### Try the portal without Telegram/LLM

```bash
cargo run --release --example portal_preview   # serves the real embedded UI + seeded demo data
```

### End-to-end regression gate (38 checks)

```bash
node e2e-verify.mjs     # Playwright: login → chat SSE → agents → memory → tasks → settings
```

Covers every portal page against the **real embedded-dist binary** (same code path
as production), including a stub-dist control test that catches white-screen
regressions. Zero console errors is part of the gate. CI runs the web build before
cargo tests, and the same sequence applies to release builds.

---

## Contributing

MIT License. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to open issues and submit PRs.

## Support

[![Buy Me a Coffee](https://img.shields.io/badge/Buy%20Me%20a%20Coffee-%E2%98%95-yellow?style=for-the-badge&logo=buy-me-a-coffee)](https://buymeacoffee.com/chinkan.ai)
[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%E2%9D%A4-pink?style=for-the-badge&logo=github)](https://github.com/sponsors/chinkan)
