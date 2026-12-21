# ADR-0077: Start-of-turn residual judgement and P3 model-tool detach

- **Status:** Proposed
- **Date:** 2026-12-10
- **Amends:** ADR-0071 (unpublished Proposed draft; reserved number, not in this tree) residual decision-model contract, for the start-of-turn residual judgement only: the residual call uses the already-configured local chat model, and this cut does not keep the ADR-0071 ~300ms hard budget or the ADR-0071 Decision 6 Portal opt-in download of a decision model. [ADR-0076](./0076-quiet-long-work-notices-and-hub-promote-policy.md) Hub promote policy, for one mid-turn exception named **P3 — model-tool detach**. The source ADR files are not edited by the draft that introduces this ADR; the amendment text lives here. ADR-0071 is an unpublished Proposed draft reserved elsewhere and is not in this tree.
- **Does not amend:** [ADR-0069](./0069-interactive-background-tasks.md) Decision 12 host-side tables (always-short, class 1, closed class 2, class 3) or Decision 15 English ACK / queue copy. [ADR-0076](./0076-quiet-long-work-notices-and-hub-promote-policy.md) quiet-notice policy (per-segment notices stay log-only; one terminal notice per schedule chain). [ADR-0076](./0076-quiet-long-work-notices-and-hub-promote-policy.md) rejection of P2. [ADR-0075](./0075-hub-restart-resume-and-auto-resume-caps.md) `restart_resumable` default false. [ADR-0020](./0020-mid-run-message-queue.md) mid-run steer. [ADR-0048](./0048-telegram-inbound-reply-to-active.md) quote composition.
- **Product lock:** Product Owner confirmed shared understanding on 2026-12-10 after grill rounds 1–3. Status stays **Proposed**. This document is docs only. It is not a land, tag, official-config, or WSL-deploy GO. Open docs pull request [#472](https://github.com/chinkan/RustFox/pull/472) (ADR-0076) and implementation pull request [#473](https://github.com/chinkan/RustFox/pull/473) stay unmerged unless a later land GO.
- **Related:** Code citations are from live `main` [`633de18202abc67ef4e41289bcfd9713f78f7652`](https://github.com/chinkan/RustFox/commit/633de18202abc67ef4e41289bcfd9713f78f7652).

## Context

Background admission for a new interactive turn is still the ADR-0069 Decision 12 host-side classifier (`classify_new_turn` in `src/background.rs`). The default is Short. A turn becomes Long at the start only when class 1 (explicit background phrases), the closed class-2 table, or class 3 (wiki compile, once shipped) matches. Everyday wording that should be a long deliverable often misses that closed table, so the background trigger rate stays low.

Widening the closed class-2 table, or adding more hardcoded background phrases, does not catch everyday wording. This ADR does not add or grow those phrases. The existing tables stay as instant host-side short-circuits.

Two later mechanisms address the miss, and they are not alternatives:

1. **Start of a new turn.** After the host-side tables miss, one short residual judgement by the already-configured local chat model: Short or Long.
2. **Mid-turn.** The main conversational model may call a new tool and ask the host to detach the remainder of the current interactive turn to Hub. That path is **P3 — model-tool detach**.

ADR-0071 already rejected using the main conversational agent as the start-of-turn classifier, and rejected implementing the residual judgement as a mid-turn tool of that agent, because the ACK would wait on the slow model and 👀 could already be showing. This ADR keeps that rejection for the **start-of-turn** residual judgement. It reopens the mid-turn-tool rejection only for P3, which is a detach of work already in progress, not a start-of-turn route.

ADR-0076 rejected P2 (automatic mid-turn promotion by the host after a tool count or elapsed time) and left P1 (the user asks, mid-turn, to continue in the background) as a later cut. P3 is neither. The main model asks through a host tool; the host executes only at a completed-tool boundary.

On `main` at `633de182`:

- The main conversational model already has `enqueue_background_task` (`src/background_tools.rs`). That tool starts a **new** Hub job from a `prompt`. It returns the notice and `background_task_id` to the model, so the interactive turn can continue. It may set `restart_resumable` true. It does not move the current turn's remainder and does not by itself release the interactive lane.
- Completed-tool checkpoint hooks exist for scheduled runs and for Hub jobs. The interactive main turn is not shown attaching that persist hook. P3 therefore snapshots the in-memory transcript at the completed-tool boundary when the detach is accepted. It does not require a prior durable write.
- `[agent] llm_request_timeout_secs` defaults to 180 seconds. That is an existing HTTP safety net, not a classification target.

## Terms

- **Residual turn:** A new interactive turn that the host-side always-short list, class 1, closed class 2, and class 3 did not decide.
- **Residual judgement:** One short call, at the start of that new turn, to the already-configured local chat model. Output is only Short or Long.
- **Already-configured local chat model:** The local chat / Ollama model slot already configured for conversation. Not a separate decision-model SKU, and not a new config key.
- **P0:** Promote to Hub only at the start of a new turn, through ADR-0069 Decision 12 plus the residual judgement in this ADR.
- **P1:** The user asks, mid-turn, to continue in the background. Still a later cut. Not specified here.
- **P2:** The host promotes mid-turn after a tool count or elapsed time, with no user ask and no model tool call. Still rejected.
- **P3 — model-tool detach:** The main conversational model calls `detach_remaining_to_background`. The host, at a completed-tool boundary, snapshots the transcript, admits a Hub job for the remaining objective, stops the interactive loop, and releases the interactive lane.
- **Completed-tool boundary:** After a tool has completed and before the next tool starts, and not during an LLM stream.

## Decision

### 1. One ADR, two halves

This ADR is one document for one product problem: background trigger rate is too low, and hardcoded phrases will not catch everyday wording.

- The start-of-turn half amends the ADR-0071 residual contract as stated below.
- The mid-turn half opens the P3 exception to the ADR-0076 promote policy.
- This ADR does not edit ADR-0071 or ADR-0076, and it does not change the quiet-notice text in ADR-0076.

### 2. No new hardcoded phrases

Do not add or grow hardcoded background phrases or closed class-2 shapes. The existing always-short list, class-1 phrases, closed class-2 table, and class 3 stay. They remain instant, unit-testable, and decided with no model call. A later amendment is still required to add a host-side shape. This cut is not that amendment.

### 3. Start-of-turn order

Classification still happens only at the start of a **new** turn (no background-task reply binding, and not an ADR-0020 steer of an already-busy main turn).

The host still decides first, with no model call, in the ADR-0071 order:

1. Inbound already bound to a background job follows reply-quote / Portal-by-id routing. Do not classify it as a new turn.
2. If the main lane is already busy and there is no background-task binding, inbound stays an ADR-0020 steer. Do not call the residual model. Do not start a background job.
3. Always-short list → **Short**.
4. Class-1 explicit background phrase → **Long**.
5. Closed class-2 table → **Long**.
6. Class 3, once that path ships → **Long**.

Whatever remains is a **residual** turn and goes to the residual judgement in Decision 4.

Classification uses the user's own utterance, not ADR-0048 quote-composed text. Telegram and Portal share this policy.

### 4. Residual judgement uses the already-configured local chat model

The residual classifier is not the main conversational agent acting as a router, and it is not a tool of that agent. It is a separate short call to the already-configured local chat model.

- **Output.** Only **Short** or **Long**.
- **Residual Long rule.** A residual turn is **Long** when it should produce a deliverable and should not block the next short question. The field example 「幫我研究下把天氣預報變成 visualize 可閱讀性高嘅圖或其他顯示方法」 must be **Long** when the residual call returns Long and is not fail-closed.
- **Input.** The utterance only. Not full conversation history, and not a soul / tools dump.
- **SKU.** No dedicated decision-model SKU. No separate decision-model config key. "Any local model" means the already-configured local model is allowed; it does not mean a new download slot.
- **ADR-0071 Decision 6.** The Portal opt-in download interface for a decision model is not part of this cut.
- **Languages.** The residual judgement must be able to classify 粵語, 繁體, and English residual requests.

### 5. Residual wait, fail closed, and indicators

Do not apply the ADR-0071 ~300ms hard budget to this residual call. That budget was written for a small independent decision model. This cut uses the already-configured local chat model. A hard 300ms would time out often and fall back to Short, which keeps the trigger rate low.

Do not lock a new residual millisecond budget in this ADR.

The residual call waits for that local model to answer Short or Long. The outer safety net is the existing `[agent] llm_request_timeout_secs` (default 180 seconds). That 180 seconds is not a target wait.

Fail closed to **Short** when any of these holds: the output is not Short or Long, the output is uncertain or garbage, the call errors, no local model is available, or the existing LLM request timeout fires.

While the residual call is in flight, do not set Telegram 👀 or typing.

If the decision is Long and the main lane is idle, send the existing locked English running ACK from ADR-0069 Decision 15 and use the existing Option A background path:

```text
Got it — working on this in the background{optional_from_queue}. Reply to this message to steer. I'll send the result here when it's done.
```

If the running cap is full, the existing queue announcement and overflow copy apply unchanged.

If the decision is Short, including every fail-closed case, the turn proceeds on the main lane as today.

**Risk, recorded and not solved by a new budget:** a slow local chat model can leave the start of the turn silent for a long time, up to the existing request timeout. P3 cannot cover that window, because the conversational turn has not started. If a later measurement shows the start wait is too long, a budget can be set then. This ADR does not set one.

### 6. Inbound while the residual judgement is in flight

The residual wait is the start of this turn. A later inbound message follows ADR-0020 queue / steer. It does not start a second residual judgement, and it is not used to admit a background job. 👀 and typing stay off during that wait.

### 7. P3 — model-tool detach

Give the main conversational model a new tool, `detach_remaining_to_background`.

P3 is model-initiated. It is not P2. It is not P1.

The tool may be called only after the main model has completed at least one tool in this interactive turn. There is no host threshold of N tools or T seconds that opens or forces the tool. Such a threshold would be P2.

The host accepts the detach only at a completed-tool boundary. It rejects the tool during a tool that has not completed, and during an LLM stream. On rejection, the tool returns a failure reason and the model continues the interactive turn.

When the detach is accepted, the host snapshots the current transcript at that completed-tool boundary. A prior durable checkpoint write is not required. The snapshot plus the required remaining-objective are handed to Hub.

The tool argument **remaining-objective** is required. It is a short string from the model saying what remains to be done. The host does not guess the remaining objective.

One interactive turn may succeed at P3 at most once.

### 8. Successful P3: late ACK, release the lane, one terminal result

On a successful P3:

1. Stop the interactive loop. The main model must not also send a chat reply for this turn.
2. Clear Telegram 👀 and typing already shown.
3. Send one late running ACK, the same ADR-0069 Decision 15 English running ACK used for a start-of-turn Long.
4. Release the interactive conversation lane.
5. The Hub job later sends one terminal result.

Do not detach silently.

### 9. P3 when Hub cannot admit

If the Hub running cap or the queue is full, follow the existing Option A queue announcement or overflow copy. The tool returns that failure reason. The detach is not treated as successful. The model continues the interactive turn.

### 10. `restart_resumable` stays default false

A Hub job admitted by P3 uses `restart_resumable` false, the same default as Telegram and Portal start-of-turn Hub admission. Detach-to-background is not resume-after-process-restart. If the process dies, a flag-false job keeps the existing fail-and-notify behaviour.

### 11. Keep `enqueue_background_task` separate

`enqueue_background_task` stays. It starts a new Hub job from a prompt and returns control to the model. It does not move the current turn's remainder, and it may set `restart_resumable` true.

P3 is the new tool `detach_remaining_to_background`. Do not merge the two tools. P3 does not set `restart_resumable` true.

### 12. Surfaces

Telegram and Portal use the same start-of-turn residual policy and the same P3 policy.

## Amendments (descriptive; source ADRs are not edited here)

- **ADR-0071 residual contract.** The residual judgement remains independent of the main conversational agent at the start of a turn. This ADR changes which model slot that judgement uses: the already-configured local chat model, not a separate decision-model SKU. It withdraws the ~300ms hard budget for this cut, and it does not include the ADR-0071 Decision 6 Portal opt-in download. Fail closed to Short on uncertain output, error, missing model, or the existing LLM request timeout. The sentence that the main conversational agent must not be the start-of-turn classifier stays.
- **ADR-0071 rejected mid-turn tool.** Still rejected as a start-of-turn classifier. Reopened only as P3: a mid-turn detach tool that the main model may call after a completed tool, executed by the host at a completed-tool boundary.
- **ADR-0076 P2.** Still rejected. P3 is not host automatic promotion.
- **ADR-0076 P1.** Still a later cut. P3 is not a user ask.
- **ADR-0076 quiet notices.** Unchanged.
- **ADR-0069 Decision 12 tables.** Not widened.
- **ADR-0069 Decision 15 copy.** Unchanged. P3 reuses the running ACK.

## Consequences

- Everyday residual requests can be Long at the start of a turn when the already-configured local model returns Long, without new phrases.
- A slow residual call can delay the start of the turn with no 👀. The only outer stop is the existing LLM request timeout, default 180 seconds, and that timeout is Short.
- If the start-of-turn residual stays Short, the main model can still choose P3 later, after at least one completed tool, and detach the remainder.
- The user who already saw 👀 on a short-classified turn gets that indicator cleared and one late running ACK when P3 succeeds.
- `enqueue_background_task` continues to mean "start a new Hub job", not "detach this turn".
- P3 jobs do not become restart-resumable.

## Acceptance

These checks apply to a later implementation. This docs change satisfies only the documentation items.

1. No new background phrase and no new closed class-2 shape is added.
2. Always-short, class 1, closed class 2, and class 3 still decide with no model call, and a residual model cannot override them.
3. A residual turn calls the already-configured local chat model once, with the utterance only, and accepts only Short or Long.
4. Residual output that is not Short or Long, uncertain, garbage, an error, a missing model, or the existing `llm_request_timeout_secs` timeout is Short.
5. The residual call does not use a ~300ms hard budget and does not introduce a new residual timeout setting.
6. During the residual call, Telegram 👀 and typing are not set.
7. A residual Long, with the main lane idle, sends the ADR-0069 Decision 15 running ACK and admits on the existing Option A path.
8. Inbound during a residual wait follows ADR-0020 and does not start another residual call or a background admission.
9. `detach_remaining_to_background` is a new tool. `enqueue_background_task` remains and still starts a separate Hub job.
10. P3 is rejected before any tool in the turn has completed, during an in-flight tool, and during an LLM stream.
11. An accepted P3 snapshots the in-memory transcript at the completed-tool boundary and requires a remaining-objective string from the model.
12. A successful P3 stops the interactive loop, clears 👀 and typing, sends one late Decision 15 running ACK, releases the interactive lane, and does not let the main model send another chat reply for that turn.
13. A second successful P3 in the same interactive turn does not occur.
14. If the Hub running cap or queue is full, P3 returns failure and the interactive turn continues.
15. A P3 Hub job has `restart_resumable` false.
16. Telegram and Portal share both policies.
17. Docs: this ADR is Proposed. It records the amendments above without editing ADR-0069, ADR-0071, or ADR-0076. It is not a land, tag, official-config, or deploy GO.

## Non-goals

- Landing this ADR, tagging, changing official config, or deploying WSL.
- Merging [#472](https://github.com/chinkan/RustFox/pull/472) or [#473](https://github.com/chinkan/RustFox/pull/473).
- Editing ADR-0069, ADR-0071, or ADR-0076 in place.
- Adding or growing hardcoded background phrases or class-2 shapes.
- A dedicated decision-model SKU, a separate decision-model config key, or the ADR-0071 Portal opt-in download.
- A new residual millisecond budget.
- P1 user-asked mid-turn promote.
- P2 host automatic mid-turn promote.
- Changing the ADR-0076 quiet-notice policy.
- Changing the ADR-0075 `restart_resumable` default.

## Rejected alternatives

- Grow the closed class-2 table or add background phrases. Rejected: everyday wording will not be caught, and this cut does not hardcode more phrases.
- Use the main conversational agent as the start-of-turn classifier. Still rejected.
- Keep the ADR-0071 ~300ms hard budget on the already-configured local chat model. Rejected: frequent timeout would fall back to Short and keep the trigger rate low.
- Wait with no outer safety net at all. Rejected: the existing `llm_request_timeout_secs` remains the outer safety net. It is not a target wait.
- Reuse `enqueue_background_task` as P3. Rejected: that tool starts a new job, returns to the model, and can set `restart_resumable` true.
- Require a previously persisted checkpoint before P3. Rejected: the interactive main turn is not shown writing that persist. The snapshot is taken when detach is accepted, at the completed-tool boundary.
- Silent P3 detach with no ACK. Rejected.
- Let the main model also reply in chat after a successful P3. Rejected.
