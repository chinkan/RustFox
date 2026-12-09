# Architecture

## Source Tree

```
src/
├── main.rs           # Entry point, config loading, MCP setup, bot launch
├── config.rs         # TOML config parsing (all sections)
├── home.rs           # Persistent home directory resolution (~/.rustfox)
├── agent.rs          # Agentic loop, tool dispatch, skills/agents layer
├── background.rs     # ADR-0069 background jobs: classify, queue, caps, cancel, opt-in restart-resume
├── agent_prompt.rs   # Prompt preparation, compaction, recovery nudges
├── tools.rs          # Built-in tool definitions + sandbox path validation
├── llm.rs            # OpenRouter API client with tool calling
├── mcp.rs            # MCP client manager for external tool servers
├── file_processor/   # File/attachment processing (OCR, vision, PDF, DOCX)
├── memory/           # SQLite persistence, vector embeddings, RAG, summarizer
├── scheduler/        # Cron/one-shot task scheduler with DB persistence
├── secret_store/     # SecretStore + pending + SecretBridge (env inject / redact)
├── skills/           # Skill loader, registry, embed/seeding, update engine
├── learning.rs       # Post-task skill extraction, user model persistence
├── langsmith.rs      # Optional LangSmith observability client
├── supervisor/       # Autopilot v2 — autonomous task runner
│   ├── mod.rs        # Facade (submit, execute_now, pause, resume, state)
│   ├── task.rs       # Task, TaskType, RiskLevel enums
│   ├── job.rs        # Job, JobType, JobStatus enums
│   ├── state.rs      # Transition-allowed state machine
│   ├── store.rs      # CRUD over sup_tasks / sup_jobs / sup_transitions
│   ├── intake.rs     # Raw text → Task normalization
│   ├── classifier.rs # Heuristic / LLM-backed / Skill-aware classifiers
│   ├── policy.rs     # PolicyEngine — auto-execute, clarify, approve gates
│   ├── planner.rs    # Task → Plan with parallel job groups
│   ├── workflow.rs   # Fast / Standard / Rigorous workflow templates
│   ├── orchestrator.rs  # Plan executor with fallback + parallel + subjobs
│   ├── verification.rs  # Evidence-gated verification engine
│   ├── artifact.rs   # ArtifactManager with secret redaction
│   ├── workspace.rs  # Per-task git worktree management
│   ├── reporter.rs   # Human-readable job summary
│   ├── redact.rs     # Secret scrubber for api_key / password / token
│   └── backend/      # Backends (reasoning, shell, MCP, claude-code, codex, script)
├── platform/         # Telegram bot handler + tool notifier
├── setup/            # Setup wizard (web + CLI) + service management
└── utils/            # String utilities, markdown-to-entities conversion

skills/               # Bundled skills (15+): code-interpreter, problem-solver,
│                     #   soul, news-fetcher, sup-* workflow packs, etc.
agents/               # Agent definitions (AGENT.md per agent)
└── verifier/         # Zero-trust verifier (read-only sandbox)
setup/                # Setup wizard HTML
```

## Data Flow

```
User ──Telegram──▶ bot.rs ──▶ Agent.process_message()
                                   │
                                   ▼
                            LlmClient.chat()
                            (OpenRouter API)
                                   │
                          ┌────────┴────────┐
                          │                 │
                     Tool call           Text reply
                          │                 │
                          ▼                 ▼
                    execute_tool()     Telegram send
                          │
              ┌───────────┼───────────┐
              ▼           ▼           ▼
        Built-in      MCP tool   Skills/Agents
        (tools.rs)   (mcp.rs)    (agent.rs)
              │           │           │
              └───────────┴───────────┘
                          │
                          ▼
              Result appended to history
                          │
                          ▼
                   Loop back to LLM
                   (up to max_iterations)
```

## Key Components

| Component | File | Role |
|-----------|------|------|
| **Agent** | `agent.rs` | Orchestrates the agentic loop: calls LLM, dispatches tools, manages conversation state |
| **LlmClient** | `llm.rs` | Stateless HTTP client for OpenRouter `/chat/completions` with tool-calling support |
| **McpManager** | `mcp.rs` | Manages stdio-based MCP child processes; tools namespaced `mcp_{server}_{tool}` |
| **SkillRegistry** | `skills/mod.rs` | Loads and manages skills/agents from the home directory with compile-time embedded fallback |
| **Memory** | `memory/` | SQLite-backed persistence, vector embeddings, hybrid search (FTS5 + vector), query rewriting, summarization |
| **Scheduler** | `scheduler/` | Cron and one-shot task scheduler with DB persistence; supports add/remove/list at runtime. A run is `completed` only after [`scheduler/completion.rs`](../src/scheduler/completion.rs) accepts it ([ADR-0053](adr/0053-scheduler-completion-not-model-speech.md)). Webhook events reuse that run path without a third trigger type ([ADR-0068](adr/0068-event-webhook-triggers.md)) |
| **Supervisor** | `supervisor/` | Generic autonomous task runner: intake → classify → plan → execute → verify → report |
| **FileProcessor** | `file_processor/` | Handles image OCR, vision API calls, PDF/DOCX text extraction |
| **TurnGate** | `turn_gate.rs` | Per `session_key` (`{bot_id}:{user_id}`): interactive lane and scheduled lane (ADR-0020, ADR-0052) |

## Session turns

`TurnGate` allows one scheduled job and one interactive chat on the same bot+user at the same time.

