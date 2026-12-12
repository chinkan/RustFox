# ADR-0076: Quiet long-work notices and Hub promote policy

- **Status:** Proposed
- **Date:** 2026-12-09
- **Amends:** [ADR-0067](./0067-scheduled-auto-resume.md) Decision 5, notice policy only. That decision allows one informational message saying the scheduled task timed out or hit max iterations and will auto-continue. This ADR withdraws that user-facing message. Those per-segment lines are log-only. The user gets one terminal notice for the chain. The source ADR files are not edited by the draft that introduces this ADR; the amendment text lives here.
- **Does not amend:** [ADR-0069](./0069-interactive-background-tasks.md) Decision 12 (start-of-turn classification, the closed table, and the explicit background phrases). [ADR-0075](./0075-hub-restart-resume-and-auto-resume-caps.md), including the `restart_resumable` default of false and the schedule auto-continue chain cap of 3. [ADR-0067](./0067-scheduled-auto-resume.md) Decision 4 (checkpoint after each completed tool) and Decision 6 (iteration-budget formula). [ADR-0069](./0069-interactive-background-tasks.md) Decision 7 (fail and notify on process restart when the flag is false). [ADR-0059](./0059-schedule-run-not-in-interactive-context.md). [ADR-0052](./0052-interactive-lane-during-scheduled-run.md). [ADR-0038](./0038-scheduler-human-gate-copy-inline.md) for gates that did not auto-continue.
- **Related:** [ADR-0067](./0067-scheduled-auto-resume.md), [ADR-0069](./0069-interactive-background-tasks.md), [ADR-0075](./0075-hub-restart-resume-and-auto-resume-caps.md), [#467](https://github.com/chinkan/RustFox/issues/467), and open pull request [#471](https://github.com/chinkan/RustFox/pull/471) (ADR-0075 implementation, not landed). ADR-0070, ADR-0071, ADR-0072, ADR-0073, and ADR-0074 are unpublished and reserved elsewhere. This ADR does not reuse those numbers and does not bind them. Code citations for current `main` are from [`73708e1`](https://github.com/chinkan/RustFox/commit/73708e1df1877aed3da560f3bf7867906b06b989). Observations about #471 are from tip `05d7b78d` and are not behaviour on `main`.
- **Product lock:** Product locked the baseline in this ADR on 2026-12-09. Status stays **Proposed**. This document is not an implementation GO. The pull request that adds this file is docs only. It does not implement the decision, change runtime config, or authorize a tag or a deploy.

## Context

Long interactive work and long scheduled work already checkpoint completed tools and can continue. What the user sees does not yet match a quiet run: scheduled auto-continue sends a Telegram line on every timeout or max-iterations segment, and interactive work becomes a Hub background job only when ADR-0069 Decision 12 says so at the start of a new turn.

On `main` at `73708e1`:

- `auto_resume_notice` in `src/scheduler/auto_resume.rs` returns one of these strings for a timeout or a max-iterations stop, and returns nothing for a mid-run process-restart stop:

  ```text
  Scheduled task timed out ({detail}) and will auto-continue.
  Scheduled task hit max iterations ({detail}) and will auto-continue.
  ```

- `src/main.rs` sends that string with `send_schedule_reply` whenever `BindOutcome::Ready` continues a scheduled task. The same arm also logs `Scheduled task {} will auto-continue from checkpoint (queue {qid})`.
- There is no schedule chain cap on this SHA. ADR-0075 Decision 10 specifies a cap of 3 shared by timeout and max-iterations, then `awaiting_user`, with monotonic `attempts`. That cap is not implemented on `main`.
- Hub admission is the ADR-0069 path: `classify_new_turn` in `src/background.rs` runs at the start of a new turn. A long classification ACKs, spawns the job, releases the interactive lane, and delivers one final result. A turn that misses the closed table stays on the interactive lane.
- `restart_resumable` is not in the `main` tree. ADR-0075 specifies it, default false.

Open pull request [#471](https://github.com/chinkan/RustFox/pull/471) (tip `05d7b78d`, base `73708e1`, not merged) implements ADR-0075. On that tip, `MAX_AUTO_CONTINUES` is 3. `BindOutcome::AwaitingUser` only logs `Auto-resume cap reached for {}; chain is awaiting_user` and does not send Telegram. `auto_resume_notice` is unchanged, so each in-cap continue still sends the "will auto-continue" line. Telegram `start_long_background` and Portal admission pass `restart_resumable: false`. The agent create tool may set the flag true, which is the ADR-0075 rule. This ADR does not review, retarget, or merge #471. It records the notice policy that comes after that cap.

Checkpoint durability and chat occupancy are separate. Keeping the checkpoint and the auto-continue does not by itself quiet Telegram. Releasing an interactive Hub job from the conversation lane does not by itself resume that job after a process restart.

## Terms

- **Detach-to-background:** The ADR-0069 Hub path for a new interactive turn that is already classified as long: send the ACK (or the queue announcement), spawn the job, release the interactive conversation lane, and send one terminal result. This is not resume-after-process-restart.
- **Schedule auto-resume:** The ADR-0067 path that continues a scheduled task from its checkpoint after timeout, max-iterations, or a process-restart stop. ADR-0075 adds the chain cap of 3. Schedule auto-resume does not use `restart_resumable`.
- **Per-segment notice:** A user-facing chat message of the form `Scheduled task hit max iterations ({detail}) and will auto-continue.` or `Scheduled task timed out ({detail}) and will auto-continue.`
- **Terminal notice:** The single user-facing chat message for how the chain ended: success, failure, or the chain cap moving the schedule to `awaiting_user`.
- **P0:** Promote interactive work to Hub only at the start of a new turn, using the existing ADR-0069 Decision 12 classification. This is the policy in this ADR.
- **P1:** A later cut, out of scope here, in which the user asks mid-turn to move the remainder into Hub.
- **P2:** Automatic mid-turn promotion, with no user ask and no start-of-turn match. Rejected.
- **User-facing chat:** Telegram messages, and Portal chat messages, that the user reads as the conversation.
- **Portal status surface:** A Portal list, inspect, or schedule status view that is not a chat message.

## Decision

### 1. Interactive long work stays on the Hub ACK-and-detach path (P0)

Interactive long work uses the existing ADR-0069 Hub path:

1. Classify at the start of a new turn.
2. When the turn is long, send the ACK or the queue announcement, spawn the background job, and release the interactive conversation lane (`user` lane and Portal `chat_busy`).
3. Send one terminal result when the job finishes (success text, or the existing failure notice).

Promotion to Hub in this cut is P0 only. It happens at the start of a new turn, through the classification ADR-0069 Decision 12 already locks: an explicit background phrase, the closed class-2 table, or the wiki-compile class in that decision. This ADR cites Decision 12 and does not amend it. It does not add shapes to the table. New shapes still require an amendment of ADR-0069 Decision 12.

### 2. Megajobs that miss the table stay on the interactive lane

A megajob that does not match ADR-0069 Decision 12 is short. It is not detached automatically. It keeps the interactive lane, including the existing iteration-cap apology (`max_iterations_user_text` in `src/scheduler/checkpoint.rs`) and, when queued messages remain, `step_limit_text` in `src/turn_gate.rs`. False-short cost stays the cost Decision 12 already accepted.

### 3. User-asked mid-turn promote is a later cut; automatic mid-turn promote is rejected

- **P1** (the user asks, mid-turn, to continue in the background) is a later cut. This ADR does not specify its checkpoint handoff, its copy, or its admission rules.
- **P2** (the host promotes mid-turn after some tool count or some elapsed time, without a start-of-turn match and without a user ask) is rejected.

No turn flips from short to long after it has started. That sentence in ADR-0069 Decision 12 stays.

### 4. Schedule checkpoint, auto-continue, and the chain cap stay

For scheduled work this ADR keeps:

- The ADR-0067 Decision 4 checkpoint, written synchronously after each completed tool, before the next tool starts. No mid-tool and no mid-LLM-stream checkpoint.
- Schedule auto-continue for timeout, max-iterations, and process-restart stops that already qualify under ADR-0067.
- The ADR-0067 Decision 6 iteration-budget formula. A max-iterations continue still gets a fresh full cap. A timeout or mid-run continue still gets the remaining budget, at least 1.
- The ADR-0075 Decision 10 chain cap of 3, shared by timeout and max-iterations, with monotonic `attempts`. After the third auto-continue, the next stop that would auto-continue puts the chain in `awaiting_user`. This ADR does not change the number 3.

### 5. Per-segment "will auto-continue" notices are log-only (amends ADR-0067 Decision 5)

Silence every per-segment user-facing notice of these forms, on Telegram and on Portal user-facing chat:

```text
Scheduled task hit max iterations ({detail}) and will auto-continue.
Scheduled task timed out ({detail}) and will auto-continue.
```

That includes the first continue in a chain and every later continue. The policy is not "send the first one, then go quiet."

Those lines stay in the operator log. The existing info line `Scheduled task {} will auto-continue from checkpoint (queue {qid})` stays a log line. A process-restart mid-run bind that already produces no `auto_resume_notice` stays without that chat line.

While the chain is still inside the cap, ADR-0067 Decision 5 still withholds an `awaiting_user` Retry gate for that segment. The user does not tap Retry to allow the next auto-continue. Only the permission to send the informational chat message is withdrawn.

### 6. Exactly one terminal notice per chain

Each schedule auto-resume chain produces exactly one terminal user-facing chat notice, for one of these outcomes:

| Outcome | User-facing chat |
|---|---|
| Success | The existing schedule completion notice, once. |
| Failure, including an unverified human gate (ADR-0067 Decision 8) | The existing failure or human-gate notice, once. |
| Chain cap, state `awaiting_user` (ADR-0075 Decision 10) | One new human-gate message, specified in Decision 7. |

In-cap continues add no chat message between the start of the chain and that terminal notice. A chain that succeeds on a later segment sends the success notice only. A chain that fails sends the failure notice only. A chain that exhausts the cap sends the cap human-gate only.

On the #471 tip the cap arm logs `Auto-resume cap reached for {}; chain is awaiting_user` and does not send a human-gate. That log line may stay. It does not replace the user-facing message in Decision 7. Decision 7 is a requirement of this ADR for the implementation that follows the cap. It is not a claim that #471 already sends the message.

### 7. Cap human-gate copy (proposed)

When the chain cap puts the schedule in `awaiting_user`, send one human-gate on the owning user-facing chat. For the Telegram-owned schedule that is one Telegram message. Portal user-facing chat follows the same rule when that chat is where the user reads the schedule outcome: one terminal message, and no per-segment "will auto-continue" line.

The message must say that the auto-continue budget is exhausted. The chain did auto-continue up to the cap, so the message must not say that the task did not retry. ADR-0038's reason sentence for a gate that truly did not auto-retry ("I did **not** retry automatically") is the wrong sentence for this gate. This ADR does not change ADR-0038 for those other gates.

The reply controls stay the ADR-0038 controls: inline Retry and Cancel where that skeleton already uses them, plus the text backup `retry` and `cancel`.

The exact sentences below are **proposed copy**. Product has locked the meaning, not this wording. An implementation uses this wording until Product replaces it with another sentence that keeps the same meaning.

```text
**Scheduled task stopped — auto-continue budget exhausted**

This scheduled task auto-continued from its checkpoint up to the auto-continue budget (3) and still did not finish. The auto-continue budget is exhausted, so I am waiting for you.

Reply:
• `retry` — run it once more
• `cancel` — leave it stopped

(id: `…`)
```

The `(3)` is the ADR-0075 default cap. If a later ADR makes the cap configurable, the sentence names the cap that was actually exhausted. This ADR does not make the cap configurable.

### 8. For schedule, "release the conversation" means quiet chat

A scheduled run already uses the scheduled lane and does not hold the interactive `user` lane (ADR-0052). There is no interactive conversation lease to drop when a scheduled segment continues.

For schedule, releasing the conversation means Decision 5: quiet user-facing chat during in-cap continues, then one terminal notice. No further lane change is required.

### 9. `restart_resumable` stays default false

This ADR does not change the ADR-0075 default. `restart_resumable` stays default false.

Telegram Hub admission and Portal Hub admission stay `restart_resumable=false`. On the unmerged #471 tip, Telegram `start_long_background` (`src/platform/telegram.rs`) and Portal admission (`AdmitRequest` in `src/portal/mod.rs`) pass `restart_resumable: false`. This ADR keeps that admission when the flag exists. The agent create tool may still set true at create, which is ADR-0075 Decision 1, and this ADR does not change that tool.

Detach-to-background does not require the flag. A Hub job admitted from Telegram or Portal with the flag false still ACKs, runs in the background, releases the interactive lane, and sends one terminal result. If the process dies, that flag-false job keeps the ADR-0069 Decision 7 / ADR-0075 behaviour: fail with `interrupted (process restart)` and notify once. That interrupt notice is the terminal notice for that job. This quiet-notice policy does not suppress it.

### 10. Portal status may show per-segment progress

Telegram user-facing chat and Portal user-facing chat both follow the quiet policy in Decisions 5 and 6.

Portal status surfaces may still show per-segment progress, including checkpoint progress, iteration accounting, and how many auto-continues the chain has used. That display is not a chat message and does not count as a per-segment notice. This ADR does not require a new status UI.

### 11. No one-tap "continue in background" on the interactive apology

This cut does not add a one-tap "continue in background" control after an interactive iteration-cap apology or after `step_limit_text`. The next user message is an ordinary new turn and is classified again under ADR-0069 Decision 12.

### 12. Sequence: chain cap first, then quiet notices

The implementation order is fixed:

1. The ADR-0075 chain cap lands on `main` first. Open pull request #471 is that implementation. It is not merged. This ADR's branch is based on `main` at `73708e1`, not on the #471 branch.
2. The quiet-notice change in this ADR is implemented only after that cap is on `main`.

Quiet notices without the chain cap would hide an unbounded auto-continue chain. The cap without this notice policy still sends up to three "will auto-continue" lines and, on the #471 tip, logs the cap without the human-gate in Decision 7. Both steps are required, in that order.

This ADR is docs only. It is not an implementation GO. It does not assign an implementer, open an implementation branch, or authorize a tag or a deploy.

## Amendments (descriptive; source ADRs are not edited here)

- **ADR-0067 Decision 5, notice sentence.** The sentence "One informational message may say the scheduled task timed out or hit max iterations and will auto-continue" no longer authorizes a Telegram or Portal chat message. Those per-segment messages are not sent. They are log-only. The user gets one terminal notice for the chain (Decision 6), and the cap outcome uses the human-gate in Decision 7. The source ADR files are not edited by the draft that introduces this ADR; the amendment text lives here.
- **ADR-0067 Decision 5, Retry gate while still auto-continuing.** Unchanged. A timeout or max-iterations stop that is still inside the chain cap does not open `awaiting_user` and does not ask the user to tap Retry for that segment.
- **ADR-0075 Decision 10.** Unchanged, and it is a prerequisite. The cap of 3 and the move to `awaiting_user` stay. This ADR adds the user-facing human-gate that Decision 10 does not word, and it removes the per-segment chat lines that ADR-0075 left in place.
- **ADR-0069 Decision 12.** Not amended. P0 uses that classification as written. Cited here so a later reader does not treat silence or detach as permission to widen the table or to promote mid-turn.

## Consequences

- A scheduled chain that auto-continues three times and then finishes sends one success notice. It does not send three "will auto-continue" lines.
- A scheduled chain that exhausts the cap sends one human-gate that says the auto-continue budget is exhausted, and the schedule waits in `awaiting_user`.
- Operators still see each continue in the log.
- Interactive work that matches ADR-0069 Decision 12 still ACKs, leaves the conversation lane, and reports once.
- Interactive work that misses that classification still occupies the interactive lane until it finishes or hits the existing step limit. It is not moved to Hub mid-turn.
- Telegram and Portal Hub jobs admitted by the user-facing chat path do not become restart-resumable because they were detached. Process death still fails and notifies those flag-false jobs.
- Portal status can show segment progress without putting that progress into chat.
- Implementing the quiet policy before the chain cap is on `main` would make an unbounded chain silent. The sequence in Decision 12 forbids that order.

## Acceptance

These checks apply to a later implementation. This docs pull request satisfies only the last item.

1. An in-cap timeout continue and an in-cap max-iterations continue each write an operator log line and send no Telegram message and no Portal chat message of the "will auto-continue" form, including the first continue in the chain.
2. A chain that reaches a normal schedule completion sends one success notice and no per-segment "will auto-continue" chat message.
3. A chain that hits a hard failure or an unverified human gate sends one failure or human-gate notice and no per-segment "will auto-continue" chat message.
4. The stop that moves a chain to `awaiting_user` because the auto-continue budget is exhausted sends one human-gate. The text says the auto-continue budget is exhausted. The text does not say the task did not retry. Until Product replaces it, the text is the proposed copy in Decision 7.
5. A new interactive turn that matches ADR-0069 Decision 12 still ACKs, releases the interactive lane, and sends one terminal result. A megajob that does not match stays on the interactive lane for the whole turn.
6. No host path promotes a running interactive turn to Hub because of tool count or elapsed time.
7. The interactive iteration-cap apology and `step_limit_text` gain no "continue in background" control.
8. `restart_resumable` default remains false. Telegram Hub admission and Portal Hub admission pass false. Detach-to-background of those jobs does not resume them after a process restart; flag-false jobs still fail and notify on process death.
9. Portal user-facing chat follows the same quiet rule as Telegram. A Portal status surface may show per-segment progress.
10. Docs: ADR-0076 is Proposed. It records the ADR-0067 Decision 5 notice amendment in this file. It does not edit ADR-0067, ADR-0069, or ADR-0075. It cites ADR-0069 Decision 12 and does not amend it. It states that quiet notices wait until the #471 chain cap has landed, and that this ADR is not an implementation GO.

## Non-goals

- Implementing this ADR, tagging, or deploying.
- Editing ADR-0067, ADR-0069, or ADR-0075.
- Changing the ADR-0075 chain cap of 3, or the ADR-0067 Decision 6 budget formula.
- Changing the ADR-0075 `restart_resumable` default, or setting that flag true on Telegram or Portal Hub admission.
- Amending ADR-0069 Decision 12, adding closed-table rows, or designing P1 mid-turn promote.
- A one-tap "continue in background" after the interactive iteration-cap apology.
- Interactive mid-turn resume across a process restart (ADR-0075 Decision 11).
- Merging Hub jobs into `pending_reruns`.
- A new workflow engine.
- Numbering this ADR 0070–0074, or binding those reserved numbers.
- Basing this document on the #471 branch. The implementation sequence still waits for that cap to land on `main`.

## Rejected alternatives

- Send the first "will auto-continue" line, then suppress the rest. Rejected: every per-segment line of that form is log-only, and the user gets one terminal notice.
- Keep a "will auto-continue" line on every in-cap segment. Rejected: that is the current `auto_resume_notice` behaviour this ADR withdraws.
- Ship the quiet policy on `main` before the chain cap. Rejected: the chain would continue without a user-facing trace and without a cap.
- Promote a running interactive turn to Hub automatically after N tools or a time limit (P2). Rejected.
- Detach megajobs that miss ADR-0069 Decision 12. Rejected: they stay on the interactive lane.
- Treat detach-to-background as resume-after-process-restart, or default Telegram and Portal Hub admission to `restart_resumable=true`. Rejected: the ADR-0075 default stays false.
- Reuse the ADR-0038 sentence "I did **not** retry automatically" for the cap human-gate. Rejected: the chain did auto-continue up to the cap. The cap message says the auto-continue budget is exhausted.
- Add a one-tap "continue in background" on the interactive iteration-cap apology in this cut. Rejected for this cut.
- Edit ADR-0067, ADR-0069, or ADR-0075 in place. Rejected: the amendment text lives in this ADR.
