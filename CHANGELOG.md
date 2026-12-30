# Changelog

All notable changes to RustFox are documented here.
This project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- **Scheduled-job subtasks (ADR-0078):** A scheduled prompt can embed a `rustfox-subtasks` plan (or `schedule_task` can take a `subtasks` array, validated and encoded at schedule time). Each step runs sequentially as its own subagent with fresh context and its own `max_iterations` budget, counted separately — one step exhausting its budget deducts nothing from the others, and the sum may exceed one parent cap. The parent is deterministic host code that spends zero iterations and only receives a capped digest per step (default 2000 chars; report capped at 24000); a later step sees only earlier steps' digests, never raw transcripts. Legacy prompts without a plan run exactly as before; an invalid plan fails closed instead of falling back to one giant parent loop. `on_error: continue|stop` controls later steps after a failure; all-steps-failed records the run as failed. No DB migration (the plan lives in the prompt), no portal step editor, and no per-step checkpoint/resume in this cut.

## [1.0.12] — 2026-12-30

Release on main after v1.0.10, folding in the v1.0.11 scope and the v1.0.12 masking/telemetry scope; no separate v1.0.11 tag was cut.

### Added
- **Observation masking, budget telemetry, and a hard-cap ledger:** First step of the three-layer hard-cap plan (masking first, per Lindenbauer et al., *The Complexity Trap*, arXiv:2508.21433 — masking old observations matched or beat LLM summarization at roughly half the cost; the LLM chunk-summary layer is deliberately deferred to v1.1.x). Masked tool-result stubs now carry tool name, arguments excerpt, original size, and a durable pointer (vault URI / URL / path) when the result named one, while the assistant reasoning/action message and the most recent six tool groups stay verbatim. Prompt-budget telemetry is measured, not guessed: system-prompt composition (base / skills section + loaded count / agents section / protocol+soul+context), per-iteration builtin vs MCP schema tokens with MCP server count, sent vs total routed schema, history/prepared tokens and tier are logged, and process counters (prepare / compaction / masking / collapse / hard-cap / ledger calls, masked results, peak original/prepared tokens) are exposed as `promptBudget` in portal `/api/stats`. When the hard cap must drop the oldest messages, it first inserts a bounded deterministic ledger of the dropped range — goal, recent done activity, pending lines, and regex-copied facts (dates, times, issue refs, amounts, unit numbers, commit hex) and artifacts — so truncation never leaves bare amnesia; numbers are copied by extractor, never retyped by a model.