- **Scheduled lane.** The job runner calls `begin_scheduled` before the agent loop and `finish_scheduled` after. The job waits to start until the interactive lane is idle. Inbound Telegram is never a steer into this loop (`drain_for(Scheduled)` is empty; the loop has no steer source).
- **Interactive lane.** A message while a schedule is running starts this lane immediately (`Submit::Start`). Further messages steer or queue only while this lane is busy (`Submit::Accepted`, `/mode steer` or `/mode queue`, 👀 ack). `finish_user` does not clear a schedule that is still running.
- **Cancel.** Interactive and scheduled loops use different cancel tokens (`{session_key}` and `{session_key}:sched`). A schedule timeout cancels the scheduled token and tools registered in that lane's scope. `/stop` and Portal `POST /api/chat/cancel` do not call `cancel_all`. A busy main turn cancels that turn only. An idle `/stop` cancels the most recently started running background job and leaves the queue and the scheduled lane running.
- **Background jobs.** A long interactive turn (ADR-0069) gets a short ACK, then runs beside the main lane. Caps are 3 running and 10 queued per platform identity. Telegram and Portal identities are separate. Intermediate tool turns stay in `task_messages`. `messages.background_task_id` marks the visible ACK, queue notice, and result. A process restart still fails a running job and leaves queued rows queued, unless that job was created with `restart_resumable` ([ADR-0075](adr/0075-hub-restart-resume-and-auto-resume-caps.md)). The flag is an agent-tool argument at create, then immutable. An opted-in running job with a mid-run checkpoint continues from it, up to three times for that `background_task_id`. Extra opted-in jobs wait for a running slot. A cancelling job stays terminal. Owner Continue after the cap opens a new id.

## Scheduled run completion

`run_one_scheduled_job` (`src/main.rs`) used to mark every non-max-iterations final reply `completed`. [ADR-0053](adr/0053-scheduler-completion-not-model-speech.md) inserts a verdict first:

1. If the task's `expected_artifact` glob matches a regular file with `mtime >= run_started_at - lookback` (default lookback 900s, never tighter than 300s), the run is `completed`. A guard rewrite or a short clarify on that same run is only a warning.
2. Otherwise a guard rewrite (`RunOutcome.rewritten_by_guard`: cold-intro, lost-context, or meta-token filler) is `failed`.
3. Otherwise a short reply (&lt; 200 characters) that matches a clarify/menu phrase is `failed`. Length alone does not fail a run. The phrase list has false positives on legitimately short tasks; set a glob when the task is supposed to be short.
4. `expected_artifact` NULL keeps the previous path for ordinary replies.

Failure uses the manual dead-letter gate (`enqueue_manual` / `mark_awaiting_user`, `HumanGateKind::UnverifiedResult`), not the transient auto re-fire queue. Interactive chat still shows the rewritten text and does not consult this verdict. Threads API verification is not part of this check.

## Cross-run scheduled progress

[ADR-0054](adr/0054-scheduler-cross-run-progress.md) / #331. A scheduled run reads and writes `{workspace}/_runs/<task_id>-YYYY-MM-DD.json` (the task timezone's calendar day). When today's file exists at the start of a fresh run (no transcript continue), the prompt is told to continue from `next_phase` and not redo completed work. Success and an explicit hard failure delete the file. Timeout, max-iterations, a guard rewrite, and other unverified stops update it. A transient provider error leaves it unchanged.

Transcript checkpoints ([ADR-0039](adr/0039-scheduler-timeout-transcript-continue.md)) are saved on the max-iterations and guard-rewrite stops as well as on wall-clock timeout, and after each completed tool on a scheduled run ([ADR-0067](adr/0067-scheduled-auto-resume.md)). A scheduled timeout, max-iterations stop, or process restart continues from that checkpoint without a Retry click (startup, and a 60-second restore tick). The same logical chain auto-continues at most three times across timeout and max-iterations, then waits for the owner ([ADR-0075](adr/0075-hub-restart-resume-and-auto-resume-caps.md)). That count is not the Hub restart-resume count. A newer mid-run checkpoint supersedes a stale queued pending row for the same task. Unverified results stay a human gate. Retry still continues when a checkpoint row exists. Plan read-back is not this path. `max_iterations` is unchanged. The budget formula stays kind-dependent ([ADR-0054](adr/0054-scheduler-cross-run-progress.md) Decision 4). A Hub job writes its own mid-run checkpoint on `background_tasks` after each completed tool and does not use the scheduled queue.

## Event webhook triggers

[ADR-0068](adr/0068-event-webhook-triggers.md) / #89. `POST /api/hooks/{id}` on the portal bind accepts an HMAC-signed body and dispatches a `ScheduledJobRequest`. The registry is the `triggers` table. Cron and one-shot behaviour is unchanged. The payload is a capped untrusted user turn. Send, publish, and post tools on that run return a draft instead of executing.

## Agentic Loop

The core loop in `Agent::process_message()` (`agent.rs`):

1. **Prepare** — Inject system prompt with skill/agent context, conversation history, and relevant RAG results
2. **Call LLM** — Send to OpenRouter with available tool definitions
3. **Check response type**:
   - **Tool call(s)** → Execute each tool via `execute_tool()`, append results to conversation, check max iterations, goto step 2
   - **Text response** → Send to user via Telegram, update conversation state, run post-task learning
4. **Error recovery** — If LLM returns an error or malformed response, append recovery nudge and retry (up to max iterations)
