# ADR-0075: Opt-in Hub restart-resume and auto-resume caps

- **Status:** Proposed
- **Revision:** Product Soft ACCEPT 2026-12-08 ~20:28 HKT (Asia/Hong_Kong) on this draft text, including Continue creating a new job whose `restart_resumable` is set again at create (not forced copy of the old flag). Status stays **Proposed** until this docs-only PR lands. This PR does not implement the decision, change official runtime config, or authorize land, tag, deploy, or implementation.
- **Date:** 2026-12-08
- **Issues:** [#467](https://github.com/chinkan/RustFox/issues/467) (required companion: cap schedule auto-continues and keep `attempts` monotonic). [#468](https://github.com/chinkan/RustFox/issues/468) and [#469](https://github.com/chinkan/RustFox/issues/469) are related runaway pressure only and are **out of scope** here.
- **Amends / extends:** [ADR-0069](./0069-interactive-background-tasks.md) Decision 7, by adding an opt-in flag. The Decision 7 default, that boot fails interrupted `running` background jobs with a notification and does not resume them, stays in force for every job whose flag is false (the default). [ADR-0067](./0067-scheduled-auto-resume.md) is amended for the stale queued `pending_reruns` heal and for the per-chain auto-continue cap with monotonic `attempts`. The source ADR files are not edited by the draft that introduces this ADR; the amendment text lives here.
- **Does not amend:** [ADR-0069](./0069-interactive-background-tasks.md) Decisions 1–6 and 8–15, including the three-running-slot cap, the queued hard cap of 10, the phrase rule for queued items, and Option A delivery / isolation. The Decision 7 queued-row rule (queued rows survive boot but do not auto-start) is also unchanged. [ADR-0059](./0059-schedule-run-not-in-interactive-context.md) schedule-history contract.
- **Related:** [ADR-0013](./0013-dead-letter-rerun-queue.md) (dead-letter rerun queue), [ADR-0024](./0024-scheduler-run-timeout.md), [ADR-0039](./0039-scheduler-timeout-transcript-continue.md) (mid-run persist). ADR-0070 (#463), ADR-0071, ADR-0072, ADR-0073, and ADR-0074 are unpublished and are not used or bound here. This ADR does not bind or land #466.
- **Product lock:** Kan chose the restart-resume direction at about 20:23 HKT on 2026-12-08, relayed by the Product Owner. At about 20:26 HKT on 2026-12-08, Kan independently corrected it (message t1449u): 「Resume 定義應該加支flag 比ai agent 自己決定，不自動resume 咁就唔反之前adr」. That correction **supersedes** the 20:23 reading that all Hub jobs would auto-resume. Product Owner grill Rounds 1, 2, and 3 locked the decisions below, and Round 3 locked the opt-in flag.
- **Research:** `/workspace/research/rustfox-restart-resume-2026-12-08.md` and the Tech Lead dig of 20:09 HKT on 2026-12-08. Code citations are from tip [`f94f8524`](https://github.com/chinkan/RustFox/commit/f94f8524b11710fe0520dc9a30dc22e629a6dd06) (`main`, 2026-12-08).

## Context

On 2026-12-08, Kan approved a restart at 20:00:39 HKT. systemd stopped `rustfox.service` at 20:01:18 HKT and started it again at 20:01:22 HKT. Work that was in flight did not continue:

- **Hub background jobs (ADR-0069 Option A).** ADR-0069 Decision 7 requires boot to mark still-`running` or `cancelling` `background_tasks` as `failed` with reason `interrupted (process restart)`, to notify once, and not to resume a mid-flight loop or reuse the ADR-0067 path. Queued rows may survive in SQLite but must not auto-start on boot. This behaviour is by design at tip `f94f8524` (`src/background.rs` `fail_interrupted`, `src/background_run.rs` `notify_interrupted_background`).
- **Scheduled mid-run auto-resume (ADR-0067).** The scheduled run `5b7a79d8` of task `2d557a52` was marked `interrupted by restart`. Its mid-run checkpoint (`queue_id=midrun:5b7a79d8-…`, `stop_kind=mid_run`, saved at 11:59:57 UTC, about one minute before the stop) was still present after boot, but boot did not continue it. A stale `pending_reruns` row, `ea8078fe`, for the **same task** but an **older** `original_run_id` (`54ba166a`), with `state=queued`, `attempts=1`, and `fail_reason` max-iterations auto-resume, blocked both restore paths: `attach_checkpoint` looked up the checkpoint by that older `original_run_id` and attached nothing, and `resumable_latest_per_task()` then skipped the mid-run because `has_live_control_row(task)` was true. The mid-run checkpoint was orphaned.
- **Interactive mid-turn work.** An ordinary Telegram / Portal interactive turn that is cut mid-flight is lost. There is no interactive checkpoint. This stays as it is in this cut.

Kan first asked for Hub background jobs to resume after a restart. He then corrected the direction at about 20:26 HKT: resume should be controlled by a flag that the AI agent sets itself, so that the default stays "no resume" and the earlier ADR still holds. This ADR therefore **extends** ADR-0069 Decision 7 with an opt-in `restart_resumable` flag instead of changing its default. The opt-in resume also needs a runaway cap that is monotonic in the same way as #467 (MaxIterations auto-resume recycle that resets `attempts=0`). The ADR-0067 stale-pending gap is fixed in the same ADR, because a reliable restore depends on boot choosing the newest checkpoint.

## Terms

- **Hub restart-resume:** On process start, automatically continuing an ADR-0069 Hub background job (`background_tasks`) that was `running` when the process stopped **and was created with `restart_resumable=true`**, from a usable mid-run checkpoint, under this ADR's cap.
- **Schedule auto-resume:** The ADR-0067 path that automatically continues a scheduled task from its checkpoint after a timeout, max-iterations, or process-restart stop, through `pending_reruns` and the boot plus 60-second restore tick. It does not use `restart_resumable`.

This ADR uses these two terms in the body and avoids the vague phrase "silent resume".

## Decision

### 1. Opt-in flag `restart_resumable` (extends ADR-0069 Decision 7)

- `background_tasks` gains a boolean field `restart_resumable` (physical column naming may be normalized at implementation). **Default: `false`.**
- The flag is set **only by the agent**, through a tool parameter when the Hub background job is created or enqueued. If the parameter is omitted, the flag is `false`.
- The flag is **immutable after create**. No later steer, retry, or resume changes it. A job that needs the other value is a new job.
- A Portal or Telegram human UI toggle for the flag is a later cut and is not part of this ADR.
- Hub only. Scheduled tasks do not get this flag and keep the ADR-0067 path (Decision 10).
- The Hub inspect / list view shows the flag, so the owner can see which jobs may resume after a restart.

### 2. Boot behaviour for Hub jobs (keeps the ADR-0069 Decision 7 default)

On process start, a Hub job gets **Hub restart-resume** only when **all** of these are true:

1. Its status was `running` (not `cancelling`).
2. `restart_resumable=true`.
3. It has a usable mid-run checkpoint (Decision 3).
4. Its frozen auth / delivery target is still valid (Decision 8).
5. It is under its N = 3 lifetime cap (Decision 6).
6. A running slot is available under the three-running-slot cap, oldest first (Decision 5). If not, it waits for a slot.

Otherwise:

- **`restart_resumable=false` and interrupted while `running`:** keep the current ADR-0069 Decision 7 behaviour. Mark it `failed` with reason `interrupted (process restart)` and notify. Do not resume. This is the default for every Hub job.
- **`restart_resumable=true` but no usable mid-run checkpoint:** keep the Decision 7 fail and notify. Never fabricate a resume from a state that was not checkpointed.
- **`cancelling`:** the owner has already asked the job to stop. Mark it terminal (`cancelled`, or `failed` with reason `interrupted while cancelling`), whatever the flag says. Do not perform Hub restart-resume. A cancelling job does not consume the cap.
- **`queued` across boot:** unchanged. Queued rows may remain in SQLite, but they **must not** auto-start on boot, whatever the flag says. A queued job starts after boot only when the owner explicitly asks, or when a later accepted ADR says otherwise. In-process auto-start still applies only to jobs queued during the same process lifetime.

Hub restart-resume is Hub-owned. It does not dispatch through the ADR-0067 scheduled queue, and ADR-0067 does not dispatch Hub jobs.

### 3. Checkpoint prerequisite

- **Ship gate:** Hub background jobs must write a mid-run checkpoint synchronously after each completed tool, before the next tool starts, equivalent to the ADR-0067 `on_tool_completed` mid-run persist (ADR-0067 Decision 4). Do not write a resumable checkpoint mid-tool or mid-LLM-stream. An in-flight tool that did not complete stays un-rerun, and the resumed job continues from the last completed tool.
- If the process stops before any tool has completed, the job has no usable mid-run checkpoint and is failed with a notification.
- "Usable" means a mid-run checkpoint that belongs to this `background_task_id`, was written after its last completed tool, and can be loaded without error. A checkpoint that cannot be loaded counts as no usable checkpoint.

### 4. Owner notification

- Hub restart-resume has **no confirm gate**. An eligible job continues automatically.
- Boot sends **one** best-effort owner notification. Its "resumed" and "waiting for a slot" groups list only jobs that actually resumed or are waiting for a slot; every job in those groups has `restart_resumable=true`. Jobs list their goal and `background_task_id`.
- Jobs that keep the ADR-0069 Decision 7 fail-and-notify behaviour (flag false, no checkpoint, cancelling, cap reached, invalid target) are reported as they are today, as interrupted or failed.
- Notification is best-effort. If it cannot be delivered, the resume decisions already made stand.

### 5. Running-slot cap at boot

- The ADR-0069 cap of at most **three** `running` background jobs per session identity still applies to Hub restart-resume.
- If more than three Hub jobs on one identity are eligible for Hub restart-resume at boot, fill the three running slots **oldest first** (by original enqueue / start order of the `background_task_id`).
- The remaining eligible jobs stay resumable in a waiting state, named `queued_for_restart_resume` (physical naming may differ). When a running slot frees, the oldest waiting job continues automatically from its checkpoint, without another process restart and without an owner action. This waiting state is not the ADR-0069 `queued` state: it applies only to jobs that were `running` when the process stopped, have `restart_resumable=true`, and have a usable checkpoint. It does not reopen auto-start of ADR-0069 queued rows.
- Each Hub restart-resume counts toward the job's lifetime cap (Decision 6), whenever it starts. A later process restart is a separate boot and is evaluated again under these rules.

### 6. Hub restart-resume lifetime cap

- Each `background_task_id` may have at most **N = 3** successful Hub restart-resume attempts over its lifetime. The counter is persisted on the job and is **monotonic**: it never resets to 0 for the same `background_task_id`.
- When an eligible job would be Hub restart-resumed for a fourth time, do not resume it. Mark it `failed` with reason `restart-resume cap reached` and notify the owner that the cap is reached.
- Hub background jobs do **not** get a fresh MaxIterations budget and do not get unbounded MaxIterations recycle in this cut. The Hub restart-resume cap is the only Hub recycle rule added here.
- An attempt counts as a successful Hub restart-resume when the job is actually dispatched to continue from its checkpoint. Attempts that are refused before dispatch (flag false, no usable checkpoint, invalid auth or target, cancelling) do not count.

### 7. After the cap: Continue creates a new job

- After the cap is reached, an owner **Continue** starts a **new** background job with a new `background_task_id` and a fresh N = 3 counter.
- The old job's checkpoint may be referenced by the new job as **read-only** context. The new job does not inherit the old job's counter, and the old job does not return to `running`.
- Because the flag is immutable after create, the new job's `restart_resumable` value is chosen when the new job is created and cannot change afterwards.
- Continue must not reset the counter of the same `background_task_id`. A Continue that reused the same id would allow unbounded recycle and is rejected.

### 8. Auth and delivery target at resume time

- Before a Hub restart-resume is dispatched, check that the frozen bot / Portal principal and the frozen delivery target are still valid, using the same meaning of "still valid" as ADR-0069 Decision 7.
- If auth or the target is invalid, do not resume. Mark the job `failed` and notify. It does not count as a successful resume, and it is not retried automatically.

### 9. Stale pending heal (amends ADR-0067)

- If a scheduled `task_id` has a newer mid-run checkpoint, but a queued `pending_reruns` row for the same task is keyed to an older `original_run_id`, the restore path must **supersede or abandon** the stale queued row, or **rebind** it to the latest resumable checkpoint, and then dispatch the newest mid-run checkpoint.
- A stale queued row must not block the newer mid-run through `attach_checkpoint` filtering on the old `original_run_id`, or through `has_live_control_row(task)` making `resumable_latest_per_task()` skip it.
- The heal must not wait for the stale row to age out or change state on its own.
- ADR-0067 Decision 9 (one active run per task) is kept: after the heal, exactly one control row drives the continue, and it drives the newest checkpoint. A superseded stale row must not later fire a second copy of the same task.

### 10. Schedule auto-resume cap (#467 companion; amends ADR-0067)

- Scheduled tasks do not use `restart_resumable`. Schedule auto-resume keeps the ADR-0067 behaviour, plus the heal in Decision 9 and the cap below.
- Each logical Schedule auto-resume chain, keyed by the `original_run_id` / `pending_reruns` chain of one scheduled run, allows at most **3** auto-continues in total. Timeout and MaxIterations auto-continues **share** this cap.
- After the third auto-continue, the next stop that would auto-continue puts the chain in `awaiting_user` instead. The owner (or an explicit Continue) decides what happens next.
- `attempts` is **monotonic**. Requeue, rebind, or supersede must never reset `attempts` to 0. When a stale row is superseded or rebound, the chain's count carries over to the row that continues it.
- The default of 3 is locked by this ADR. Making it configurable later is allowed, but the default stays 3.

### 11. Interactive mid-turn work

- Ordinary Telegram and Portal interactive turns that are cut mid-turn by a process restart are **not** resumed. Changing interactive mid-turn behaviour needs a separate Kan GO and a separate ADR.

### 12. Separate counters

- The Hub restart-resume counter (per `background_task_id`, N = 3) and the Schedule auto-resume counter (per logical chain, 3) are **separate**. They do not share a counter, and one does not consume or reset the other.

## Amendments (descriptive; source ADRs are not edited here)

- **ADR-0069 Decision 7, boot bullet:** extended, not repealed. "On process start: mark still-`running` or `cancelling` `background_tasks` as `failed` … Do **not** … resume a mid-flight loop" remains the default. The new opt-in exception: a `running` row with `restart_resumable=true` and a usable mid-run checkpoint may get Hub restart-resume under Decisions 2–8 of this ADR. A `cancelling` row is terminal without resume.
- **ADR-0069 Decision 3, data model:** add the boolean fact `restart_resumable`, default `false`, set at create and immutable afterwards.
- **ADR-0069 Decision 7, queued bullet:** unchanged. Queued rows survive boot but must not auto-start on boot.
- **ADR-0069 Decision 7, in-process auto-start and phrase rule:** unchanged.
- **ADR-0067 Decision 10 (queue id):** add that a queued `pending_reruns` row keyed to an older `original_run_id` is superseded, abandoned, or rebound when a newer mid-run checkpoint exists for the same task, and that restore dispatches the newest mid-run checkpoint (Decision 9 of this ADR).
- **ADR-0067 Decision 2 (when) and Decision 6 (iteration budget):** add the per-chain cap of 3 auto-continues shared by timeout and max-iterations, `awaiting_user` after the cap, and monotonic `attempts` (Decision 10 of this ADR). The Decision 6 budget formula is not otherwise changed; the cap limits how many times a chain may be auto-continued.

## Consequences

- The default restart behaviour of Hub background jobs does not change: an interrupted `running` job is failed and the owner is notified, as ADR-0069 Decision 7 requires.
- When the agent creates a Hub job with `restart_resumable=true`, and the job was `running` with at least one completed tool, a process restart continues it from its last completed tool. The owner is told once which jobs resumed.
- Because the agent chooses the flag, the agent decides which long jobs are worth resuming after a restart. The owner can see the choice in inspect / list.
- A process that keeps restarting cannot recycle one flagged Hub job forever: each `background_task_id` gets at most three Hub restart-resumes, and an owner Continue after that starts a new job.
- Queued Hub jobs still never surprise-start on boot.
- The 2026-12-08 incident class (a stale queued `pending_reruns` row hiding a newer mid-run checkpoint for the same scheduled task) is fixed: restore picks the newest checkpoint.
- Schedule auto-resume cannot recycle forever by resetting `attempts` to 0. After three auto-continues, a chain waits for a person.
- Hub background jobs must persist mid-run checkpoints after each completed tool. This adds synchronous writes to the Hub tool loop, the same cost ADR-0067 accepted for scheduled tools.

## Acceptance

1. Process restart with a `running` Hub job that has **`restart_resumable=true`** and a usable mid-run checkpoint: the job continues automatically from that checkpoint, and the one best-effort owner notification lists it as resumed. `queued` Hub rows from the previous process lifetime do not auto-start on boot.
2. Default flag: a `running` Hub job created without the flag (`restart_resumable=false`) keeps the ADR-0069 Decision 7 behaviour. It is marked `failed` with `interrupted (process restart)`, the owner is notified, and it is not resumed.
3. A `cancelling` Hub job interrupted by restart becomes terminal (`cancelled`, or `failed` interrupted while cancelling) and is not resumed, whatever the flag says.
4. A `running` Hub job with `restart_resumable=true` but no usable mid-run checkpoint is marked `failed` with `interrupted (process restart)` and the owner is notified. It is not resumed.
5. A fourth Hub restart-resume of the same `background_task_id` does not happen. The job is marked `failed` with reason `restart-resume cap reached`, and the notification says the cap is reached. An owner Continue after that creates a new `background_task_id` with a fresh N = 3.
6. Schedule auto-resume: a fourth auto-continue on the same logical chain does not happen, and `attempts` is not reset to 0. The chain becomes `awaiting_user`. Timeout and MaxIterations auto-continues share the count.
7. A stale queued `pending_reruns` row keyed to an older `original_run_id`, with a newer mid-run checkpoint for the same task, results in the newer mid-run checkpoint being restored. A regression test reproduces the 2026-12-08 shape: task `2d557a52`, stale queued pending `ea8078fe` (older `original_run_id` `54ba166a`), mid-run checkpoint of run `5b7a79d8`.
8. An ordinary Telegram / Portal interactive turn cut mid-turn by a restart is still not resumed.
9. Ship gate: a Hub background job writes a mid-run checkpoint synchronously after each completed tool. A test shows the checkpoint exists after a tool completes and before the next tool starts.
10. Docs: ADR-0075 is Proposed. It records that it amends / extends ADR-0069 Decision 7 with the opt-in flag and amends ADR-0067, includes the #467 rules, and lists #468 / #469 as out of scope.
11. Boot with more than three eligible Hub jobs on one identity: the three oldest fill the running slots, the rest wait in `queued_for_restart_resume` and continue when a slot frees, and the single notification lists all resumed and waiting jobs.
12. Hub restart-resume and Schedule auto-resume caps and counters are separate. Reaching one does not consume or reset the other.
13. Flag rules: a new Hub job defaults to `restart_resumable=false`; the agent tool can set it to `true` at create / enqueue; a later attempt to change it is refused or ignored; inspect / list shows the value; scheduled tasks have no such flag.

Additional checks:

- Auth or delivery target invalid at resume time: the job is not resumed, is marked `failed`, is notified, does not count toward N, and is not retried automatically.
- The resume notification lists only jobs that resumed or are waiting for a slot, and all of them have `restart_resumable=true`.
- Superseding or rebinding a stale `pending_reruns` row keeps the chain's `attempts` count and does not allow a later second copy of the same task.

## Non-goals

- Implementing this ADR, assigning Dev, opening a branch, or landing a docs PR in the same change as this draft.
- Changing the default ADR-0069 Decision 7 boot behaviour for Hub jobs that do not opt in.
- A Portal or Telegram human UI toggle for `restart_resumable` (later cut).
- Adding `restart_resumable` to scheduled tasks.
- Interactive Telegram / Portal mid-turn true resume.
- #468 per-subagent dispatch cap.
- #469 loop-detector hash of the agent name.
- Binding or landing #466 or the ADR-0074 implementation.
- Official config changes, tags, or deploys.
- Auto-start of queued Hub rows on boot.
- Resetting the Hub N = 3 counter on the same `background_task_id` through Continue.
- Giving Hub background jobs a fresh MaxIterations budget or unbounded recycle.
- Numbering this ADR 0070–0074.

## Grill disposition

Product Owner grill Rounds 1, 2, and 3 on 2026-12-08 locked every item in this ADR.

- **Round 1** locked: boot scope limited to interrupted running jobs with a checkpoint, the no-checkpoint fail and the checkpoint ship gate, auto-continue with one notification and no confirm gate, the Hub N = 3 lifetime cap with monotonic attempts and the stale-pending heal, and one ADR-0075 covering the ADR-0069 boot rule, the ADR-0067 amend, and the #467 companion, with #468 / #469 out of scope.
- **Round 2** locked: the terms "Hub restart-resume" and "Schedule auto-resume", cancelling as terminal, oldest-first slot fill with waiting jobs, the Schedule cap of 3 shared by timeout and max-iterations with `awaiting_user` after, supersede / rebind of stale pending rows with a `2d557a52`-shaped regression test, Continue after the cap as a new job, no resume on invalid auth or target, and separate Hub and Schedule counters.
- **Round 3** locked, after Kan's 20:26 HKT correction: the opt-in `restart_resumable` flag, default `false`, set only by the agent tool parameter at create / enqueue, immutable after create, with a human UI toggle left to a later cut. Hub restart-resume requires the flag plus `running`, a usable checkpoint, valid auth / target, the N = 3 cap, and a free slot. Flag-false jobs keep the ADR-0069 Decision 7 fail and notify. Schedule does not use the flag.

No grill items remain open. Status is **Proposed**, awaiting Product Soft review of this draft. A later docs PR and an implementation GO are separate steps. No Dev is assigned by this draft.

## Rejected alternatives

- Resuming every interrupted `running` Hub job after a restart, without a flag. Rejected by Kan's 20:26 HKT correction, because it would contradict ADR-0069 Decision 7. Replaced by the opt-in flag.
- Keeping ADR-0069 Decision 7 with no opt-in at all. Rejected: Kan wants the agent to be able to mark long jobs as restart-resumable.
- A human-set Portal / Telegram toggle for the flag in this cut. Deferred to a later cut; the agent sets the flag at create.
- Letting the flag change after create. Rejected: immutable after create.
- Applying the flag to scheduled tasks. Rejected: Schedule keeps the ADR-0067 path and the #467 cap.
- Hub restart-resume of `cancelling` jobs. Rejected: the owner had already asked the job to stop.
- Auto-starting queued Hub rows on boot. Rejected: the queued rule of ADR-0069 Decision 7 is kept.
- A confirm gate before Hub restart-resume. Rejected: auto-continue with one best-effort notification.
- Resuming a flagged Hub job that has no usable mid-run checkpoint by replaying from the start. Rejected: never fake a resume.
- A fresh MaxIterations budget or unbounded recycle for Hub background jobs. Rejected in this cut.
- An owner Continue that resets the counter on the same `background_task_id`, or otherwise lets the same id keep resuming past N = 3. Rejected: Continue is a new job.
- Waiting for a stale queued `pending_reruns` row to age out on its own. Rejected: the heal is explicit and immediate.
- Separate ADRs for the ADR-0069 extension and the ADR-0067 amend. Rejected: one ADR-0075, one grill, and one later land path.
- Binding #468, #469, or #466 / ADR-0074 into this ADR. Out of scope.