### Fixed
- **Human-gate message is now three short English lines:** A stopped scheduled task now shows `⏸ Stopped — needs your call`, a one-line task description in its own language (description, else prompt first line capped at ~40 chars), and one reason line, with `▶ Continue` / `⏹ Stop` buttons. The body carries zero UUIDs and no `/retry` / `/cancel` slash backup — the inline button callback (`rerun:retry:<id>` / `rerun:cancel:<id>`) is unchanged, so buttons on old gate messages still work after restart, and retry/cancel semantics are identical. Included in the v1.0.11 release scope at Kan's request; no version bump in this change.
- **Short transcripts can no longer overflow uncompacted:** Token pressure above the 65% compaction trigger now fires an emergency pass regardless of message count (the 15-message floor only defers Tier 1/2 masking/collapse), capping oversized tool results in the prepared prompt, recent groups included. Tool results are also capped centrally when they enter the transcript at 16,000 chars, keeping head + tail with an explicit truncation marker naming the original and omitted sizes, after three 2026-12-23 scheduled runs overflowed when single tool results added 10.6k–18.1k estimated tokens in under 15 messages. No version bump.
- **Context overflow no longer masquerades as quota:** Token estimation is now conservative and structure-aware (CJK, JSON/tool-result density, per-message/tool-call overhead, tool names, reasoning, image parts; tool schemas at chars/3) after a live run estimated 36,225 tokens against a 49,152 window and still overflowed uncompacted. The Tier-3 compaction trigger drops from 85% to 65% of the window so messages leave room for routed schemas and the output reserve, and the short-transcript message-count floor no longer disables the hard-cap safety net. A provider prompt-too-long/context-overflow error is classified distinctly from quota, compacted and retried once on the same model, and same-or-smaller-window fallbacks receive the shrunk prompt instead of the oversized original; if everything still fails the user is told the conversation is too long, not to retry in a moment. No version bump.
- **Scheduler auto-resume stops instead of recycling (#467):** A scheduled chain auto-resumes at most twice (was three; `attempts` is monotonic and never reset), then moves to `awaiting_user`. Before a resume, the checkpoint transcript is checked for progress — a no-progress streak (last 12 tool signatures, at most 3 distinct, no substantial draft) hands the chain to the user instead of resuming. The human-gate message now names the task, auto-resumes used, and what it is stuck on, with Continue/Stop buttons. Switching a rerun to a cloud model is not offered yet: the queue carries no per-rerun model override. No version bump.
- **Portal `execute_command` died with `invalid digit found in string`:** Portal/web turns carry a non-numeric chat_id (`web`) while the tool status sender is the Telegram adapter; showing the cancel-button bubble parsed the chat_id as i64 and the error aborted the command before it ran, so every portal shell call failed and the model retried identically. The status bubble is now best-effort — on failure the command runs silently — and Telegram chat-id parse errors name the offending id. No version bump.
- **Numeric tool arguments from small local models:** Tool arguments are coerced by schema before dispatch — `"3"`, `"3 days"`, and `"22.3"` become JSON numbers where the tool declares an integer/number field, an empty numeric string drops the field so its default applies, and string fields are never touched. Previously a downstream MCP/builtin tool failed with a bare `invalid digit found in string`, the model had nothing to self-correct from, and it retried identically until the iteration budget burned. Numeric-argument errors now name the tool's numeric fields, tool failures are logged with the tool name, and the same tool with identical arguments is refused after three identical failures with an instruction to change approach or answer. `read_skill_file` offset/limit also accept numeric strings. No version bump.
- **Delegation/verifier iteration explosion:** Read-only lookups (weather, list/search/read tools, read-only shell queries) no longer demand a verifier subagent — there is no work product to verify and the tool result is the evidence; mutating, publish, high-risk, scheduled-publish, and "verify first" turns keep the gate. Each run also gets a zero-config dispatch budget (3 non-verifier subagent dispatches, 2 verifier dispatches, enforced by count so an unparseable verdict cannot reopen the gate); over-budget delegation is refused with an instruction to work directly or answer. Final text that is a leaked pseudo tool call (`invoke_agent(...)` written as prose) is nudged back twice and then rewritten to an honest residual instead of being delivered, and the last-two-iterations synthesis reserve now applies to every loop, not only auto-continue runs. No version bump.
- **Iteration-cap loop and compaction amnesia:** The work-verification gate now nudges at most twice per interactive run before delivering the draft (scheduled publish stays fail-closed), `invoke_agent` is gate-required in tool routing (selected before core/pinned/retrieved, exempt from the pinned cap, and retained on fallback reroute) so tool RAG cannot leave the gate unsatisfiable, and the last two iterations are reserved for synthesis (final iteration sends no tools). Interactive turns auto-continue up to two extra segments with a deterministic checkpoint summary, semantic no-progress detection (re-checking the same file/db with tweaked arguments does not count as progress), and a 45-minute wall-clock cap. Observation masking keeps the recent six tool groups verbatim and replaces older results with evidence stubs (tool, arguments excerpt, result head/tail) instead of a bare placeholder; collapse retains the same stubs. Message budgeting now counts routed tool-schema tokens plus an output reserve, including re-budgeting on fallback to a smaller-window model. An interactive resumable stop (iteration cap, no-progress, time limit, or empty-progress draft) persists a `[CHECKPOINT]` findings summary into conversation history and surfaces the best draft; a later bare "resume" reconnects via that checkpoint (even when the draft contains no cap phrase) instead of asking for clarification, while a newer task supersedes a stale checkpoint. Empty-progress draft delivery is interactive-only, so a scheduled publish gate-held unverified draft can never ship through that shortcut and stays fail-closed.
- **Loop detector sees repeated subagent dispatch (#469):** `invoke_agent` and `spawn_agents` now hash the dispatched agent identity (`bot`/`agent`/`skill` for invoke; the sorted multiset of task `agent`/`name` values, ad-hoc tasks sharing one marker, for spawn) instead of the full arguments, so re-dispatching the same subagent with a differently worded brief each time is detected as a loop instead of burning the iteration budget. Other tools still hash their full normalized arguments, and delegation calls with no usable agent name fall back to full-argument hashing. No version bump. Closes #469.

### Added
- **Provider think level (`think = "low"`):** Any `[[provider]]` (and legacy `[openrouter]`) can set reasoning/thinking effort with `think = "low" | "medium" | "high" | "xhigh"` or `think = false` for off. Unset sends nothing and keeps the model's own default, so existing configs are unchanged. Sent on the wire as OpenAI-compatible `reasoning_effort` — Ollama's `/v1` endpoint honours that field and ignores a literal `think` key, which matters for local models whose default thinking is very deep (every agent iteration slow). Editable via Telegram `/config set provider.<name>.think low` (restart to apply; `default` unsets). No version bump.
- **Automatic tool RAG for small-context models:** When the combined tool schemas would exceed 25% of the target model's context window (typical for local Ollama models with many MCP servers connected), RustFox now sends a small resident core plus the most relevant tools retrieved for the current request, instead of every builtin and MCP schema. Tools already used in the run stay resident, and a `search_tools` meta-tool lets the model load anything retrieval missed. The tool set is re-routed against a fallback model's own window during the fallback walk. Large-context models are unchanged. Zero configuration; retrieval is lexical (no extra embedding model) and generalises to any MCP server automatically.
- **Per-run per-subagent dispatch cap (#468):** `[agent] max_dispatches_per_subagent` (default 3, 0 disables) bounds how many times one agent-loop run may dispatch the same subagent, counting every `invoke_agent` and every `spawn_agents` child by agent name (ad-hoc spawns share one identity). This is the hard bound behind the consecutive-only loop detector (#469), which alternating agents could evade. An over-cap call is not executed; it returns a tool error naming the agent and the counts so the model can report what it has, do the work itself, or switch agent. A rejected `spawn_agents` batch counts nothing, so a smaller retry still fits. Each nested subagent loop gets its own budget. No version bump. Closes #468.
- **Pastel fox office:** the portal agent office is restyled in a soft sakura-town palette — rounded desk cards, bigger foxes with pink cheeks and wagging tails, status bubbles (⌨️ working, 💤 idle, 🌸 roaming, 💦 error), falling sakura petals, and smooth bobbing/typing motion. Layout, statuses, roaming, overflow, motion toggle, and reduced-motion behaviour are unchanged. No version bump.
- **Opt-in Hub restart-resume and auto-resume caps (ADR-0075):** A Hub job resumes after process restart only when the agent tool set `restart_resumable` at create. The default stays fail-and-notify. The same `background_task_id` resumes at most three times; owner Continue opens a new id. A scheduled chain auto-continues at most three times (timeout and max-iterations share the count), then waits. A newer mid-run checkpoint supersedes a stale pending rerun. No version bump.
- **Quota and credit errors skip same-model retry (ADR-0074):** Each provider HTTP error is classified before an ADR-0009 sleep, including a response that arrives mid-retry. OpenCode quota-class 429 (`GoUsageLimitError`, `BudgetLimitError`, `FreeUsageLimitError`, `BlackUsageLimitError`, plus the existing `go_usage_limit` and policy-budget signals) and any 402 that is not OpenRouter in-flight budget walk immediately. Plain OpenCode 429 still retries up to the configured limit (repository default 3) and stays on Go. OpenCode 401 `CreditsError` and OpenRouter 403 budget `limit_source` values walk; other 401/403 stay excluded. OpenRouter `openrouter_in_flight_budget` retries at most twice on its own budget. Telegram, scheduled jobs, and Portal share the path. User-facing sentences and official config are unchanged. No version bump.
- **Non-blocking interactive background tasks (#459, ADR-0069):** A long interactive turn gets a short ACK and runs beside the main lane instead of holding it. Each platform identity can run 3 jobs and queue 10; a full queue is refused in chat, not dropped. Telegram and Portal caps are separate. `/stop` and Portal `POST /api/chat/cancel` no longer call `cancel_all`: a busy main turn cancels that turn only, and an idle `/stop` cancels the newest running background job without touching the queue or a scheduled run. Portal lists, inspects, and cancels those jobs by id. A process restart marks in-flight jobs failed (`interrupted (process restart)`) and does not resume them; queued rows stay queued. Worst case on one identity is 3 background jobs plus one short main turn plus one scheduled run. Inherits the #448 per-attempt deadline. No version bump.

## [1.0.10] — 2026-12-02

Release on main after v1.0.9.

### Fixed
- **Scheduled lane wait is bounded and visible (#450):** A scheduled job waits at most `[scheduler] lane_wait_timeout_secs` (default 1800) for the lane. On expiry RustFox logs `scheduled_run timeout waiting for lane` with `waited_secs`, inserts a `skipped_lane_busy` run row, and keeps draining later tasks. It does not preempt an interactive turn. `scheduled_run waiting for lane` is logged with `task_id`, `holder`, and `waited_secs` when the wait starts and periodically while it continues. `started scheduled task` is logged only after the lane is acquired, so `Running scheduled task` alone is not progress. If scheduled jobs are waiting and there has been no `llm_call` for longer than the cap, a warning is logged and the user is not messaged. **v1.0.10 Should**. No tag. Closes #450.
- **Hung LLM chat/completions releases the turn (#448):** A `chat/completions` call that never finishes is ended by `[agent] llm_request_timeout_secs` (default still 180 seconds), including when the HTTP client timer does not complete the call. That attempt is not sent again. `llm_call timeout` is logged. The user sees a short timeout sentence, and the interactive lane is free for the next message. One backup walk is still allowed when no tool from that iteration has run. ADR-0009 429/5xx retries are unchanged. **v1.0.10 Must**. No tag. Closes #448.
- **SenseVoice JSON `lang` `<|yue|>` is reported as Cantonese (#446):** sherpa-onnx v2.0.1 sets JSON `lang` to the bracket form (`<|yue|>`, `<|en|>`, and the other known tags) with the transcript in `text` and no language tag inside `text`. `sensevoice_reported_language` reads that form as the bare id. A JSON `lang` that is not yet canonical is scanned for a `<|tag|>`, then the rest of the output, instead of returning none. ADR-0066 is unchanged: `auto` still speaks only for `yue` and `en`. **v1.0.10 Must**. No tag. Closes #446.
- **PDF intake panic no longer sticks a Telegram chat (#442):** `pdf-extract` 0.12.1 unwraps `Content::decode` on `Parse(InvalidContentStream)`. That panic never reached the existing `[PDF processing failed: …]` reply, and the interactive TurnGate stayed `user=true` for the rest of the process, so later messages in that chat were only queued. A panicking extraction is now a failed extraction with that reply. A Telegram turn task releases its TurnGate hold on panic. `/stop` releases a stuck `user=true` gate as well as the queue. Statement PDFs are not hard-extracted when that persona already has an OCR / pdftotext path (`statement_ocr.py` or a file that mentions `pdftotext`); the agent turn runs that path instead. **v1.0.10 Must**. No tag. Closes #442.
- **Boot without `[openrouter]` when another provider is Active (#432):** A config with no `[openrouter]` table parses. An empty key is not synthesized into the provider list when another provider exists. Active OpenRouter with no key fails naming `[openrouter].api_key`. Closes #432. **Residual (docs, 2026-11-25, #438, ADR-0043):** optional or empty `[openrouter]` must not silently skip a configured `openrouter/…` chain entry at call time. A missing backup is named. No runtime in that docs amend.

### Changed
- **Fallback full work parity (docs, ADR-0029 / ADR-0043, 2026-11-25):** P1 / v1.0.10 Must. Main and fallback share tools, system/soul, memory/history, and the tool loop, including first turn, mid-loop, and agent/subagent invoke. Supersedes the #218/#220 omit-tools-first lock. A configured chain backup, including OpenCode→OpenRouter when `[openrouter]` is optional or empty, is registered and reachable; a missing backup is named. `secret:` resolves for `[openrouter]`, `[[provider]] type=openrouter`, and every `[[provider]]` type that documents `secret:` keys; a literal `secret:` is never sent as Bearer. Local/Ollama keeps tools first; omit is recovery only. Plain OpenCode 429 stays on Go. **No runtime.** No tag. Related to #438.

### Added
- **`/portal stop` tears down Tailscale Serve (#423):** `/portal stop` and `/portal@bot stop` are their own command. They do not start or reuse Serve. The command runs `tailscale serve reset` through the same CLI and socket discovery as `/portal`, including `$HOME/.local/state/tailscale/tailscaled.sock` when the default socket is absent. The MagicDNS HTTPS address stops serving the portal. RustFox stays up, the portal bind and port stay as configured, and Funnel is not used. If Serve is already down, the reply says it is already stopped. If Tailscale is not usable, the bot stays up and the reply says Serve could not be reset and how to check. A later `/portal` can start or reuse Serve again. The reply is an operator confirmation with no tappable portal URL. **v1.0.10 Should**. No tag. Closes #423.
- **Portal `/devices` connection status (#441):** The Devices page shows Online or Not connected beside each issued Device WS token. Online means an authenticated Device WS session is connected now. A token with no live authenticated session stays Not connected, including when the board has Wi-Fi or a socket that has not authenticated. The open page polls the device list and updates on connect or drop without a full reload. The status row does not show the device token or the portal token. Create, rotate, and revoke are unchanged. Devices stays its own System page. **v1.0.10 Should**. No tag. Closes #441.
- **`/portal` Tailscale Serve link (#400, ADR-0065 §7):** `/portal`, `/portal@bot`, and `/portal` with trailing tokens (including `tailscale`) share one handler. When Tailscale can serve, RustFox starts `tailscale serve` HTTPS to `127.0.0.1:<portal.port>` if Serve is not already up, then replies with one primary tappable MagicDNS HTTPS link (official Telegram `text_link`). An existing Serve config is reused. Funnel is never enabled. `/portal` does not run interactive login and does not hang the bot (hard probe/start cap). If Serve is unavailable and the bind can serve a LAN address, the reply is one tappable LAN URL. A loopback-only bind with no Serve keeps the ADR-0007 hint and does not invent a LAN URL. `127.0.0.1` and `0.0.0.0` are never the phone link. A Serve or Tailscale failure leaves the bot and Portal running. Settings / Network enroll is unchanged. When the default tailscaled socket is not usable, `/portal` passes `$HOME/.local/state/tailscale/tailscaled.sock` to every `tailscale` status and serve call with `--socket`. **v1.0.10 Must**. No tag. Closes #400.
- **Optional Qwen3 HK ASR (#414):** `[voice].engine` may be `qwen3-asr`. The default stays `sensevoice`. Portal Settings shows that control and a Qwen3 pack row. The official k2-fsa INT8 0.6B archive (`sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25`, 878702423 bytes, SHA-256 `393f8a14e2f5fb96746aaab342997a40641001fbd5bf9592a080a8329178ee96`) unpacks under `<home>/models/qwen3-asr` only after Apache-2.0 acceptance of the upstream Qwen3-ASR license. A missing LICENSE inside the tarball does not skip that gate, and a missing or declined pack does not stop the process. Telegram and device HTTP audio both use the configured engine through `transcribe_file`. The same `sherpa-onnx-offline` binary (or `stt_bin`) gets a Qwen3 argv and is not given SenseVoice flags. Verified on sherpa-onnx 2.0.1 (`--help` lists `--qwen3-asr-encoder`); a binary without that flag fails only the Qwen3 path. Thanks to joe2643, sennett-lau, and the Qwen base model. **v1.0.10 Should**; no tag. Closes #414.
- **Auto-resume incomplete scheduled tasks (#412, ADR-0067):** A scheduled timeout, max-iterations stop, or process restart continues from its transcript checkpoint without a Retry click. Resume runs at process start and on a 60-second restore tick (not the builtin `heartbeat` liveness cron, and not the hourly watchdog). The checkpoint is written after each completed tool. Max-iterations continue still gets a full iteration cap; timeout and process-restart continue keep the remaining budget. Unverified results stay a human gate. One scheduled task does not start a second run while that continue or a human gate is open. **v1.0.10 Must**; no tag. Closes #412.

### Changed
- **researcher pack: person-first, announcement-scoped research (#430):** `agents/researcher/AGENT.md` body rewritten so the pack cannot produce a technically-true but materially misleading brief. Adds a person-first checklist (subject statements, board/committee investigation, regulators and hearings, litigation, follow-up reporting, prior reporting) so a story is researched from the subject outward instead of from the announcement date outward. States that announcement silence is not a factual boundary: when at least five mainstream outlets including a wire service converge on a fact an 8-K or press release omits, the fact is reported with attribution and the omission itself is noted. Requires an explicit "found X, dropped because Y" line whenever a finding is cut, so a cut finding can no longer be filed as an excluded source. Adds a three-tier evidence grading (self-verified with raw check output / secondary report / found-but-unverified) and bans promoting tier 3 to tier 1. Bans constructing URLs from expectation (find the canonical URL, then confirm status plus title). Separates "N outlets share a headline" from "I read N articles". Marks vendor-published benchmarks as secondary. Requires contradictions to be reported on both sides with the unresolved marker, and bans picking a mid-point or the friendlier number. Adds an output contract (answer first, timeline table, key figures with tiers, contradictions, what I could not verify, what I dropped and why, tiered sources). Frontmatter, `tools:` list (10 entries), `skip_bootstrap`, and the name/description are byte-identical to before; `src/spawn_plan.rs` `tools_in_agent_md(include_str!(...))` is unaffected. AGENT.md 1,411 -> 5,637 bytes. No runtime change. Refs #430.

### Fixed
- **Portal POST /api/chat/threads empty-body check (CodeQL #64):** The handler already required an empty body or `{}` and returned 400 otherwise. It no longer parses the request as `serde_json::Value` to decide that. Invalid UTF-8 is rejected with 400 instead of being treated as empty. **v1.0.10 Should**; no tag.

## [1.0.9] — TBD

Release on main after `v1.0.8`. No tag in this commit.

This section covers the v1.0.9 milestone track, plus items already on this cut tree whose target was not v1.0.9. Those ship in this tag because they already landed on main. They are not new v1.0.9 Musts. Notes that were already in Unreleased at the v1.0.8 tag tip (`4c64f6f`) are recorded under [1.0.8], not here.

Headlines: Telegram Cantonese voice notes, schedule runs kept out of main chat, opt-in device WebSocket, SwitchBot tools, on-demand skill catalog, named `spawn_agents`, token prompt budget. Knowledge provenance and a separate ESP32 firmware repo are not in this headline.

### Added
- **Portal Settings English TTS pack row (#398, ADR-0063):** The Voice "Model packs" list shows a read-only `voiceDownload.ttsEnglish` row (`absent|downloading|ready|error`, optional message, badge), same as SenseVoice and Cantonese TTS. A missing or partial GET still defaults that pack. When voice is on and spoken replies are on, the fail-soft banner also names an absent or error English pack. English and zh-HK copy describe spoken replies for Cantonese and English. The Settings page reads `editable.voiceEnabled`, `voiceLanguages`, `voiceTts`, and top-level `voiceDownload` (there is no nested `voice` on GET), so a hard reload shows the live toggle, languages, and pack status. Runtime download, pack pins, and `sendVoice` are unchanged. **v1.0.9 Must**; no tag. Closes #398.
- **Portal Chat 「開新對話」 (#396):** `POST /api/chat/threads` archives the current web conversation when it has visible messages and opens a fresh active one. An empty active thread is a no-op (`created: false`). A generation in progress returns `409 chat_in_progress` and does not archive. `GET /api/chat/threads` lists that user's web threads, active first, then archived by stored `conversations.updated_at`. `GET /api/chat/history?conversationId=` reads one owned web thread, including archived, without unarchiving and without changing `load_messages` (the agent pack still skips archived ids). Send and cancel stay on the single active thread with `{text}` only. The Chat sidebar control is 「開新對話」 / “New conversation”; an archived thread is read-only. Telegram `/clear` is unchanged. **v1.0.9 Must**; no tag. Closes #396.
- **Portal Settings Voice section (#386, ADR-0063):** Settings panel for Telegram voice: enable, language multi-select, TTS toggle, and read-only pack download status. Sends `voiceEnabled`, `voiceLanguages`, and `voiceTts` through the Settings PATCH whitelist. Closes #386.
- **Portal Voice Settings runtime (ADR-0063, #385; Soft Soft parallel):** `[voice].enabled` gates Telegram STT and TTS (absent means on). `languages` is a multi-select from `yue, zh, en, ja, ko` (default **yue+en**, CLI `auto`; one id stays that flag; empty or unknown is rejected). Legacy `language` stays a one-id selection until Settings overwrites it. Settings GET/PATCH whitelist: `voiceEnabled`, `voiceLanguages`, `voiceTts`, read-only `voiceDownload` (`absent|downloading|ready|error` plus a short message). Backup `config.toml`. The save hot-reloads the Telegram path (not `restartRequired`). `enabled: true` ensures the SenseVoice pack under `<home>/models/sensevoice`; `tts: true` ensures Cantonese `vits-cantonese-hf-xiaomaiiwn` and the local English Piper pack **`vits-piper-en_US-lessac-medium`** at `<home>/models/tts-english` (sherpa-onnx TTS models, not cloud TTS). A failed or in-progress download does not fail the save or crash the process. `sendVoice` runs for a voice-origin reply when enabled, `tts`, and the spoken language is **yue or en** (CLI `yue`/`en`, or `auto` with SenseVoice `yue`/`en`). **zh / ja / ko** and unresolved `auto` stay text-only. OpenRouter STT stays off this whitelist. No sherpa or ffmpeg install. ADR-0063's English amend stays on #383 (tip squash HOLD); this change does not add a second ADR file. **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #385.
- **Cantonese TTS model pin (#364):** Pin `csukuangfj/vits-cantonese-hf-xiaomaiiwn` under `tts-cantonese/` with a `model.onnx` symlink, pass `--tts-rule-fsts` when `rule.fst` exists, and document the sherpa-onnx with-TTS binary. `[voice].tts` stays off by default. Closes #364.
- **Provenance on knowledge (ADR-0061, #336):** `knowledge.evidence` stores JSON `{kind, ref, captured_at}` or an array of those. Kinds are `run`, `conversation`, `file`, `url`, `dream`, and `unknown`. Existing `source` stays. Startup backfill writes `unknown`, or `file` when `source` already looks like a filename (no invented run, message, URL, or timestamp). `remember` takes an optional `evidence` argument; omitting it stores `unknown`, which `recall` and `search_memory` show as `⚠️ 無來源`. An update with no new `source` leaves the stored filename in place. `file_processor` writes `kind=file`. Portal memory JSON and the Memory page show the same evidence line. Instance `dream-cycle` §D1 and `memory-snapshot.sh` are not in this repo (follow-up: merge evidence arrays / include the column in a named-column dump). **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #336.
- **On-demand skill catalog (ADR-0060, #332):** `# Available Skills` is the skill name, a short trigger, and one `Load with: read_skill_file(skill_name=…, relative_path="SKILL.md")`. Optional frontmatter `trigger:` is that catalog line; otherwise the description is truncated to 24 UTF-8 bytes for the catalog only. A description or trigger that already contains `Load with:` is not given a second copy. The full `SKILL.md` body stays out of the system prompt. `Skill.description` stays complete for the portal. An 83-skill fixture of maxed lines is 12,260 bytes (budget 12 KiB). The old ~6.8KB / 80-byte floor left out the tool clause. Subagent and agent lines are unchanged. **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #332.
- **`read_skill_file` offset/limit (#337):** Optional 1-based `offset` and `limit` return a line slice prefixed with `[path lines X-Y of N]`. Omitting both still returns the whole file. Closes #337.
- **Telegram Cantonese voice notes (ADR-0058, #349):** Voice notes are downloaded and transcribed locally with **SenseVoice** (`sherpa-onnx-offline`, language `yue`) into `[Voice note]:` plus the transcript on the interactive TurnGate. A voice-only note that cannot be transcribed gets an honest clarify instead of a silent drop. OpenRouter `POST /audio/transcriptions` runs only when `[voice].openrouter_stt = true` (default false). TTS is off unless `[voice].tts = true`. #363 limits that spoken copy to voice-origin replies (text is still sent; typed chat is not spoken). The ASR library does not download Telegram files and is not wired to Device WS / ESP32. Model binaries are not in CI; tests mock the CLI. Soft = unit and Telegram injector fixtures with a mocked sherpa CLI; no tag. Closes #349.
- **SwitchBot Open API connector (#352, ADR-0057):** builtin tools `switchbot_list_devices`, `switchbot_get_status`, `switchbot_command`, `switchbot_list_scenes`, and `switchbot_execute_scene` on the ToolRegistry. Every request to `https://api.switch-bot.com` sends v1.1 HMAC-SHA256 `sign` over `token + t + nonce`. Portal Settings: Enable + Token + Secret (masked). Vault names `switchbot.api_token` and `switchbot.api_secret`; `config.toml` keeps `secret:` refs and `enabled` only. Tools stay off until enabled and both values resolve. API errors come back as plain language for the model. `env:NAME` is an advanced config override, not a Settings prompt. Closes #352.
- **ADR-0058 Telegram Cantonese STT + TTS (docs, Product R1 ACCEPT 2026-11-02):** Accepted Product lock for v1.0.9 Must (#349) — software Telegram Voice-note local-first STT (Cantonese) + config-gated dual TTS; distinct from Device WS (#351) / ESP32 path B (#353). **Soft N/A** (docs-only); no runtime change. Refs #349.
- **Device WebSocket channel (ADR-0056, #351):** Opt-in `[device_ws] enabled` (default false) shares the portal Axum bind and port. `GET /api/device/v1/ws` speaks JSON text only (`auth`, `user_text`, `ping`, `device_hello` → `assistant_text`, `device_ack`, `pong`, `error`). Authenticated turns enter the owner interactive TurnGate (same primary chat; `device_id` / room / firmware on the turn). Per-device tokens are not the portal login: Settings → Devices create / rotate / revoke, plaintext shown once, SHA-256 stored in SQLite and SecretStore. Revoked tokens are rejected. No anonymous socket. If only `device_ws` is on, the process serves that API and not the SPA. Loopback / Tailscale / LAN; bare public WebSocket is not recommended; TLS stays on an external proxy. SwitchBot (#352) and ESP32 firmware (#353) are not in this change. Closes #351.
- **ADR-0056 device WebSocket channel + ADR-0057 SwitchBot Open API connector (docs, Product 2026-11-02):** Accepted Product locks for v1.0.9 Must candidates — opt-in `[device_ws]` JSON duplex at `/api/device/v1/ws` (device adapter into interactive lane; ESP32 client in separate repo) and builtin `switchbot_*` tools with Portal Settings secrets. The device-socket runtime is the #351 entry above. Connector runtime is the SwitchBot entry above. ESP32 is not in either runtime change.
- **rustfox-esp32-c6 client prototype (#353, ADR-0056):** Separate repo `chinkan/rustfox-esp32-c6` bootstrapped as the path B Device WS text client (ADR-0056 contract). This is not a firmware change in the RustFox tree. Does not block the v1.0.9 tag. Closes #353.

### Changed
- **Named `spawn_agents` loads the pack (#375, ADR-0062):** A task `agent` or `name` that resolves (agents, then skills, then bots) loads that pack and its tool whitelist, capped by the parent's tools, with the same depth, cycle, and stack key as `invoke_agent`. An unknown name is an error and does not fall back to the ad-hoc `write_file` / `execute_command` set. Omitting the name keeps ad-hoc spawn (`system_prompt` required). A named spawn does not require `system_prompt`; a caller `system_prompt` does not replace the pack. Seat←run still uses the real agent name. **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #375.
- **Voice-origin replies (#363, amends ADR-0058):** After code STT succeeds, that Telegram turn is voice-origin. The model gets a voice-mode instruction (default Cantonese 「你而家用語音回覆：答案要短、口語、適合直接講出嚟；唔好長篇工具報告。」; Latin-only soul/user text uses the English adaptation) and answers in short spoken text. STT and TTS stay in `asr` and `telegram_voice`. A normal transcript does not ask the model to shell out or write code for transcription or synthesis. When `[voice].tts` is true, code TTS sends `sendVoice` as well as the text copy, and only for that voice-origin reply. Typed chat does not `sendVoice`. No tag. Closes #363.

### Fixed
- **Prompt budget uses tokens (#376, amends ADR-0003 Q3):** `prepare_messages_for_llm` Tier 1, Tier 2, and the hard cap compare `estimate_tokens` to `context_window` (same metric as Tier 3). The fixed `PROMPT_HARD_CAP_BYTES` (100_000) is retired; the cap is `PROMPT_HARD_CAP_PCT` (0.90) × the window. The hard-cap marker is `★ earlier conversation dropped — prompt hard-cap truncation ★`. Summary failure still defers with its own log line and does not truncate. Protected tail unchanged. **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #376.
- **Schedule runs stay out of the main chat context (#369, ADR-0059):** A scheduled turn loads a fresh conversation and does not read prior interactive chat. The prompt and the result are not written into that chat. An interactive prompt with no reply-quote does not include `[schedule:{id}]` bodies, including rows already stored. Reply-quoting the schedule Telegram message injects that result for the current turn (ADR-0048 / #358). Telegram notify and the human-gate stay. Inbound during a schedule stays on the interactive lane (ADR-0052). `scheduled_task_runs` and portal task history stay the audit. Checkpoint resume (ADR-0054) is unchanged. **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #369.
- **SenseVoice v2 stdout JSON (#367):** `parse_sensevoice_output` treats sherpa-onnx v2 stdout JSON as the transcript and ignores path-only lines before `----`, so TurnGate gets the transcript instead of a WAV path. Closes #367.
- **IterationStall Retry gets a full iteration budget (#360):** Human Retry (slash or inline) of a max-iterations / IterationStall checkpoint continues the saved transcript with a fresh `[agent].max_iterations` budget. Timeout and guard-rewrite checkpoints still continue with `max(cap − used, 1)`. The gate, the run reason, and the max-iterations reply show used, remaining, and cap. Default `max_iterations` stays 25. Amends ADR-0054 Decision 4. **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #360.
- **Soul file prompt keeps recent lessons (#347, ADR-0055):** `build_system_context` no longer head-truncates `SOUL.md`, `AGENTS.md`, and `USER.md` at 8,000 characters. A file that fits is injected whole (a short SOUL stays complete). Over budget, the window is the preamble (at most 25%, identity and standing preferences) plus the most recent `##` sections, assembled in file order. A file with no `##` headings uses the first 25% and last 75% of the same budget. The budget is not raised, and older sections are not nested-summarized. `update_soul_file` still writes (100KB per call unchanged) and warns when the new text falls outside that window or the file exceeds 200,000 characters or 200 sections, telling the agent to consolidate or replace. Persona soul paths are unchanged. **SOFT_BLOCKS_v1.0.8=NO**; no tag. Closes #347.
- **Telegram reply quote for bubbles we sent (#358):** After a user-visible assistant send settles, store `(chat_id, message_id) → text`. An inbound reply that would otherwise be `[Reply to bot msg N: unavailable]` uses that body, then the update's outer quote. Streaming drafts and the Thinking placeholder are not stored — only the final bubbles after delete/resend. ADR-0048 templates are unchanged; a miss still says unavailable. Teloxide 0.13 drops `rich_message`, so live updates do not flatten rich blocks (the flattener is unit-tested). Soft = unit + injector fixture; **SOFT_BLOCKS_v1.0.9=NO**; no tag. Closes #358.
- **dream-cycle Phase M (#334):** Closed as a fox-home skill fix. The `dream-cycle` skill writes the journal skeleton first (M1a), so a mid-run cap still leaves a journal. Not a RustFox monorepo runtime change. Closes #334.

### Already on this tree (not new v1.0.9 Musts)

Packaging note: these were already on main. Their target is not the v1.0.9 milestone (#391 ADR-0065 docs, #394 Official MCP Registry, #401 / #403 Portal phone layout, #404 / #406 Telegram Silent, #384 structured handoff compaction, #320 rustls 0.23.46, #407 / #408 / #409 / #410 ESP32 HTTP audio). They ship in this tag because they landed on main. They are not new v1.0.9 Musts. Portal phone layout and Telegram Silent are v1.0.10 Musts and do not block the v1.0.9 tag. ESP32 notes here are the RustFox-side HTTP audio already on this tree; firmware stays in rustfox-esp32-c6. ADR-0066 docs entries that say “No runtime” describe those docs commits; the HTTP audio routes are the device HTTP audio bullet (runtime PR #410). This cut does not include #400 (`/portal` Tailscale serve).

- **ADR-0065 Portal Tailscale Settings + Serve (docs, Product Soft Soft lock Soft ACCEPT Soft Path A 2026-11-09):** v1.0.10 Soft parallel. Settings → Tailscale enrolls OS `tailscaled` and `tailscale serve` HTTPS to `127.0.0.1:<portal.port>`. Funnel stays off. Portal bind stays loopback. Missing `tailscaled` or a Serve failure leaves the bot and Portal running and surfaces the error in Settings with a link to `docs/portal-access.md`. Settings and `/portal` show the MagicDNS Serve HTTPS URL when Serve is up. One node per host; the same Serve target covers the SPA and `/api/device/v1/ws`. Amends ADR-0007: Settings may wrap CLI/LocalAPI for enroll + Serve only; no public tunnel. Manual install stays in the runbook. Does **not** block v1.0.9. **No runtime.** No tag. Closes #390. Landed as #391.
- **Official MCP Registry (#394):** Portal `/mcp` searches and installs from the Official MCP Registry through a portal proxy (`/v0.1`, `version=latest`). Short queries are rejected locally. An upstream failure returns 502 and leaves the portal up. Install drafts use the existing Custom upsert, including required non-secret headers. Amends ADR-0041 and ADR-0006. Not a v1.0.9 Must.
- **Portal phone layout (#401):** On a phone viewport (about 375–430 CSS px; breakpoint 767px), navigation, Chat, and Settings stay operable. The shell and Chat stop using the desktop two-column tracks (`232px` and `250px`) and use one column instead. Navigation opens from a menu so the main pane is not squeezed off-screen. The viewport meta tag is unchanged. **v1.0.10 Must**; does not block the v1.0.9 tag. No tag. Closes #401. Same change as #403.
- **Telegram `/verbose` Silent posts no tool feedback (#404, amends ADR-0002):** Per-chat Silent is the same Telegram quietness as `fully_silent`: no `⏳ Thinking...`, Working, `Running:`, completed tool bubble, or post-then-delete tool UI. The final assistant text and `sendVoice` still post; Typing may stay. `fully_silent = true` still forces that quietness when the stored mode is Minimal or Verbose. `/verbose` may still cycle the stored mode and send the confirmation. When a Silent turn starts, the bot sets `setMessageReaction` 👀 on the accepted user message (the same emoji as the mid-run steer ack, no new text bubble) and clears that 👀, including any mid-run steer 👀 accepted into the same turn, when the turn completes (final reply / `sendVoice`, or cancel / error). A `setMessageReaction` failure is a warning and the turn continues. `/verbose` confirmations, queue-full refusals, and other commands that do not start a model turn stay text and do not get 👀. Minimal, Verbose, and Portal Chat tool UI are unchanged. **v1.0.10 Must**; does not block the v1.0.9 tag. No tag. Closes #404. Same change as #406.
- **Structured handoff compaction (#384, ADR-0064, amends ADR-0003 Q2):** Tier-3 compact prunes tool results on the summarized range, then extends one seven-section handoff in place (Goal, Constraints & Preferences, Progress with Done / In Progress / Blocked, Key Decisions, Relevant Files, Next Steps, Critical Context). The ≤300-word blind extend prompt is gone. The summarizer sees tool-call name, arguments, and tool results, including tool_calls-only turns. Opaque ids dropped by the model are copied back. `apply_summary_layer` stores that one document instead of concatenating layers. The old `## STATE` summary prompt and recovery hint match this schema. Protected tail, USER.md flush, defer-on-summary-fail, and `PROMPT_HARD_CAP_PCT` 0.90 are unchanged. Ownership stays ADR-0051 Option A. Nightly `memory/summarizer.rs` is out of scope. No UI. **SOFT_BLOCKS_v1.0.10=NO**; no tag. Closes #384.
- **rustls 0.23.46 (#320):** `Cargo.lock` only: rustls 0.23.45 → 0.23.46 (Dependabot alerts #17–#20). Not a v1.0.9 Must.
- **ADR-0066 ESP32 off-device STT and HTTP audio (docs, Product contract ACCEPT 2026-11-12, path B):** Should / Soft parallel. The ESP32-C6 captures and plays audio; RustFox transcribes with SenseVoice (`SenseVoiceCli` / `transcribe_file`, language `auto`) and returns 16 kHz mono PCM (s16le). After press-and-hold release the board uploads a 16 kHz mono WAV to `POST /api/device/v1/audio` with the Device WS Bearer token. The transcript enters the owner primary interactive TurnGate as `user_text`. TTS is a JSON text `assistant_audio` frame plus `GET /api/device/v1/audio/{id}`. Device WS stays JSON text; binary frames stay out. Not the Telegram `getFile` / `sendVoice` path. Amends ADR-0056 Decision 6. Firmware (logo, touch, I2S, press-and-hold) stays in rustfox-esp32-c6. Does **not** block v1.0.9. **No runtime.** No tag. Related to #407 and rustfox-esp32-c6#2. Docs PR #408.
- **ADR-0066 Accepted (docs, Product tip Final ACCEPT 2026-11-12):** Status moves from Proposed to Accepted at the #408 tip (`a0f3b9b`). ADR-0058 Decision 1 points Device WS JSON text frames at ADR-0056 Decision 5, and ESP32 audio at ADR-0066. Telegram behaviour is unchanged. Does **not** block v1.0.9. **No runtime.** No tag. Related to #407 and rustfox-esp32-c6#2. Docs PR #409.
- **ESP32 device HTTP audio (ADR-0066, #407):** Authenticated `POST /api/device/v1/audio` on the portal bind accepts one 16 kHz mono WAV (`Content-Type: audio/wav`; HTTP chunked transfer encoding is allowed, with no chunk-index protocol) using the Device WS Bearer token. SenseVoice (`SenseVoiceCli` / `transcribe_file`, language `auto`) transcribes it and the transcript enters the owner primary interactive TurnGate as `user_text` (not a Telegram voice note, not voice-origin). The text reply is still `assistant_text`. Spoken `yue` or `en` from the shared local TTS library also sends a JSON text `assistant_audio` frame, and `GET /api/device/v1/audio/{id}` returns 16 kHz mono PCM s16le (`application/octet-stream`) for that device token. Other languages stay `assistant_text` only. Reply length is not capped. If the uploader's Device WS socket is gone before `assistant_audio`, the owner turn keeps the text and PCM is not queued. Device WS stays JSON text; binary frames stay rejected. Not the Telegram `getFile` / `sendVoice` / `plan_reply_delivery` path. Loopback / Tailscale / trusted LAN (ADR-0056 Decision 7). Routes exist when `[device_ws]` is on, including the headless API-only process. Firmware stays in rustfox-esp32-c6. Does **not** block v1.0.9. No tag. Closes #407. Related to rustfox-esp32-c6#2. Does not close #353. Runtime PR #410.

### Dependencies

Landed on main after the v1.0.8 tag. Not a v1.0.9 Must.

- **zip >= 9.0.5 (Dependabot #21–#25, GHSA-m665-v7pm-7grj / CVE-2026-115905):** Resolved `zip` leaves 6.0.0 (`self_update` 0.44) and 8.6.0 (`docx-rs` 0.4.22). `self_update` 0.44 → 1.3.3 (`zip ^9`; `compression-flate2` renamed `compression-tar-gz`; TLS stays native-tls; release status uses `is_updated`). crates.io `docx-rs` 0.4.22 still requires `zip ^8.6.0`, so `[patch.crates-io]` pins upstream `ad7fede` (zip 9 port) and a direct `zip` 9.0.5 floor blocks 9.0.0–9.0.4. Soft N/A; 唔 tag.

### Known limitations

- Windows binaries in this release are not code-signed yet. On Windows with
  Smart App Control turned on, the unsigned `rustfox.exe` cannot be opened and
  there is no "Run anyway" option. Please wait for a signed release (#198); we
  do not recommend turning Smart App Control off. Advanced users can build
  RustFox themselves on a machine without Smart App Control. Code signing
  (#198) remains deferred and does not block this release.
- If Windows SmartScreen shows "Windows protected your PC", click "More info",
  then "Run anyway".

## [1.0.8] — TBD

Bug-fix release on main after `v1.0.7`. Headline: stash-exe + kill-all before selfupgrade re-register (#303/#304). No tag in this commit.

Packaging note: bare-`rustfox` Unix tar + `compression-zip-deflate` (#301/#302) already shipped on **1.0.7** / main — not re-claimed as a 1.0.8 feature.

Also on the v1.0.8 tag tree (Unreleased at tag tip `4c64f6f`). Not 1.0.9 changes.

### Added
- **Same-day scheduled run progress (#331, ADR-0054):** `{workspace}/_runs/<task_id>-YYYY-MM-DD.json` (task timezone calendar day). The next fresh run of that task the same day is told to continue from `next_phase` and not redo completed work. Timeout, max-iterations, guard rewrite, and other unverified stops update the file and keep phases already on disk. A verified completion or an explicit hard failure deletes it. A transient provider error leaves it unchanged. Does not read `.plans/` and does not raise `max_iterations`. **SOFT_BLOCKS_v1.0.8=NO**; no tag.
- **ADR-0051 compaction ownership Option A + target harness (docs, Kan 2026-10-28):** Accepted Product lock — RustFox always owns compact for all Active peers (no OpenCode skip); future local OpenCode harness must disable `compaction.auto` (no dual-enable); target pack = system + history since `/clear` + current ask; overflow summary carries status/context/pending/next + user-visible compacting (impl follow-on); invariants align #326/#327 (`protected_tail_start` never past `last_user`; no mid-loop system-only / ask dropped). Cold-intro removal (W1 ∪ W2 + CONTINUITY_LIGHT) only after harness verified — sequencing P0 → harness parity → demotion (separate issue). Amends ADR-0003 pointer; notes ADR-0043 continuity + ADR-0045 demotion. **Soft N/A** (docs-only); **Soft Portal Soft N/A**; no Telegram Soft; **SOFT_BLOCKS_v1.0.8=NO**; no tag; do not self-squash. Refs #326 / #327. No runtime change.
- **ADR-0045 post-clarify lost-context / W2++ (docs, Refs #315 / #316):** thin Accepted amend — Decision #315 locks; Soft N/A for docs; Soft after Phase 2; SOFT_BLOCKS_v1.0.8 NO. Runtime in Fixed below.
- **ADR-0050 game-office expand (docs, Refs #313):** thin Accepted amend — game-office feel; idle=roam; busy→desk; name-deterministic fox variants (foxes only, not humans); Reduce motion / Disable office animations stop roam; Soft = Portal web after #313 tip squash; not v1.0.8; seat←run honesty unchanged. No runtime change.
- **Portal seat←run signal / API honesty (#309, ADR-0050 Decision 8 Dev slice):** `GET /api/agents` marks main `running` from `is_processing` and definition seats `running` only when an in-flight `invoke_agent` / tagged `spawn_agents` name is held in a lightweight in-process refcount flag (cleared on completion/cancel). Rows carry `live_signal` + `definition_only` so clients never fake busy. Pixel office UI is a follow-up. Soft = unit/portal API; no Telegram Soft; does not block v1.0.8 Soft/tag. Refs #309.

### Changed
- **MCP client (`rmcp`) `2.1`/`2.2` → `3.7`:** Dependabot major bump (Supersedes #178). Features unchanged (`client`, `transport-child-process`, `transport-io`, `transport-streamable-http-client-reqwest`). Call sites in `src/mcp.rs` compile against 3.7 without source edits (`CallToolRequestParams`, `ContentBlock`, `RunningService`, `serve`, transport builders). Soft N/A (Cargo-only; no runtime behavior change expected); Soft fixtures if live MCP paths regress. **SOFT_BLOCKS_v1.0.8=NO**; no tag.

### Fixed
- **Self-upgrade release re-register ENOENT (#303/#304):** stash absolute exe before `self_replace`; re-register/`install` and foreground restart use the stashed path (do not re-call `current_exe()` after replace). Before re-register: stop (when safe) + kill-all leftovers for the same fox-home (ADR-0046). ADR-0030 Accepted delta. Soft required; **no tag**. Closes #303.
- Upgrading **from** a pre-stash **1.0.7** release binary may still Telegram-fail on the **first** `/selfupgrade release` (stale `current_exe` ENOENT after replace). After that replace, run **`rustfox install` once** manually; subsequent upgrades use the stash path.
- **Scheduler `next_run_at` advances after each fire (#335):** after a recurring run is finalized (`update_run`), the following occurrence is written with that task's cron and its own timezone (`UTC` and `Asia/Hong_Kong` stay distinct; fire times are not unified). Startup recomputes active recurring rows so a restart does not keep the stale column. A past or unparseable value is a drift warning only and does not mark the task stopped. Portal still shows the field. Soft = unit fixtures; **SOFT_BLOCKS_v1.0.8=NO**; no tag. Closes #335.
- **Transcript checkpoint on max-iterations and guard rewrite (#331, ADR-0054):** Those human-gates call `checkpoints.save` with the in-flight transcript (messages, iteration, dangling tool ids), same as the wall-clock timeout gate. Retry continues when the row exists; failed-twice and other gates without a row stay full replay. Continue budget is still `max(max_iterations - iteration, 1)` — the cap is not raised. **SOFT_BLOCKS_v1.0.8=NO**; no tag. Closes #331.
- **Anti cold-intro W2+++ lost-inbound phrase widen (#324):** add `冇接到` / `冇接到內容` to `has_lost_context_signal` (+ cheap greeting `Fox 在` / `在度`). Covers live MAIN FN (LangSmith d958e9dc) menu+冇接到; parenthetical-only ship remains C1 on `is_capability_cold_intro` (honesty residual Product-parked). Soft = fixtures + Soft TG QA/QA2 after tip squash; **SOFT_BLOCKS_v1.0.8=NO**; no tag; not v1.0.8 Soft gate. Closes #324.
- **Inbound chat during a scheduled run stays on the interactive lane (#338):** `TurnGate` keeps a scheduled lane and an interactive lane on the same session key. A Telegram message while a schedule is running starts (or continues) the interactive turn immediately. It is not held until the job finishes and it is not a steer into the schedule loop. Steer/queue (👀) applies only when the interactive lane is already busy. The schedule still waits to *start* until that lane is idle. Cancel tokens are per lane, so a schedule timeout does not cancel the interactive turn and an interactive turn ending does not clear the schedule token. Amends ADR-0020 / #275 and the timeout cancel target in ADR-0024. Closes #338.
- **Scheduler false `completed` on guard rewrites and no-op replies (#330 / #333):** A scheduled run is `completed` only when the reply is a real result, or when `expected_artifact` matches a fresh file (`mtime` within `artifact_grace_secs`, default 900, never tighter than 300). Guard rewrites (`cold_intro_clarify`, `lost_context_clarify`, `meta_filler_abort`) and short clarify/menu replies with no artifact proof are `failed` and take the manual dead-letter gate (`enqueue_manual` / `mark_awaiting_user`, `UnverifiedResult`), not auto re-fire. `expected_artifact` NULL keeps the previous path for ordinary replies, including legitimately short ones. Interactive chat still shows the rewritten text. Threads API verification is parked. No backfill of live task globs. Soft = unit fixtures; **SOFT_BLOCKS_v1.0.8=NO**; no tag. Closes #330. Closes #333.
- **Protected tail keeps current ask mid-turn (#326):** `protected_tail_start` never advances past `last_user`, so post-ask tool pairs stay in the protected active exchange. Mid-turn `prepare_messages_for_llm` hard-cap (`PROMPT_HARD_CAP_BYTES`) can no longer drop the current user ask from the LLM view when huge tool traffic follows it. Soft Portal Soft N/A (Rust-only); Soft QA Soft after tip squash; **SOFT_BLOCKS_v1.0.8=NO**; no tag. Closes #326.
- **Config path containment for CodeQL path-injection (#28):** `Config::load` now runs paths through `sanitize_config_path` — reject `..`, canonicalize, and require the resolved file stay under its parent directory (blocks symlink escape). Portal still only writes TOML to the boot-resolved `PortalState.config_path` (no HTTP body sets the path). Soft N/A (security hardening / CodeQL); **SOFT_BLOCKS_v1.0.8=NO**; no tag. Refs CodeQL alert #28.
- **Post–empty-progress lost-context guard + W2++ (ADR-0045 / #315):** W2++ adds `訊息係空` and `掉失`/`掉失咗` to the lost-context matcher. After empty-progress force-clarify (arm+nudge), FinalResponse that still claims lost-context / empty inbound — **with or without** ≥2 capability menu lines — rewrites to honest clarify (closes C1 hole where menu-reject regen ships lost-context alone). Shared Active FinalResponse path. Soft = fixtures + Soft TG QA/QA2 after tip squash; tip match MAIN `13714ff`+; **SOFT_BLOCKS_v1.0.8=NO**; no tag; not v1.0.8 Soft gate. Closes #315.
- **Short meta-token FinalResponse abort→clarify (ADR-0045 / #298):** on the shared Active FinalResponse path, allowlist stubs (`{Output, Emit, Final, Write, Ok}` + optional `.`) — single stub or ≥3-line/alternating streak — abort to the empty-progress-family clarify (no silent drop; no MCP/DeepSeek internals). Benign short substantive answers still FinalResponse; empty-progress path unchanged. Soft = fixtures + Soft TG QA/QA2 later; **no tag**; not v1.0.8. Closes #298.
- **OpenCode / OpenAI-compat DSML strip+recover (#307):** when DeepSeek DSML (or Kimi) tool markup lands in `content` with empty `tool_calls`, recover into `tool_calls` or strip closers-only / residual tags so FinalResponse never posts raw DSML to Telegram. Mirrors OpenRouter kimi parse on the Active OpenCode Go path. Soft = unit fixtures only; no TG Soft; no tag. Closes #307.

### Known limitations

- Windows binaries in this release are not code-signed yet. On Windows with
  Smart App Control turned on, the unsigned `rustfox.exe` cannot be opened and
  there is no "Run anyway" option. Please wait for a signed release (#198); we
  do not recommend turning Smart App Control off. Advanced users can build
  RustFox themselves on a machine without Smart App Control. Code signing
  (#198) remains deferred and does not block this release.
- If Windows SmartScreen shows "Windows protected your PC", click "More info",
  then "Run anyway".

## [1.0.7] — TBD

Release on main after `v1.0.6`. Headline: xAI + OpenCode Active peers, MCP Settings, scheduler timeout continue, single-instance flock. No tag in this commit.

### Added
- **Telegram inbound Reply-to → Active (ADR-0048, #295):** compose `reply_to_message` quote into one Active user message before TurnGate; QueuedInput / SQLite share the composed text; no new schema. Closes #295.
- **OpenCode Active peer Go DeepSeek (ADR-0043, #267):** OpenCode as selectable Active peer (Direction D); Leave-Go on HTTP 402 or 429+GoUsageLimitError/Policy (not plain short 429); `reasoning_content` echo when present; detect-only typed error / no silent hop when peer unset. Closes #267.
- **ADR-0049 rustfox-docs end-user content IA (docs):** Accepted IA for end-user / self-hoster pages on `rustfox-docs` (plain language; Decision 11: no ADR body hyperlinks on end-user pages). ADR-0047 Decision 10 allows Starlight-compatible Mermaid on the docs site. No RustFox runtime change. Refs #296, #297.
- **Single-instance flock + safe `--version` (ADR-0046, #289):** on normal bot start (bare / `run` / systemd ExecStart) acquire an exclusive flock on `{fox-home}/rustfox.lock`; second start same home fail-fast; different `RUSTFOX_HOME` OK. `status` / `restart` / `stop` / `install` / `--setup` do not hold the bot lock. `--version` / `-V` print `CARGO_PKG_VERSION` and exit 0 before bot/scheduler/lock. Kill-all-before-upgrade remains required (flock is a belt). Closes #289.
- **ADR-0047 Starlight docs site `rustfox-docs` (docs):** Accepted Product-lock GO 2026-10-27 — separate repo `chinkan/rustfox-docs`, GH Pages `https://chinkan.github.io/rustfox-docs/` (no custom domain); Astro 7 + Starlight 0.42.x + `starlight-llms-txt` + community `starlight-versions` (pin; early-dev risk); MVP EN Getting started / Install / Build / Usage / Upgrade & selfupgrade + llms.txt; Upgrade links ADR-0030 + ADR-0046/#289 (kill-all same fox-home; ban bare/`--version` probe until flock+safe `--version`); ADRs stay in RustFox `docs/adr/`; main README pointer when site live (separate). This PR does not create the docs repo or implement the site. No runtime change.
- **ADR-0046 single-instance flock + `--version` (docs):** records flock + `--version` decision; README + GUIDE self-upgrade (ADR-0030) and ops safe-upgrade notes; Refs #289. **No runtime change.**
- **xAI Active peer (ADR-0044, #266):** `ProviderType::Xai` → direct `https://api.x.ai/v1` OpenAI-compat Chat Completions (Bearer). Full Active peer (default_provider, chat + tool loop, scheduler). Default model `grok-4.7`. SecretStore `secret:xai.api_key` + Settings masked field; wizard does not force-ask. Misconfigured → typed `XaiMisconfiguredError` (no silent hop). Telegram `/models` + backend peer; no portal/wizard large UI redesign. Default fallback chain unchanged. Parallel to OpenCode Active (ADR-0043). Closes #266.
- **OpenCode detect-only (ADR-0043 Phase 1, #259):** `ProviderType::OpenCode`; GET `/api/opencode/status` on wizard (public) + portal (session) with `{state,model_count,models,message}` (`absent` / `no_creds` / `ready`); `opencode models`/`auth` always `--pure`; longest-prefix `resolve_model` + aliases so `opencode-go/…` does not silent-hop; chat/Active → typed `OpenCodeDetectOnlyError` (no fallback walk). Not selectable as Active; no peer chat. Closes #259.
- **Wizard optional Exa one-tap + Telegram stub offer (ADR-0042, #256):** web setup wizard adds a skippable Exa-only page (keyless + privacy consent) after core fields; Enable writes the same `[[mcp_servers]]` Exa row + `privacy_accepted_at` as Settings (persist-only during setup). Skip/re-run without Enable leaves Exa off. Thin CLI still asks no MCP. When Exa is off, `web_search` stub stays; Telegram shows Enable / No thanks once per conversation. Soft 429 unchanged. Settings MCP chrome untouched. Closes #256.
- **ADR-0042 setup wizard optional Exa one-tap (docs):** records the Exa-only keyless+consent wizard page decision; amends ADR-0041 / ADR-0023 and GLOSSARY Built-in MCP. Refs #256. No runtime change.
- **Portal Settings MCP chrome (ADR-0041, #172):** Settings SPA section for Exa/Jina presets + Custom HTTP form (enable/disable hot reload, Exa privacy + x-api-key, Jina Bearer, header map, delete custom only). Wires `GET/PUT/DELETE/enable|disable` portal MCP routes from the backend half; replaces name-only `mcpServers` badges under Secrets. i18n en + zh-HK.
- **MCP presets + custom HTTP headers (ADR-0041, #172):** `McpServerConfig.headers` + `env:NAME` / `secret:NAME` Bearer; plaintext MCP credentials migrate-and-scrub on load; Exa + Jina presets (Exa keeps ADR-0023 pin/consent/`web_search` stub/soft 429/`x-api-key`); per-server hot connect/disconnect; portal API `GET/PUT/DELETE /api/settings/mcp…` + presets catalog. Settings chrome (SPA form) may land in a RustFox UI follow-up. Amends ADR-0023.
- **Scheduler timeout transcript continue (ADR-0039, #240 Slice B):** on wall-clock timeout human-gate only, persist transcript checkpoint (messages + tool results + iteration + dangling tool ids) in SQLite keyed by queue id; same Retry (inline + `/retry`) → continue if checkpoint present (OpenClaw-style; dangling interrupted ≠ success / do not re-run), else full replay (ADR-0013); Cancel clears checkpoint; ADR-0040 sync kick preserved. Stall / failed-twice out of scope. Target **v1.0.7+**.
- **Scheduler human-gate copy + inline retry (ADR-0038, #240 Slice A):** clearer Telegram stop skeleton (readable duration e.g. 900s→15 minutes; did **not** retry automatically; side effects; Reply `/retry`/`/cancel`; `(id: …)`); same family for re-run timeout / iteration stall / failed twice; inline buttons primary (`rerun:retry:<uuid>` / `rerun:cancel:<uuid>`, ≤64 bytes) + text backup `/retry <id>` `/cancel <id>` only (no LLM matching); callback answers + edits message (remove buttons + Retried/Cancelled/Already done); idempotent Already done; keep human-gate (no timeout auto-retry); Retry/Cancel = full replay (ADR-0013). Transient hiccup / gate expired / Slice B resume / portal out. Target **v1.0.7+**.
- **Telegram `/fallback` chain edit (ADR-0037, #237):** allowlisted `/fallback` list + add + remove for `[fallback].chain`; persist disk + live memory immediately (no `/restart`); add must registry-resolve fully-qualified `provider/model` else reject; empty chain allowed; duplicates rejected; at `MAX_FALLBACK_CHAIN=5` reject add with clear cap message (no silent truncate on add); remove accepts 1-based index or exact `provider/model`; portal editor / reorder out; ADR-0012/0019 walk unchanged. Target **v1.0.7+**.
- **Live `current_model` + `/models` copy (ADR-0036, #236):** when `LoopConfig.model` is `None`, primary Telegram/portal chat injects live `current_model` into the loop (not boot-frozen `registry.default_qualified_model()`); sticky `Some(bots[]/persona)` unchanged (ADR-0033); Telegram success = Active now + saved, cold follows (no `/restart` for live); disk-fail live + not saved, cold may revert. Portal copy / #237 out. Target **v1.0.7+**.
- **`/models` Active persist + `default_provider` (ADR-0035, #233):** optional top-level `default_provider`; boot uses key when valid, missing → `providers[0]` compat, unknown name → fail boot; `/models` / `set_model` persist writes that provider `model` + `default_provider` via `persist_model_edit`; success Telegram `✅ … (saved)`; disk-fail still applies live + `⚠️ … live, but not saved: …`. Target **v1.0.7+**.
- **Primary Ollama no-user-query retry omit (ADR-0034, #226):** after ADR-0032 keep-tools, if primary Ollama returns `no user query found`, rewrite+omit tools and retry **once** on the same primary (journal WARN); then existing fallback (ADR-0029). First-pass keep-tools unchanged. Target **v1.0.7+**; does not block v1.0.6.
- **Agent model vs Active (ADR-0033, #223):** explicit agent/subagent `model` is sticky; shipped examples inherit Active; no-agent-model invoke follows Active (`current_model` / banner), not `[openrouter].model`. Agent primary Ollama uses shared ADR-0032 keep-tools; fallback → tool-weak uses shared ADR-0029 rewrite+omit. Target **v1.0.7+**; does not block v1.0.6.
- **Primary Ollama + tools (ADR-0032, #213):** shape primary Ollama chat payloads so a plain non-empty `user` turn is always present (keep tools on primary; mid-loop may rewrite). Reject unknown-prefix OpenRouter-style model ids (e.g. `deepseek/…`) when the resolved provider is Ollama — no 404-loop. ADR-0029 fallback rewrite/omit-tools unchanged.
- **Telegram `/logs` + in-app log file sink (ADR-0031):** bot writes `{resolved_home}/logs/rustfox.log` (32 MiB → `.1` rotation); allowlisted `/logs` sends the file (last 16 MiB if larger). macOS LaunchAgent no longer redirects to Library/Logs.
- **Telegram `/selfupgrade` labels (ADR-0030):** bare → auto; `main` → source+branch main (refuse clearly if no source tree); `release` → GitHub latest binary. Unknown args are rejected with a tip (not treated as git branches).
- **Portal Settings self-upgrade (ADR-0030):** API `POST /api/settings/self-upgrade` + Settings UI for `auto` | `main` | `release` (same mapping as Telegram); sync POST then restart; no SSE / branch picker.

### Changed
- **CLI service verbs (ADR-0028):** `rustfox install|uninstall|status|start|stop|restart` and `rustfox run` (foreground alias). `--service …` and `remove` still work with a deprecation hint (removed next minor). macOS `stop` unloads the agent so KeepAlive cannot respawn it; `restart` uses `launchctl kickstart -k`. Portal / wizard / `install.sh` teach the new verbs (no new portal control buttons).
- Explicit `mode=source` / Telegram `main` no longer falls back to `current_dir` when no `Cargo.toml` is near the executable (ADR-0030 Q2); auto mode behaviour unchanged.

### Fixed
- **Telegram `/config` allow `scheduler.run_timeout_secs` (#254):** add to EDITABLE_KEYS (restart required) with ADR-0024 floor validation; surface real deny reasons on `/config set` so allowlist misses are not mislabeled as secrets. Closes #254.
- **Typed-reject bare Active id `xai` (#274):** exact `xai` resolves to the xAI provider or a misconfigured stub — no silent hop to the default provider (mirrors OpenCode bare-alias). Closes #273 / #274.
- **Register-time tool name dedupe + empty-progress clarify (ADR-0045, #286):** at tool/MCP register time keep the first `function.name` only (all tools, not Threads-only); `llm.rs` send-time drop remains belt. When `agent.loop_detection` is enabled, N=`threshold` (default 3) consecutive empty-progress iterations force a clarify FinalResponse (no MCP/duplicate internals; no silent empty / unbounded `llm_call`). Closes #286.

- **Anti cold-intro W2+ phrase widen (ADR-0043 / #283):** widen lost-context matcher phrases — P1 CJK (`收唔到` / `收唔到你今次` / `只見到系統 context` / `只見到系統` / `今次嘅內容` / `冇見到` ≠ `見唔到`) and E1 EN (`didn't get your` / `only see system context` / `only seeing system`). W1 ∪ W2 structure, M1 (≥2 menu), C1 (phrase alone ≠ reject), and F1 unchanged. Tip `9f58afb` live FN was W2 phrase coverage (docs ADR already on main via #284). Closes #283.

- **Anti cold-intro matcher widen (ADR-0043 / #280):** when prior continuity applies, matcher is **W1 ∪ W2** — greeting + ≥2 menu lines (help-offer no longer required) **or** explicit lost-context / cannot-see-prior (locale-aware) + ≥2 menu lines. Prefer FN (F1); lost-context alone ≠ reject (C1). Mechanism unchanged (light prompt + shared Active guard; regen once; else clarify, no menu). Tip `29e4461` live FN was matcher coverage. Closes #280.

- **Anti cold-intro on Active final reply (ADR-0043 / #277):** when SQLite history already has ≥1 prior user/assistant turn, Continuity SoT stays `messages[]` (no conversation-id "fix"); light continuity prompt on ConversationManager load + structural guard on shared `AgenticLoop` FinalResponse (all Active peers). Narrow matcher (greeting + help-offer + ≥2 menu lines; prefer false-negatives). Reject + regenerate once; if still cold → short clarify rewrite (no capability menu). Leave-Go / MissingSessionID / `x-opencode-session` unchanged; #194/#202 park. Closes #277.

- **Inbound during scheduled run is not a steer (#275):** `TurnGate::submit` returns `Deferred` (not `Accepted`) while `TurnKind::Scheduled` owns the key; Telegram skips the 👀 mid-run reaction. Drain still no-ops; pending start as a **user** turn after `finish`. Steer remains main-interactive only; schedule stays a separate context. Closes #275.

- **OpenCode Go Active `x-opencode-session` (#271):** Go OpenAI-compat chat + models list send a process-stable `x-opencode-session` (and `User-Agent: RustFox/<version>`). `MissingSessionID` is not leave-Go (leave remains 402 or 429+GoUsageLimitError/Policy). Amends ADR-0043. Refs soft #267/#269. Closes #271.
- **Timeout gate checkpoint when tool stuck (#250):** on wall-clock timeout / cancel, interrupt in-flight tools (loop races cancel; `cancel_all` kills `execute_command`) so a Cancelled transcript returns within the ~2s wait and `scheduler_transcript_checkpoints` is written without manual seed. Seeded Retry-continue / full replay / Cancel-clears / ADR-0040 sync kick unchanged. Refs #240, #248, ADR-0039.
- **Human Retry eligible now + sync dispatch (ADR-0040, #246):** `RerunQueue::retry` sets `next_eligible_at = now` (not +30m); after successful Retried, inline callback and `/retry <id>` sync claim+dispatch the same watchdog path (`mark_dispatched` → `build_rerun_request`). Cancel does not kick. Auto enqueue 30m + hourly sweep unchanged. Kick fail → UI still Retried + warn. Target **v1.0.7+**.
- **Primary chat uses live Active after `/models` (ADR-0036, #236):** `LoopConfig.model = None` no longer falls through to boot registry via `llm.chat()`; injects live `current_model`. Sticky persona/bot models unchanged. Telegram `/models` copy clarifies now+saved / not-saved+cold-may-revert.
- **Portal hang under keep-tools + large toolset (#231):** re-wire existing `LoopDetector` into `AgenticLoop` (exact tool+args repetition → recovery nudge, then clear stop). Secondary: configurable LLM HTTP request timeout (`[agent] llm_request_timeout_secs`, default 180) + `llm_call start/done/timeout` journal markers. Soft: weather/large-toolset must finish or fail cleanly (no unbounded SSE-only / systemd restart). Does not reopen #229/#230; no ADR-0034 omit probe.
- **ADR-0034 soft-omit on openai-compat Ollama (#226):** tool-weak detection now includes `openai_compatible` Active named `ollama` or listening on `:11434` (live tip `25dc563` skipped omit-retry WARN). Deterministic `no user query found` 500s fail fast in ADR-0009 (no same-payload Rate/transient storm) so rewrite+omit can run. Does not block v1.0.6 (v1.0.7+).
- **Primary Ollama keep-tools 500 recovery (ADR-0034, #226):** when primary Ollama returns `no user query found` after ADR-0032 keep-tools, rewrite+omit tools and retry once on the same primary (WARN), then existing fallback. Does not block v1.0.6 (v1.0.7+).
- **Agent invoke follows Active model (ADR-0033, #223):** `run_subagent` no longer defaults to `[openrouter].model` when the agent has no `model` override — uses `current_model` (banner Active). Explicit agent/override `model` stays sticky. Does not block v1.0.6 (v1.0.7+).
- **Ollama fallback first turn + tools (ADR-0029 amend, #218):** walking onto tool-weak Ollama with tools present (including first turn + plain user) always rewrites and omits tools — never raw tools that 500 with `no user query found`. Log says “after rewrite” only when rewrite ran. Primary keep-tools (ADR-0032) unchanged.
- **Telegram online banner `Model:` (#217):** startup/online notify now shows `current_model` (same as `/models` Active), not `config.openrouter.model`.

### Known limitations

- Windows binaries in this release are not code-signed yet. On Windows with
  Smart App Control turned on, the unsigned `rustfox.exe` cannot be opened and
  there is no "Run anyway" option. Please wait for a signed release (#198); we
  do not recommend turning Smart App Control off. Advanced users can build
  RustFox themselves on a machine without Smart App Control. Code signing
  (#198) remains deferred and does not block this release.
- If Windows SmartScreen shows "Windows protected your PC", click "More info",
  then "Run anyway".

## [1.0.6] — 2026-10-14

Bug-fix release on main after `v1.0.5`. No tag in this commit.

### Fixed

- **Windows plans with `:` in the title (ADR-0026, #197).** Plan files now use
  safe, encoded file names, so titles containing `:` work on Windows. Plans
  that earlier versions had hidden this way are recovered automatically the
  first time a plan tool runs. If a recovered plan has the same name as an
  existing plan, it is kept as "title (recovered)" and the existing plan is
  left untouched.
- **Case-only title clashes (ADR-0026, #197).** Plans whose titles differ only
  in upper or lower case no longer overwrite each other.
- **macOS sandbox mode (ADR-0025, #192, #196).** Sandbox mode now starts
  correctly on macOS.

### Known limitations

- Plans that were already overwritten by a case-only title clash in v1.0.4 or
  v1.0.5 cannot be recovered. This release only prevents it from happening
  again.
- Windows binaries in this release are not code-signed yet. On Windows with
  Smart App Control turned on, the unsigned `rustfox.exe` cannot be opened and
  there is no "Run anyway" option. Please wait for a signed release (#198); we
  do not recommend turning Smart App Control off. Advanced users can build
  RustFox themselves on a machine without Smart App Control.
- If Windows SmartScreen shows "Windows protected your PC", click "More info",
  then "Run anyway".

## [1.0.5] — 2026-10-13

Release candidate on main after `v1.0.4`. Headline: sandbox / trusted mode
(ADR-0025). No tag in this commit.

### Added

- **Sandbox / trusted mode (ADR-0025, #186, #191).** `execute_command` runs
  confined to the workspace: bubblewrap on Linux, Seatbelt on macOS. Windows
  refuses sandbox mode and defaults to trusted. Choose the mode in the setup
  wizard or switch it in the portal. If the sandbox cannot start, the command
  fails closed instead of running unconfined.
- **Mid-run steering (ADR-0020, #170, #171).** Messages sent while a turn is
  running steer that turn; scheduled runs go through the same turn gate.
- **Scheduler run timeout (ADR-0024, #175).** Scheduled runs have a wall-clock
  timeout, so one hung run no longer blocks the scheduler. Stale `running`
  rows are reconciled.
- OpenRouter: type any model id in setup; the API key is sealed in the secret
  store (#140, #141).

### Changed

- **Schedule timezone (ADR-0022, #166).** Cron and naive one-shots evaluate in a
  per-task IANA timezone (default: system local, optional `[general] timezone`).
  Config crons (`summarize_cron`, `user_model_cron`, heartbeat) use the effective
  default timezone (e.g. nightly summarisation at 02:00 local, not UTC). Legacy
  recurring rows keep `UTC`; legacy one-shots keep the system zone at migration.
- Five-field cron expressions are accepted (seconds default to 0) (#167).
- LLM fallback applies to any failure; context compaction no longer trims
  skills (ADR-0019, #148, #150).
- Workspace version bumped to `1.0.5`.

### Fixed

- **File tools no longer follow symlinks out of the workspace (#188, #193).**
  `read_file`, `write_file`, `list_files` and `send_file` open with no-follow
  semantics; on Windows, symlinks and junctions (reparse points) are rejected.
  Subagent `tools_override` is intersected with the parent's tools (#188).
  Closes #189.
- Subagents declared with block-style `tools:` in `AGENT.md` now get their
  sandbox read tools (#173).
- Portal tasks and reminders reach the right bot and the owner's Telegram DM
  (#162, #164).
- Setup and secrets: Linux always uses the file vault, wizard secrets land in
  the vault the bot opens, `config.toml.bak` is owner-only, WSL opens the Windows
  browser (#137, #139, #142, #143, #157, #160).
- Cancelled and max-iterations replies are saved to history; `self_upgrade`
  errors are surfaced; duplicate tool names are deduped; skill catalog
  descriptions are capped; `patch_skill` defaults to append (#144, #146, #149,
  #151, #153).

### Dependencies

- `reqwest` 0.12 → 0.13.4 (#134), `toml` 0.8 → 1.1.6 (#131), `croner` 2 → 4
  (#132), `tokio-cron-scheduler` 0.13 → 0.15.1 (#135), `pdf-extract` 0.10 →
  0.12.1 (#129).
- Web: `typescript` 5.9.3 → 7.0.2 (#133) and a minor/patch group update (#130).
- `rustls` and `source-map-js` lockfile bumps to clear Dependabot alerts (#161).

## [1.0.4] — 2026-10-04

Release candidate on main after `v1.0.3`. Bumps the workspace version users see
(`CARGO_PKG_VERSION`) ahead of the tag. No tag in this commit.

### Added

- **Per-bot schedules.** Every schedule row has a required `bot_id`. Runs use
  that bot's prompt and tools; portal and list views stay on the current bot.
- **Schedule results in chat.** Prompt and result (including failure, cancel,
  and max-iterations) are written with a `[schedule:<id>]` marker. Portal-origin
  runs also land in the owning bot's Telegram conversation.
- **Thin setup.** First-run asks only four fields; Ollama is the local option.
- **One-tap Google MCP.** Settings Google control for Gmail readonly+compose
  (desktop OAuth client id baked at release; source builds hide or use Advanced).
- **Fully silent tool calls.** Opt-in `fully_silent` on `[[bots]]` so that bot's
  Telegram turn posts no tool UI; the final reply still sends.
- **PDF page vision and OCR.** Vision only on retrieved PDF pages; image OCR
  pinned to PP-OCRv4 chinese_cht.
- **Portal memory browse.** Conversations browse with fact vs knowledge split.

### Fixed

- Multi-bot tool-call UI routes to the owning bot.
- LangSmith child `tool` and `llm_call` runs are recorded on the same
  `rustfox_request` chain (no client swap).
- Scheduler listing, `next_run_at`, and related owner-scope fixes from the
  post-1.0.3 patch set.

### Changed

- Workspace version bumped to `1.0.4`.

## [1.0.3] — 2026-09-29

Security hardening release. Clears all open Dependabot and CodeQL
code-scanning alerts, and upgrades the MCP client to a patched major.

### Security

- **MCP client (`rmcp`) upgraded `0.15` → `2.2`.** Resolves all four open
  Dependabot alerts (GHSA-9pj6-vhgr-3mwh, GHSA-33f5-2c5q-wgwj,
  GHSA-89vp-x53w-74fx, GHSA-9g45-5xwm-f3wc). Adapted the two call sites in
  `src/mcp.rs` to the 2.x API: `CallToolRequestParams` is now
  `#[non_exhaustive]` (built via `::new(..).with_arguments(..)`), and tool
  result content is matched through the `ContentBlock` enum instead of the
  removed `raw` field.
- **SecretStore file backend.** Key and nonce are now drawn directly from the
  OS CSPRNG (`rand::rngs::OsRng.gen()`) instead of filling a zero-initialised
  buffer, and the on-disk key is converted with `try_from` without
  intermediate constant-initialised arrays. No constant is ever used as key
  material. (`rust/hard-coded-cryptographic-value`)
- **Cleartext-logging hardening.** Removed sensitive identifiers and ambiguous
  credential wording from log/format sinks in the setup wizard, conversation
  tests, and secret-store notify tests. (`rust/cleartext-logging`)
- **CI least privilege.** Added explicit `permissions: contents: read` to the
  `ci`, `check-compile`, and `release` (build job) workflows.
  (`actions/missing-workflow-permissions`)

### Changed

- Workspace version bumped to `1.0.3`.

### Fixed

- `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, and the full test
  suite (792 tests across 18 suites) pass with the upgraded dependency set.

## [1.0.2] — 2026-09-28

- Web portal Control Plane: skills/agents CRUD, GitHub installer, task CRUD.
- 429 resilience: model fallback chain and dead-letter re-run queue.

[1.0.4]: https://github.com/chinkan/RustFox/releases/tag/v1.0.4
[1.0.3]: https://github.com/chinkan/RustFox/releases/tag/v1.0.3
[1.0.2]: https://github.com/chinkan/RustFox/releases/tag/v1.0.2
