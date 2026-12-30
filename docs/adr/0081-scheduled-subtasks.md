# ADR-0081: Scheduled-job subtasks — split steps, separate iteration budgets, digest-only parent

- **Status:** Proposed (v1.1.0 first cut, on `release/v1.1.0`; not merged to `main`)
- **Date:** 2026-12-30

## Context

A scheduled job is one prompt run as one agent loop
(`run_one_scheduled_job` → `process_message_outcome`). A long job
(collect → analyse → write → publish) therefore has to fit one context
window and one `max_iterations` cap (default 25). In practice the loop
either blows the context with tool output or stalls at the cap, then
auto-resume (ADR-0067) replays a growing transcript.

The model *can* already call `spawn_agents` / `invoke_agent`, and each
child gets a fresh context and its own loop budget. But relying on the
parent model to decide to split is unreliable (especially a small
local model), the parent still burns its own iterations orchestrating,
and the child's full result text lands back in the parent context.

Operator direction (2026-12-30): scheduled jobs should be split into
subtasks dispatched as subagents where possible, to avoid context
blow-up, and iteration counting should be separate where possible.

## Decision

### 1. A plan is data in the prompt, not a model decision

A scheduled prompt may embed one fenced plan:

````text
Shared intro copied into every step (optional).

```rustfox-subtasks
{"steps": [
  {"name": "collect", "prompt": "Collect today's items into workspace/items.md"},
  {"name": "write", "prompt": "Write the digest from workspace/items.md",
   "max_iterations": 10, "tools": ["read_file", "write_file"]}
], "on_error": "continue", "digest_chars": 2000}
```
````

Step fields: `name?`, `prompt` (required), `agent?` (named
agent/skill/bot persona, same resolution as `invoke_agent`; omit for
ad-hoc), `system_prompt?`, `model?`, `tools?`, `max_iterations?`,
`digest_chars?`. A bare JSON array of steps is accepted as shorthand.
Max 32 steps.

Authoring surfaces in this cut:

- `schedule_task` tool: new optional `subtasks` array (+
  `subtask_on_error`, `subtask_digest_chars`). The plan is validated
  and encoded into the stored prompt at schedule time, so a bad plan
  is rejected immediately, not at fire time. `prompt` becomes the
  shared intro.
- Any existing surface that edits the prompt (portal task editor)
  works unchanged, because the plan lives in the prompt text. There is
  no DB schema change and no migration.

### 2. The parent is deterministic and spends zero iterations

When a scheduled turn's prompt carries a plan, `process_message_outcome`
dispatches the steps from host code (`scheduler::subtasks::run_plan`)
instead of entering the parent LLM loop. Consequences:

- **Iteration counting is separate.** Each step is dispatched via
  `run_subagent_with_budget` with its own budget: the step's
  `max_iterations` or the config cap, clamped to
  `1..=config max_iterations` (the same ceiling a named pack's
  `max_iterations` already obeys; a pack's smaller cap still wins).
  One step exhausting its budget deducts nothing from other steps.
  The sum over steps may exceed one parent cap — that is the point.
  The parent itself spends **0** iterations.
- **Context is separate.** Each step is a subagent with fresh
  messages. A later step receives only the capped digests of earlier
  steps (prior-digest section capped at 8000 chars), never raw
  transcripts or tool output.
- **The parent only receives digests.** Each step's returned text is
  truncated to its digest cap (default 2000 chars, max 8000) with a
  truncation note; the assembled report is capped at 24000 chars.
  Steps are instructed to write large artifacts to files and return
  paths.
- Steps run **sequentially**. The local-first deployment has one
  local model; parallel children would thrash it, and sequential
  order makes digest handoff deterministic.

### 3. Failure, cancel, and compatibility semantics

- No fence → legacy job, byte-for-byte the old path. Nothing about
  existing rows, arming, restore, reruns, or delivery changes.
- Fence present but invalid → hard error, run recorded `failed`.
  Fail closed: silently falling back to one giant parent loop is the
  context blow-up the plan exists to avoid.
- Step failure (error / budget exhausted / cancelled / empty tool
  intersection) is detected from the host's own failure text shapes
  and marked ❌ in the report. `on_error: "continue"` (default) runs
  the remaining steps; `"stop"` skips them. If **every** step fails,
  the run is a hard error so the run row records `failed`, not
  `completed`. Partial failure delivers the digest report.
- The scheduled cancel lane is registered as for a normal scheduled
  turn and its token reaches every step loop, so the runner's
  wall-clock timeout (ADR-0024) cancels the in-flight step; no
  further step starts after a cancel.
- A step naming its own bot/persona is rejected (self-invoke), same
  as the peer guard in the tool path. Step tools are still
  intersected with the owning bot's tools by the existing subagent
  tool cap (ADR-0025 §5).
- Webhook event jobs (ADR-0068) never run a plan: event text is
  payload data, not an operator-authored plan. A checkpoint
  continue (ADR-0039) also takes precedence over plan dispatch.
- The rest of the scheduled pipeline is unchanged: run row, history
  segment (ADR-0059), completion judge (ADR-0053/#333, including
  `expected_artifact`), Telegram delivery, one-shot retirement.

## Not in this cut (explicitly)

- **No portal UI** for authoring steps (the prompt fence works via
  the existing editor; a step editor is follow-up).
- **No per-step checkpoint / resume.** A timeout mid-plan cancels the
  in-flight step; the auto-resume transcript path (ADR-0067) does not
  resume a plan at the failed step. Re-running the job re-runs steps
  from the start, so steps with side effects should be idempotent
  (same caveat as today's full-replay rerun). Per-step progress
  persistence is the natural next cut.
- **No parallel steps**, no step dependencies beyond order, no
  conditional steps.
- **No typed step-failure gate.** Partial failure is reported in the
  digest and the run completes; only all-steps-failed records
  `failed`. Wiring partial failure into the human gate needs a typed
  outcome from `run_subagent` instead of text classification.
- **Per-step budget cannot exceed the config cap.** Raising one
  step above `[agent] max_iterations` is a deliberate non-goal for
  this cut; split the step instead.
- **No automatic splitting** of legacy prompts. The operator (or the
  model, via `schedule_task` `subtasks`) authors the split.
- Ad-hoc steps get the ad-hoc subagent tool defaults unless the step
  lists `tools` (or names an `agent` pack). A step that needs web/MCP
  tools must say so.

## Verification

Unit tests in `src/scheduler/subtasks.rs` prove: legacy prompts are
not plans; invalid plans fail closed; each step is dispatched with
its own budget and the granted sum exceeds one parent cap while
`parent_iterations == 0`; the parent keeps only capped digests (raw
10k-char step output never reaches the report or the next step);
`on_error` continue/stop; cancel between steps starts no further
step. `src/scheduling_tools.rs` tests prove `schedule_task` encodes
and validates subtasks and stores legacy prompts verbatim.
