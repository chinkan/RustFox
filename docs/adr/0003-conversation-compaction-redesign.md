# ADR 0003: Conversation Compaction Redesign

## Status
Accepted (implemented)

**Amendment (2026-10-28):** Product lock **Option A** — RustFox always owns compaction for all Active peers (including OpenCode Go); no provider skip; target harness UX/invariants; cold-intro removal sequencing after P0 #326/#327 and harness parity — see [ADR-0051](./0051-compaction-ownership-option-a-and-harness-target.md). Q1–Q9 below remain authoritative for the compact pipeline; ADR-0051 does not reopen them.

**Amendment (2026-11-07, #376):** Q3 landing — Tier 1, Tier 2, and the hard cap compare `estimate_tokens` to `context_window`, the same metric as the Tier 3 trigger. The fixed `PROMPT_HARD_CAP_BYTES = 100_000` is retired. The hard cap is `PROMPT_HARD_CAP_PCT` (0.90) × `context_window` (≥ 0.90 and above `COLLAPSE_PCT`). The hard-cap marker is `★ earlier conversation dropped — prompt hard-cap truncation ★`. Summary failure still defers with `Compaction summary failed; deferring (no truncation)` and does not truncate (Q7). The protected tail (Q4 / #326 / #327 / ADR-0051) is unchanged.

**Amendment (2026-11-09, #384, [ADR-0064](./0064-structured-handoff-compaction.md)):** Q2's running summary is one seven-section handoff, updated in place (heading 2 is **Constraints & Preferences**). This does **not** reopen Q1–Q9. It cites Q2 (extend the previous summary), Q4 / #326 / #327 (protected tail), Q5/Q6 (USER.md flush), Q7 (defer on summary failure, no truncation), and #376 (`PROMPT_HARD_CAP_PCT` 0.90). Ownership stays [ADR-0051](./0051-compaction-ownership-option-a-and-harness-target.md) Option A. Where this amendment conflicts with "layered" concatenation below, the stored summary is the single extended document.

**Amendment (2026-12-22, context-overflow fix):** Q3 trigger recalibrated after a live overflow (estimated 36,225 tokens, actual over a 49,152 window; no compaction fired, Ollama 400 prompt-too-long surfaced as a quota message). `estimate_tokens` is now conservative and structure-aware (CJK 1.15, alphanumeric/space 0.30, other 0.65 milli-tokens/char, plus per-message/tool-call overhead, tool names, reasoning, image parts); schema estimate is chars/3. `COMPACT_TRIGGER_PCT` drops 0.85 → 0.65 because it compares messages alone against the full window and must leave room for routed schemas (~20%), output reserve, and estimator error. The Tier 1/2 message-count floor no longer disables the hard-cap safety net. A provider context-overflow error is classified distinctly from quota, triggers one compact-and-retry (`shrink_messages_to_budget`) on the same model before any fallback walk, and same-or-smaller-window fallbacks receive the shrunk prompt. Q1/Q2/Q4–Q9 unchanged.

**Amendment (2026-12-23, emergency tool-result cap):** Three scheduled runs overflowed in under 15 messages when single tool results added 10.6k–18.1k estimated tokens; the Tier 1/2 message-count floor left them uncompacted and the hard cap only fired above 90%. Token pressure above `COMPACT_TRIGGER_PCT` (0.65) now fires an emergency pass regardless of message count, capping oversized tool results in the prepared prompt (recent/preserved groups included) without masking or collapsing a short conversation. Tool results are additionally capped centrally on transcript ingestion at 16,000 chars, keeping head + tail with an explicit marker naming original/omitted sizes; larger payloads belong in the vault/workspace and are re-read in narrower ranges or as digests. The floor still defers Tier 1/2 on short transcripts, and the hard cap still ignores it. Q1/Q2/Q4–Q9 unchanged.

## Date
2026-08-06

## Context

The agent "forgets what the user asked" and answers follow-up questions with
predictions of what the user "is going to ask". Root cause analysis:

- `compact_messages` (src/conversation.rs) triggers on raw character count
  against a hardcoded `context_window = 128_000` (src/loop_runner.rs:97),
  excluding tool-call arguments. 128K chars ≈ 22K tokens ≈ 17% of a real
  128K-token window — compaction fires far too early.
- The preserved tail is "newest 8 messages" (conversation.rs:211), not the
  last user turn. The oldest non-system message — usually the user's current
  request — is summarized first, mid-task, because compaction runs inside the
  agent loop gated by loop-iteration gap (loop_runner.rs:108-118).
- The summary is injected as `role: "user"` with `tool_call_id: "summary"`
  (conversation.rs:227-232). The model treats the compacted history as the
  current user turn and answers its content — hence "I know what you're going
  to ask".
- Each compaction re-summarizes raw history from scratch; the previous summary
  is itself re-summarized next pass → cumulative information loss.
- Sync fallback truncates every message to 200 chars (conversation.rs:300) —
  deletion, not summarization.

Industry research (Claude Code 4-tier cascade + compaction sub-agent,
OpenCode prune-then-summarize + nested compression, OpenClaw compaction vs
pruning, Codex session-memory/server-side compact, LangChain/LangGraph
summarize-then-extend): all converge on token-based triggers with a reserve
buffer, running/nested summaries, system-role injection, compaction at turn
boundaries, and full-history persistence.

## Decision

### Q1 — Compaction cadence (Accepted)
Move compaction out of the agent loop. Routine compaction runs **once per
user turn** in `process_message` (after `add_user_turn`, before the loop).
Long-running tool loops are handled by delegation first, then by a
threshold-triggered compact as last resort — never by a per-iteration check.
The loop keeps Tier 1/2 masking as an emergency safety net only.
`ConversationMeta`/`should_auto_compact`/loop compaction plumbing becomes dead
code and is deleted.

### Q2 — Summary representation (Accepted)
Adopt a **running summary** carried on `ConversationManager` (`summary:
Option<String>`). Each compaction EXTENDS the previous summary ("Extend the
previous summary with the new messages above"), layered under a
"Previously compacted context" heading. Injected as a **system message**
before history, never as a user-role message. The per-message marker-line
format is retired to the sync fallback only.

### Q3 — Trigger metric (Accepted)
Token-based trigger at **85% of the real provider window**, not chars:
`estimate_tokens = (latin + other chars) / 4 + CJK chars × 1`. The window
comes from `ProviderConfig.context_window` via `registry.resolve_model(
current_model)`, replacing the hardcoded `128_000`. Estimation unifies with
`estimate_prompt_bytes` (which already counts tool args) — a single
`estimate_tokens` used for both trigger and prompt budget. The
`COMPACT_TRIGGER_PCT 0.70` / `OBSERVATION_MASK_PCT` / `COLLAPSE_PCT` char
ladder is removed.

**Landing (#376, 2026-11-07).** Tier 3 already compared `estimate_tokens` to
`context_window * COMPACT_TRIGGER_PCT` (0.85). Tier 1
(`OBSERVATION_MASK_PCT` 0.70), Tier 2 (`COLLAPSE_PCT` 0.75), and the hard
cap were still comparing `estimate_prompt_bytes` (UTF-8 bytes) to those
token counts, and the hard cap was a fixed 100_000 bytes. Those checks now
use `estimate_tokens` against the same window. The 0.70 / 0.75 figures stay
as token fractions for the sync emergency tiers; they are not a character
ladder. `estimate_prompt_bytes` is for logs and diagnostics. The hard cap is
`PROMPT_HARD_CAP_PCT` (0.90) × `context_window` (at least 0.90, and above
`COLLAPSE_PCT`). Its marker is `★ earlier conversation dropped — prompt
hard-cap truncation ★`.

### Q4 — Preserve policy (Accepted)
The protected verbatim zone is the **latest user intent**: the last **two**
user turns' user messages verbatim plus the active exchange (last user
message → end). Tool traffic in older turns is summarized, never kept raw.
The preserved tail is capped at ≤ 20% of the window. There is no
first-request anchor — the running summary carries the original request
forward, per assistant (not coding-task) semantics.

### Q5 — Durable memory flush (Accepted)
Before the running summary is written, one flush turn extracts durable facts
(preferences, standing intents, project state) from the to-be-summarized
range and writes them to **USER.md** (home root) — not a new internal file.
`user_model.md` is legacy; `config.rs` already migrates it to `USER.md`.
USER.md wins because it is injected into the system prompt every message
(agent.rs:309), has the validated write path in `learning.rs`
(frontmatter check prevents prompt injection, `.bak` backup before
overwrite, merge-not-remove, 500-word cap), is agent-editable via
`update_soul_file`, and is already cron-updated weekly. Implementation:
refactor `update_user_model_inner` (learning.rs:489) to accept snippets as
a parameter; the flush passes the to-be-summarized range, the cron keeps
passing `search_messages` results. Same validation + backup + write tail
shared.

### Q6 — Flush gating (Accepted)
Run the flush only when the summarized range contains ≥ 1 **user-authored**
message (tool traffic alone cannot contain durable facts), and skip when the
range was already covered by a recent flush — `last_flush_turn` tracked on
`ConversationManager`.

### Q7 — Sync fallback (Accepted, with change)
The 200-char-per-message truncation (conversation.rs:300) is removed. Fallback
chain:
1. Summary succeeds → running-summary compact.
2. Summary fails → **defer**: skip this turn's compact; the 85% trigger
   leaves 15% slack; retry next turn.
3. Hard ceiling hit (emergency mask) → **oldest-first truncation of
   non-protected messages only** — the protected tail (last 2 user turns +
   active exchange) is never touched; dropped traffic is replaced by a
   one-line marker (precedent: Codex v0.118 no-LLM session-memory compact).

**Landing (#376).** That hard-ceiling marker reads `★ earlier conversation
dropped — prompt hard-cap truncation ★`, replacing the earlier wording that
called the drop a failed memory compaction. Summary failure still logs
`Compaction summary failed; deferring (no truncation)` and leaves the
transcript intact. The two copies stay distinct.

Every summary failure is logged (`warn!`) with reason, model, and message
range so failures are visible without being user-facing noise.

### Q8 — Running-summary persistence (Accepted)
The running summary is persisted in the database, keyed by conversation id
(e.g. a `summary` role row in the existing message store). Reloaded in the
conversation load path; extension continues seamlessly across restarts.
`ConversationManager` remains the in-memory view; the DB row is the
source of truth.

### Q9 — Summarizer model (Accepted)
New config key `compaction_model` (empty default = current model). Summary
and flush turns run on the configured model via `registry.resolve_model`,
letting users pin a cheap fast model. Precedent: OpenClaw `compaction.model`,
Claude Code compaction sub-agent.

## Decision complete — ready for implementation planning

## Consequences
- The active user request and recent turns survive compaction verbatim.
- The model never sees compacted history as its current user turn.
- Information loss per compaction is bounded (layered extension, not
  re-summarization).
- Compaction cost moves off the hot path; each user turn pays at most one
  summarizer call.
