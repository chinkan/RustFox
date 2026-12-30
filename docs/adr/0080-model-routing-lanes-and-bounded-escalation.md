# ADR-0080: Model routing — lane defaults, bounded quality escalation, observability

- **Status:** Proposed
- **Date:** 2026-12-30
- **Target:** v1.1.0 (local-model daily-usable release)
- **Does not amend:** Tool RAG routing (merged #483) — that chooses *which tools* a model sees; this ADR chooses *which model* runs a turn. ADR-0012 fallback chain semantics, ADR-0035 boot Active provider, ADR-0074 quota-class pre-retry skip, ADR-0067/0075 scheduler auto-resume caps.
- **Reserved numbers skipped:** ADR-0070 (#463, Wiki+CLI), ADR-0071/0072/0073 (unpublished drafts), ADR-0078 (#476, verifier-skip), ADR-0079 (superseded). This ADR takes 0080 to avoid collision.

## Context

On `main` at `99aaa1f`, model selection is static precedence plus failure-only fallback:

- One global Active provider/model (`default_provider`, ADR-0035) serves interactive chat, scheduled jobs, and subagents. Switching the Active model in Telegram silently changes what tonight's scheduled long jobs run on — including burning cloud quota the user did not intend for background work.
- The `[fallback] chain` (ADR-0012) only walks when a call *fails* (HTTP error, quota, overflow). It does not handle the dominant local-model failure mode observed 2026-12-23–26: the local model *succeeds* at returning text but does not finish the work — max-iterations, loop-detector trips, verifier failure. Those runs end as gates or partial drafts with no stronger model ever tried.
- There is no per-run record of which model ran, why, or whether a transcript left the machine. For a local-first product, silent cloud use is a trust bug, not a feature.
- Two config traps exist today: duplicate `[[provider]]` names silently overwrite, and a local provider without `context_window` defaults to a cloud-sized window, so budgeting assumes context the local model does not have.
- A known-dead fallback entry (e.g. OpenRouter with no credit, HTTP 402) is retried every turn, adding latency and noise to every run.

v1.1.0 is defined as the local-model daily-usable release. Model routing is the missing piece that lets the local model be the default without making its failure modes the user's problem — provided escalation is bounded, visible, and measured, so it cannot mask a local model that is not ready.

## Terms

- **Lane:** The execution context of a run: `interactive` (Telegram/portal chat, background tasks promoted from chat), `scheduled` (cron/scheduler jobs), `subagent` (invoke_agent/spawn_agents children, verifier included).
- **Lane default:** The provider/model a lane starts on, from `[routing]`.
- **Escalation:** A one-time, host-initiated switch to a stronger (usually cloud) model mid-run after a hard quality signal, continuing from a checkpoint. Distinct from fallback (call failure) and from auto-resume (same model, new segment).
- **Hard quality signal:** A deterministic, host-observed failure: iteration cap reached without a deliverable, loop detector trip, verifier verdict fail, or empty-progress stop. Not a model self-assessment, not a complexity guess.
- **Escalation rate:** Escalated runs ÷ total runs per lane over a window. A release metric, not a success metric.

## Decision

### 1. Lane routing (M1)

New optional `[routing]` section. Every key is optional; an absent section or absent key means exactly today's behaviour (Active provider/model).

```toml
[routing]
interactive = "ollama/muse-glimmer-1.5"   # provider/model, same syntax as [fallback] chain entries
scheduled   = "ollama/muse-glimmer-1.5"
subagent    = "ollama/muse-glimmer-1.5"
escalate_to = "opencode/deepseek-v4.1-flash"
scheduled_cloud = false                    # default false
```

- Values use the existing `provider/model` syntax of `[fallback] chain`. Unknown provider or model is a boot-time config error naming the key (see §4), never a silent fall-through to Active.
- A sticky per-bot/per-persona model (e.g. the finance bot on cloud) still wins over the lane default: explicit persona configuration is more specific than lane.
- An explicit user switch of the Active model mid-conversation applies to the interactive lane only; it does not move scheduled or subagent lanes.

### 2. Bounded quality escalation (M2)

- When a run on a local (or any non-escalation-target) model hits a hard quality signal, the host may escalate **once** to `escalate_to`, continuing from the existing checkpoint summary (the same `[CHECKPOINT]` mechanism auto-continue uses). The escalated segment gets its own bounded iteration budget; it does not reset the run's wall-clock cap.
- **No side-effect replay.** Escalation continues from the checkpoint; completed tool calls are summarised as done, never re-executed. Publish-type scheduled runs stay fail-closed: escalation never converts a gate-held draft into a published one.
- Escalation is disabled when `escalate_to` is unset. There is no implicit cloud target.
- **Scheduled lane:** escalation additionally requires `scheduled_cloud = true`. Default `false`: background jobs never send transcripts off-machine or spend quota unless the user opts in. Interactive and subagent lanes escalate when `escalate_to` is set.
- Escalation does not chain: the escalated segment failing is a normal stop/gate, not a second escalation. Fallback (ADR-0012/0074) still applies to call failures within each segment.
- Order of last resorts in one run: local segment → auto-continue segments (existing caps) → one escalation segment → gate/stop. Escalation is tried before bothering the user, but after the cheap local retries.

### 3. Observability (M3)

- Every run records: lane, starting provider/model, routing reason (`lane_default`, `active_default`, `persona_sticky`, `user_switch`, `escalation:<signal>`, `fallback:<class>`), escalated or not, and final provider/model. Stored with the run record and exposed in portal `/api/stats` alongside `promptBudget`.
- When any part of a reply was produced by a cloud model after escalation, the reply carries a short marker (e.g. `☁️ escalated: <model>`) so the user can see the transcript left the machine. Fallback-to-cloud on call failure gets the same marker; local-only replies carry no marker.
- Logs name lane/model/reason in one line per segment; no transcript content in routing logs.

### 4. Config validation (M4)

At config load, hard errors (boot fails, naming the offending key):

- Duplicate `[[provider]]` names.
- `[routing]` values naming an unknown provider.
- `escalate_to` equal to a lane default (escalating to the same model is a no-op loop).

Warnings (boot continues, logged and shown in portal settings):

- A provider whose base URL is loopback/LAN (local) without an explicit `context_window` — the cloud-sized default is almost certainly wrong for it.
- `scheduled_cloud = true` with no `escalate_to` (dead config).

### 5. Fallback cooldown (M5)

- A fallback entry that returns a quota/credit-class error (ADR-0074 classes, incl. 402) enters cooldown (default 30 minutes, `[fallback] cooldown_secs`, 0 disables): subsequent runs skip it without a call, logging the skip once per cooldown window.
- Cooldown is per provider/model entry, in-memory only (restart clears it), and never applies to the lane's starting model — if the primary is quota-dead, that must surface, not be hidden.
- A successful call through an entry clears its cooldown immediately.

### 6. Precedence

Highest first; first match wins for a run's starting model:

1. Explicit per-run override (future per-scheduled-task model; not in this cut).
2. Persona/bot sticky model.
3. Lane default from `[routing]`.
4. Active provider/model (today's behaviour).

Escalation and fallback then apply within the run as in §2/§5. Tool RAG routing is orthogonal and unchanged: whichever model runs, tool schemas are routed against that model's window, re-routed on escalation/fallback exactly as on today's fallback walk.

### 7. Escalation rate as a release metric

- v1.1.0 readiness requires the interactive+scheduled escalation rate over the observation window to be in the **10–20% order or below**. Above that, the conclusion is "local model not ready", not "routing works" — escalation must not launder the 2026-12-24–26 re-observation blockers (max-iterations, unfaithful ledger) into a pass.
- Rollout: M1+M3 first (lane defaults + observability, no behaviour change when unconfigured), shadow-log escalation decisions for several days (log "would escalate: <signal>" without acting), then enable M2. M4/M5 can land with M1.
- The rate is reported per lane; scheduled escalation (when enabled) is reported separately because it spends quota unattended.

## Consequences

- Scheduled jobs stop following interactive model switches; the "switched to cloud in chat, tonight's jobs burned quota" failure class disappears once `[routing] scheduled` is set.
- Local-model quality failures get one bounded, visible second chance instead of a gate; the user sees the ☁️ marker and the rate tells us whether the local model is actually carrying daily work.
- New config surface is five optional keys; zero-config installs behave exactly as today.
- Risks: checkpoint quality bounds escalation quality (an unfaithful ledger misleads the cloud segment too — ledger fidelity stays its own work item); escalation sends transcript context off-machine, hence opt-in target, scheduled default off, and reply marker.

## Alternatives considered

- **Complexity classifier routing** (predict hard tasks up front, route straight to cloud): deferred. Without escalation data we do not know which tasks actually fail locally; a classifier now would encode guesses. Revisit after one release of escalation telemetry.
- **Per-task model fields first:** useful (Should list) but does not fix lane drift or quality failure; lane defaults cover the common case with five keys.
- **Automatic cloud retry on any local failure:** rejected — unbounded quota spend and silent off-machine transcripts; the bounded, signal-gated, marked version above is the acceptable form.
