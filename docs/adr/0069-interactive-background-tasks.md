# ADR-0069: Interactive background tasks (Option A)

- **Status:** Accepted
- **Date:** 2026-12-03
- **Revision:** 2026-12-03, after Product grill of the first draft. Product accepted the revised draft the same day.
- **Issues:** [#459](https://github.com/chinkan/RustFox/issues/459) (primary). [#460](https://github.com/chinkan/RustFox/issues/460) only for compiler-lane spillover (Wiki+CLI product design is otherwise out of scope). Grill #459 and #460 together; implementation still starts with Option A only.
- **Amends:** [ADR-0024](./0024-scheduler-run-timeout.md) Decision 3; [ADR-0052](./0052-interactive-lane-during-scheduled-run.md) Decision 5 (the sentence that `/stop` still cancels both lane tokens and `cancel_all` tools). Those source files are not edited in the docs PR that lands this ADR; the amendment text lives here.
- **Notes impact on:** [ADR-0020](./0020-mid-run-message-queue.md) (interactive mid-run queue and Portal 409 vs unshipped 202); [ADR-0005](./0005-portal-chat-sse-session-isolation.md) (`chat_busy` / one in-flight portal generation); [ADR-0048](./0048-telegram-inbound-reply-to-active.md) (reply-quote composition still applies to ordinary turns; background-task binding is routed before `TurnGate::submit`).
- **Does not amend:** [ADR-0059](./0059-schedule-run-not-in-interactive-context.md) — the schedule-history contract stands. [ADR-0025](./0025-sandbox-confinement.md) is reused, not changed. [ADR-0055](./0055-soul-visible-window.md) still stands for wiki / SOUL / AGENTS / USER.
- **Related:** [ADR-0067](./0067-scheduled-auto-resume.md) must not be reused as the Option A resume path; #448 per-attempt deadline is inherited; #450 constrains scheduled *start* wait only, not Option A execution. Current-code citations are from live `main` `f2e287d7014249c1d6de415c529630afa210d554` (2026-12-03 01:06:41, Asia/Hong_Kong).

## Context

RustFox v1.0.10 already lets the Telegram dispatcher run work off the main loop. What the user sees today is typing, Thinking, or 👀 — not a short text ACK, and not a first-class interactive background-task table. Product has locked Option A for v1.1.0: a short text ACK, `tokio::spawn` for the work, the final result sent to the user, and both the ACK and the final result written into the interactive `messages[]`. Reply-quote of the job's origin, ACK, or result steers that job. A message with no reply is a new turn. The main thread may answer short status questions from a structured snapshot. At most three background jobs may run per session. Overflow is announced and queued. Portal 409 remains tied to an in-flight main-thread generation only.

That product shape is a revision of, not a repeal of, the 2026-10-29 isolation rule: inbound must not silently become a steer of some other piece of work. Steer of a background job requires an explicit reply-quote of that job's bound Telegram messages (or a Portal action by job id).

Today's lane and cancel model cannot host that shape unchanged. Independently re-verified on the SHA above:

- `KeyState` in `src/turn_gate.rs` has only `user` and `scheduled`. `TurnGate::submit` starts or steers the interactive lane only. `begin_scheduled` / `begin_scheduled_bounded` start only when both `user` and `scheduled` are idle.
- `Agent::cancel_processing` (`src/agent.rs` 996–1008) calls process-wide `CancelRegistry::cancel_all()` (`src/cancel_registry.rs` 73–81) and then clears both Interactive and Scheduled lane tokens. Telegram `/stop` and Portal `POST /api/chat/cancel` use that path. Safer `cancel_scope` already exists and is used for schedule timeout.
- Telegram reply-quote (`src/platform/telegram.rs` 2375–2435) composes ADR-0048 text and then still calls `TurnGate::submit`. There is no background-task binding.
- `save_message` (`src/memory/conversations.rs` 108–164) embeds non-empty, non-`tool` content. `messages_fts_insert` (`src/memory/mod.rs` 172–175) indexes `NEW.content` on `INSERT INTO messages`. `search_messages` (`src/memory/conversations.rs` 591–675) has no `conversation_id` / `user_id` / platform filter and is the path used by `src/memory_tools.rs`, `src/portal/data.rs`, and `src/learning.rs`.
- Portal `POST /api/chat` uses a single process-global `PortalState.chat_busy` `AtomicBool` (`src/portal/mod.rs` 346–347; `src/portal/chat.rs`). Concurrent sends return 409 `chat_in_progress`. ADR-0020 Decision 10's 202 queued path is not implemented.

A joint TL + Researcher review concluded Option A is feasible without a rewrite, but is not ready for ADR acceptance or implementation until this ADR (and the `/stop` / lane amendments) is accepted. #459 and #460 are grilled together; coding starts with Option A only. Dev / UI are not assigned until this Accepted ADR is in the repository. After that, implementation of #459 may be assigned; #460 remains later.

Owner locks used here come from the earlier Option A product lock plus five later decisions that closed review disagreements. Kan Cheung, 2026-12-03 15:46:52 Asia/Hong_Kong, “ok use this design for v1.1.0” in Product Owner transcript `219c2c14-141e-49c3-8c09-42ad45053b12`, confirmed the prior Option A design only (reply-quote steer, bare message = new turn, cap 3, and the rest of that design). The five later decisions are the owner's answers to the Product Owner question card “v1.1.0 Option A：五項要你拍板”. Kan answered that card at 2026-12-03 16:50 Asia/Hong_Kong; those choices are the owner decisions. The card was presented at 16:13:16 Asia/Hong_Kong in the same transcript; this ADR does not invent additional Kan prose quotes.

## Decision

### 1. Product shape (locked)

When a new interactive turn is classified as a long job (Decision 12):

1. Send a short text acknowledgement first (Decision 6 and Decision 15). After that text, the main thread must not show typing or 👀 for that job.
2. Run the work in the background (`tokio::spawn`). Do not keep the interactive `user` lane or `chat_busy` held for the job.
3. When the job finishes, send the final result to the frozen owning surface (Decision 10) and write it into interactive `messages[]` with `background_task_id` set.
4. Write the queue announcement (if any), the running ACK, and the final result into interactive `messages[]`, each linked with `background_task_id`. Do not write intermediate `task_messages` into `messages[]`.

This applies only to interactive long jobs. The v1.0.10 “dispatcher does not block the main loop” behaviour is unchanged. Scheduled-task history remains ADR-0059. `/btw` stays a separate “ACK then spawn” path that does not occupy a TurnGate slot; Option A must not reuse `/btw` for these jobs, and `/btw` continues to load only interactive `messages[]`.

### 2. Third lane, cap, and concurrency (locked; session unit in Decision 13)

Interactive background tasks are a **third occupancy type** per `session_key`, not `TurnKind::User` and not `TurnKind::Scheduled`. At most **three** may be `running` on that identity at once.

After the text queue announcement or the running ACK is sent, release the interactive `user` lane and do not set (or do not leave set) `chat_busy` because of the background job. `begin_scheduled` / `begin_scheduled_bounded` continue to wait only until the interactive `user` lane and the scheduled lane are idle. They **must not** wait on background slots.

The worst visible concurrency this cut is therefore **3 background jobs + 1 short main-thread turn + 1 scheduled run** on the same identity. That overlap is allowed and must be written into tests; it is not silently forbidden.

A fourth long job, when three are already running, is announced and queued (Decision 6–7). It does not start a fourth running slot.

### 3. Data model (locked)

- `conversations` does **not** gain a `task_id`.
- New table `background_tasks`. Do not reuse `scheduled_task_runs` or a bare `task_id` as the interactive-job identifier. Job ids are UUIDs.
- Required facts on each row (conceptual; physical column names may be normalized at implementation, but these facts must exist): UUID id, `session_key`, frozen delivery target (platform, bot, chat, user), short goal, status (`queued` / `running` / `cancelling` / `done` / `failed` / `cancelled`), timestamps (including enqueue and actual start), a host-written sanitized progress snapshot (Decision 8), Telegram `(chat_id, message_id)` for the origin message, the queue announcement (if any), the running ACK (if any), and the final result (if any), and delivery idempotency flags.
- `messages` gains a nullable `background_task_id` (that name, not a bare `task_id`) on the ACK, queue-announcement, final-result, and any short-status-answer rows that are deliberately linked.
- Intermediate history lives in `task_messages`, keyed only by the job UUID. Those rows are never `INSERT INTO messages`.

Lookups by id or by Telegram `(bot_id, chat_id, message_id)` are scoped to the owning `session_key` / chat. A foreign id or a guessed UUID is a closed failure, not a leak.

### 4. `/stop` and Portal cancel (locked; amends ADR-0024 Decision 3 and ADR-0052 Decision 5)

`/stop` and Portal `POST /api/chat/cancel` **must not** call `CancelRegistry::cancel_all()`. They use per-work `cancel_scope` (and the corresponding lane token only when the interactive turn itself is the target).

- If the main interactive turn on that `session_key` is busy: cancel **that turn only** — its interactive lane token, its tool scope, and the ADR-0020 user pending queue for that key. Running background jobs, queued background jobs, and the scheduled lane are left alone.
- If the main interactive turn is idle: cancel only the **most recently started still-running** background job on that identity (“most recently started” = latest actual-start timestamp among `running` / `cancelling` jobs). Do not cancel other running background jobs. Do not cancel queued jobs. Do not cancel the scheduled lane.
- Idle `/stop` **must never silently cancel the scheduled lane**, including when no background job is running and only a schedule is running. In that case the reply is that there is no stoppable background task (copy in Decision 15). Stopping a schedule stays on the existing explicit paths (human-gate, Portal, existing schedule commands). Waiting scheduled tickets behind `TurnGate::clear` remain as in ADR-0024: clear does not drop `waiting_scheduled`.
- To stop a specific background job other than the idle-`/stop` target, the user uses Portal cancel-by-id or an equivalent owner-scoped id action. Portal cancel remains valid for a running or queued job the caller owns.
- Cancel vs completion is compare-and-swap: a job has one authoritative terminal status (`done`, `failed`, or `cancelled`).

This supersedes ADR-0024 Decision 3 (“`/stop` cancels the interactive lane and the scheduled lane for that session key (both tokens) and clears the user pending queue”) and the ADR-0052 Decision 5 sentence “`/stop` still cancels both tokens and `cancel_all` tools (ADR-0024 Decision 3)”. Schedule **timeout** is unchanged: it still calls `cancel_scheduled_run` (scheduled token + that lane's tool scope) only.

### 5. Reply-quote routing (locked; impact on ADR-0048)

Before `TurnGate::submit`, Telegram inbound that includes `reply_to_message` is resolved against this session's `background_tasks` using `(bot_id, chat_id, message_id)` plus `session_key` / chat ownership.

- If the quoted message is the origin, queue announcement, running ACK, or final result of a job this session owns:
  - **Queued job, quoting the queue announcement or the origin of that still-queued job:** apply the locked phrase rule in Decision 7. The reply is a pre-start steer of that queued item, or a cancel of **that** queued item. It is not a `TurnGate::submit` and it does not start the job immediately. Idle `/stop` still does not cancel the queue. Portal cancel of that queued item remains valid.
  - **Running job, quoting origin / running ACK / result-so-far:** inject the reply into **that** job's loop as steer. This happens even if a short main-thread turn is concurrently busy (Decision 13). It is not enqueued as mid-run text for the short turn.
  - **Terminal job (`done` / `failed` / `cancelled`):** do not revive the loop. Start a new interactive turn that may cite the result (Decision 13).
- If the quoted message is a schedule notification, follow ADR-0059: compose the quote into a new interactive turn (ADR-0048) and do **not** inject it into any background job.
- If the quote does not bind to a job this session owns, fail closed (ordinary ADR-0048 + `TurnGate::submit` only when the quote is a normal chat reply, never a foreign-job injection). Do not look up jobs by global `message_id` alone, and do not honour a job id typed into user text as a substitute for a bound quote.
- A message with **no** reply never injects into a background job. No relatedness classifier, `/btw`, tool callback, or Portal continuation may do so in this cut.
- Portal has no reply-quote binding in this cut (Decision 13). Portal inspect / cancel / list is by job page or id, always owner-filtered.

ADR-0048 itself remains the composition rule for ordinary Telegram turns (including a reply to a schedule message, and a new turn that cites a terminal job). This ADR adds a **routing step in front of** `submit`, not a second quote template.

### 6. Queue announcement versus running ACK (locked)

Queue announcement ≠ running ACK.

- At enqueue time, send 「已排隊，位置 N」 (English in-code copy is locked in Decision 15). That announcement may be written into `messages[]` with `background_task_id`. Position `N` is the 1-based place in that identity's background queue at enqueue time. This cut does not require later edits of that bubble when earlier items drain.
- The **running ACK** is sent only when a slot is actually taken and the loop is about to start. It is a distinct message, also written into `messages[]` with `background_task_id`.
- After either message is sent, release the `user` lane and `chat_busy` as in Decision 2.

### 7. Queue cap, in-process auto-start, restart, and queue cancel / pre-start steer (locked)

- Per-identity queued hard cap is **10** (same scale as ADR-0020 `QUEUE_CAP` in `src/turn_gate.rs`). Exceeding it is a refusal with an explanation, never a silent drop. This cap is for Option A background jobs and is distinct from the ADR-0020 mid-run steer queue on a busy interactive lane (that cap remains 10 as well).
- While the process is still running, auto-start the next queued job when a slot is free **and** the owning session / auth is still valid. There is **no** in-process TTL and no extra confirm step before start. “Still valid” means: the frozen bot / portal principal that owns the job is still configured and not revoked, and the frozen chat / user target is still the delivery target. If auth is not valid, leave the row queued and do not start it; do not silently delete it.
- On process start: mark still-`running` or `cancelling` `background_tasks` as `failed` with reason `interrupted (process restart)` (same spirit as ADR-0024 Decision 4 for `scheduled_task_runs`). Best-effort notify once. Do **not** silently resume a mid-flight loop. Do **not** reuse the ADR-0067 schedule auto-resume path.
- Queued rows may remain in SQLite across boot. They **must not** auto-start on boot. After boot, a queued job starts only when the owner explicitly asks, or when a later accepted amendment says otherwise. In-process auto-start applies only to jobs queued during the same process lifetime. Product confirmed this reading during grill of this draft on 2026-12-03.

Pre-start steer on a queued item is stored on the job and applied when that job later starts. A cancel of that queued item removes it from the queue, marks it `cancelled`, and confirms. Portal cancel-by-id remains valid and does not use the phrase list below.

The following phrase rule is **locked**. It applies when the user reply-quotes the queue announcement **or** the origin message of a still-queued job:

- If the trimmed text, compared case-insensitively, is exactly `cancel`, `取消`, or `/cancel`, or starts with `/cancel ` (optional reason after the space), cancel that queued item and confirm.
- Any other non-empty text is pre-start steer: store the instructions, apply them when the job later starts, do not start immediately, and do not cancel.
- Whitespace-only: no state change. A hint that they can reply `cancel` or send instructions is optional, not required.

### 8. Snapshot, RAG, and content guards (locked)

Short status questions (“what are you doing?”, “做到邊？”) are new interactive turns, not steers. The host writes a sanitized snapshot for the model and, if a short answer is persisted, for `messages[]`: **goal, state, ACK, latest progress** only. The short-turn path must not load `task_messages`, tool payloads, or secrets. The link column must not be treated as a join that pulls intermediate history into the main window, FTS, embeddings, `/btw`, or compaction.

`task_messages` stay in the job-scoped store (and may be shown in an owner-filtered Portal job view). Final results written to `messages[]` must not include tool traffic, secrets, or other sessions' data.

Because `save_message` embeds non-empty non-tool content and `search_messages` is unscoped, anything written to `messages[]` is FTS- and vector-indexed and can appear in a global mixed search. This cut does **not** change `search_messages` to add a conversation filter (that would be a separate decision). It therefore requires the content guards above to be strict. The ADR-0059 boundary is tested, not implied: schedule results stay out of interactive `messages[]` unless the user reply-quotes the schedule Telegram message; Option A ACK / result rows are the rows that do go in.

### 9. Portal 409 (locked this cut; impact on ADR-0005 / ADR-0020)

This cut keeps Portal 409 `chat_in_progress` for an in-flight **main** portal generation. It does not silently switch to the unshipped ADR-0020 Decision 10 202 queued behaviour.

`chat_busy` may be set only for that main generation and must be cleared when that generation ends — including as soon as a portal-originated long job has sent its queue announcement or running ACK and released the main lane. One to three running background jobs, with the main lane idle, must not 409 a short portal question. ADR-0005's “one in-flight portal chat generation per web identity” still describes the main chat path (today implemented as a process-global `AtomicBool` on `PortalState`; this ADR does not re-architect that flag into a map).

The Portal background-task list / inspect / cancel surface is new, always filtered by owner / `session_key`, and must not reuse `scheduled_task_runs` or the existing `/api/tasks` schedule semantics.

### 10. Isolation, sandbox, deadline, and delivery (locked)

- No privilege escalation. A background loop uses the same ADR-0025 `sandbox.mode` and the same tool cap as a foreground turn on that session. It must not receive more tools, a wider sandbox, or another session's memory. This cut does **not** add a per-task sandbox subdirectory. Cross-interference on a shared sandbox root (three concurrent loops writing under the same `allowed_directory`) is a recorded risk, not a must-fix in this cut.
- Delivery is only to the surface frozen at job creation (platform, bot, chat, user). A completed job is not sent to a different bot, chat, or Portal seat.
- Inherit the existing #448 per-attempt deadline. Do not invent a second Option A retry policy that would re-issue the same hung call. #450 remains a scheduled-start wait only; it is not mixed into Option A execution.
- Three concurrent loops will amplify 429s and CPU / file contention; that is accepted and should be visible in operator docs, not hidden.

### 11. Partial failure (locked)

- Queue announcement or running ACK already sent, but spawn fails: mark the job `failed`, notify, and release the slot.
- Result already sent, but persistence fails: retry the database write; do not automatically resend a second success bubble.
- One authoritative terminal status via compare-and-swap (Decision 4).

### 12. Start-of-turn classification (locked)

Classification happens at the start of a **new** turn (no background-task reply binding, and not an ADR-0020 steer of an already-busy main turn). It is deterministic, host-side, and defaults to **short**. It does not use mid-turn elapsed-time heuristics, and it does not use the main agent as a control-plane classifier. A turn cannot flip from short to long, or long to short, after it has started.

A long job that is misclassified as short (false-short) still has a real runtime cost: it stays on the main lane, brings back typing / 👀, blocks further short questions, and again delays `begin_scheduled`. A short turn misclassified as long (false-long) costs a slot and an extra ACK, but the main lane stays free. Those costs are why the allowlist is a closed, unit-testable table and must stay specific. They do **not** authorize treating an unmatched or ambiguous request as a long job. If the text does not match the closed table (including when the request is vague), the turn is **short**. That default exists so an ambiguous request is not suddenly started as a long job.

The always-short list below is applied first. If it matches, the turn is short even if a class 1–3 phrase also appears. Otherwise the turn is a **long job** if and only if at least one of classes 1–3 holds; if it matches none of them, it is **short**.

1. Explicit background intent in the user text: “in the background”, “run this in the background”, “background this”, 「背景做」, 「背景處理」, 「慢慢做，我先做其他」, 「你喺背景搞」。
2. The user text matches this **closed**, unit-testable pattern table. This is the complete list, not a set of examples:
   - compile or rebuild the wiki
   - research a topic and write a brief
   - generate a multi-file report
   - refactor or migrate across a named directory tree
   - batch-process a named set of files
   A request that does not match this table, and is not class 1 or class 3, is short. The implementation ships a host-side matcher whose accepted long-job cases for this class are exactly these five shapes. The matcher may accept clear tense or article variation of the same shape (for example “compile the wiki” or “rebuild the wiki”) but must not grow the catalog. New shapes are added only by amending this ADR.
3. A user-visible #460 wiki compile request, once that path ships — always a background job, even if the user did not say “background”.

Always short, even if a long-work word appears inside a question:

- Status or progress questions, including “what are you doing?”, “what's the status?”, 「而家做緊咩？」, 「做到邊？」.
- Ordinary `/` commands (including `/stop`, `/start`, `/btw`, `/tools`, `/portal`).
- Yes / no, single-fact answers, config changes, and a clearly single-file read or a short single-file edit.
- Ambiguous text, including “help me with the repo” with no deliverable.
- Inbound that is already an ADR-0020 steer of a busy main turn (no background-task binding).

### 13. First-cut session unit and steer (locked)

This cut locks:

- The cap of 3 (and the queued cap of 10) is counted **per platform identity**. Telegram `session_key` (`{normalized_bot_id}:{user_id}` as in `src/agent.rs`) and the Portal `web` identity (ADR-0005) are separate. The same human may therefore run 3 + 3. A cross-surface total would be a later amendment, not a silent change in this cut.
- Reply-quote of a background job while a short main turn is busy still injects into that background job, not the short turn's pending text.
- Reply to a terminal job starts a new turn that may cite the result and does not revive the loop.
- This cut: Telegram reply-quote steer (and queue pre-start steer / cancel as in Decision 5–7); Portal list / inspect / cancel by job page or id; no Portal reply-quote.

### 14. #460 compiler spillover (locked for the Option A design)

A wiki compiler job is a **visible** Option A job and counts toward the cap of 3. It is not a hidden fourth lane. Even when a compile is not started by a user message, the owning chat must receive a user-visible origin / ACK so the job can be reply-quoted. Intermediate compiler output stays in `task_messages`. The final summary written to `messages[]` must be short and must not dump corpus text or SOUL / AGENTS / USER (ADR-0055 still stands). If compiler work later needs a change to this background-task design, that change comes back to this ADR; #460 must not silently override it. Implementation still starts with Option A only. The rest of Wiki+CLI is out of scope here.

### 15. User-facing in-code copy (locked)

Existing RustFox user-facing command copy in `src/platform/telegram.rs` is English (`/start` command list; `/stop` today replies `⏹ Processing cancelled (user or scheduled turn). Cleared {n} queued message(s).` or `Nothing is currently processing.`). ADR-0020 also locked English-in-code for mid-run product strings. This cut therefore uses **English in code**, matching that repo rule. Per-bot language or 繁體 / 廣東話 variants are **not** introduced in this cut.

There is no separate `/help` handler in `src/platform/telegram.rs` on the cited SHA; the command list is served from `/start`. The `/stop` help line is updated there.

Locked strings (placeholders in `{braces}`):

- Queue announcement: `Queued (position {N} of 10). I'll start this when a slot is free. Reply to this message to add instructions, or reply “cancel” to drop it from the queue.`
- Running ACK (including a job that just left the queue): `Got it — working on this in the background{optional_from_queue}. Reply to this message to steer. I'll send the result here when it's done.` where `{optional_from_queue}` is empty, or ` (started from queue position {N})`.
- Queue overflow: `I already have 10 jobs waiting in this chat, so I didn't queue this one. Cancel a queued job (reply “cancel” to its queue message, or cancel it in the Portal) and try again.`
- Busy-main `/stop`: `⏹ Current turn cancelled. Cleared {n} queued message(s). Background tasks are still running.`
- Idle `/stop`, a running background job cancelled: `Stopped the most recently started background task: {goal}. Other background tasks, the queue, and scheduled jobs were not cancelled.`
- Idle `/stop`, nothing stoppable (including “only a schedule is running”): `No stoppable background task. /stop does not cancel scheduled jobs; use the existing schedule controls (human-gate, Portal, or schedule commands).`
- Idle `/stop` after clearing only leftover ADR-0020 pending, if that path can still occur with no running job: keep the existing `Cleared {n} queued message(s).` only for the **interactive mid-run** pending queue, and say so; do not imply a schedule or Option A queue was cleared.
- `/start` help line: `**/stop** — If a main turn is running, cancel that turn only. If the main turn is idle, cancel the most recently started running background task. Does not cancel the queue or scheduled jobs.`

## Amendments and impact (descriptive; source ADRs are not edited here)

- **ADR-0024 Decision 3.** Superseded as in Decision 4: `/stop` no longer cancels the scheduled lane, and no longer implies a process-wide tool drain. Waiting scheduled tickets still survive `TurnGate::clear`.
- **ADR-0052 Decision 5.** Per-lane cancel tokens remain. The sentence that `/stop` still cancels both tokens and `cancel_all` tools is superseded by Decision 4. `KeyState` still has only `user` and `scheduled`; background slots are an additional occupancy, not a fourth `TurnKind` in the existing enum unless implementation later names them that way without collapsing them into `user`.
- **ADR-0020.** Mid-run steer / 👀 / `QUEUE_CAP` on a busy **interactive** lane are unchanged. Option A adds a separate durable background queue (cap 10) and a third occupancy type. `begin_scheduled` still waits for the interactive lane (and the scheduled lane) and does not wait on background slots. This cut keeps Portal 409; it does not ship Decision 10's 202. In-code product copy stays English, as already locked there.
- **ADR-0005.** One in-flight **main** portal generation remains. Background jobs do not hold `chat_busy`. The new task list is owner-filtered and is not the schedule task list.
- **ADR-0048.** Quote composition for ordinary turns is unchanged. Background-task binding is resolved before `submit` (Decision 5).
- **ADR-0059.** Not amended. Schedule prompt and result stay out of the interactive window. Reply-quote of a schedule Telegram message remains the pull path into a new interactive turn, never into an Option A job.

## Consequences

- The user can keep chatting on the main thread, including short status questions, while up to three Option A jobs run, without 👀 or Portal 409 caused by those jobs.
- `/stop` becomes surgical. Today's behaviour of also cancelling a scheduled run is deliberately removed from idle `/stop`; operators who want to stop a schedule use the existing explicit paths.
- Reply-quote is the Telegram bound-thread for Option A jobs, including pre-start steer or cancel of a queued item (from the queue announcement or the still-queued origin). Bare “stop it” / “use another repo” remains a new turn and must not cancel or mutate a job.
- ACK, queue announcement, and final results become part of interactive history, FTS, and unscoped `search_messages`. Intermediate tool output does not, if Decision 8 is kept.
- A process restart fails in-flight Option A jobs instead of resuming them. Queued rows survive but do not surprise-start on boot. In-process auto-start applies only to jobs queued in the same process lifetime.
- Three concurrent loops share one sandbox root; they can interfere. That is accepted in this cut.
- The same human on Telegram and Portal can run up to six jobs (Decision 13).
- ADR-0024 / ADR-0052 `/help`-adjacent copy, tests that assume `/stop` cancels a schedule, and Portal cancel's use of `cancel_processing` must all change when this ADR is implemented.

## Tests

Implementation PRs are unit-test first, with a small number of integration tests. No live user identity and no production secrets.

- Isolation: a job or `task_messages` row for `session_key` A is not readable via id, quote, Portal, or search-join from session B; `task_messages` never appear in `load_messages`, compaction, `/btw`, `messages_fts`, or embeddings.
- Cancel: busy-main `/stop` does not cancel background jobs or the scheduled lane and does not call `cancel_all`; idle `/stop` cancels only the most recently started running background job; idle `/stop` with only a schedule running replies with the locked “no stoppable background task” copy and leaves the schedule running; cancel vs completion has one terminal status.
- Queue: the fourth job is announced and queued; the 11th queued job is refused with an explanation; in-process auto-start occurs only when a slot is free and auth is valid; boot marks `running`/`cancelling` as `failed` with `interrupted (process restart)` and does not auto-start queued rows; leftover queued rows from a previous process lifetime do not auto-start after boot; reply-quote of the announcement or of the still-queued origin attaches pre-start steer, or cancels that queued item only, according to the locked phrase rule.
- Portal 409: only an in-flight main generation 409s; 1–3 running background jobs with the main lane idle allow a short question; after ACK or queue announcement, `chat_busy` is false.
- Steer: origin / ACK / result quotes owned by the session inject into that job, including while a short turn is busy; no-reply never injects; a schedule notify quote follows ADR-0059; foreign chat or a guessed id fails closed; a terminal-job quote starts a new turn and does not revive the loop.
- RAG / history: ACK + final result are visible to a later turn; a short-status answer contains only the sanitized snapshot; the link column does not pull `task_messages`; a schedule result without a quote is not in the main window.
- Classification and restart: the locked closed table starts a background job; ordinary short questions and unmatched or ambiguous text do not; the always-short list wins even if a class 1–3 phrase also appears; a turn does not flip mid-way; running rows are failed on boot, not resumed. The class-2 matcher is unit-tested against the five shapes and does not accept unlisted work as long.
- #460 (when that work ships): the compiler uses this same routing and occupies a cap-3 slot; corpus / SOUL / AGENTS / USER text is not dumped into `messages[]`.
- Session unit: Telegram and Portal caps are independent (3 + 3 running, 10 + 10 queued).

## Non-goals

- Implementing this ADR, or assigning Dev / UI, in the same change that lands this document. This file is the Accepted ADR only; Option A code and assignments wait until it is in the repository.
- Changing the ADR-0059 schedule-history contract, shipping ADR-0020 Portal 202, adding a per-task sandbox subdirectory, auto-starting queued jobs on boot, mid-flight resume, a relatedness classifier, Portal reply-quote, reusing `/btw`, or reusing `scheduled_task_runs`.
- Wiki+CLI product design beyond the compiler-lane constraints in Decision 14.
- Unparking #445, #436, Dependabot, or ESP32 work.
- Adding 繁體 / 廣東話 in-code copy variants in this cut.

## Grill disposition

The first draft's “Open for grill” items were locked during Product grill on 2026-12-03: Decision 13, the queue cancel / pre-start-steer phrase rule (including still-queued origin quotes), the English in-code copy in Decision 15, the always-short list, class 1, class 3, and the closed class-2 pattern table in Decision 12. Product accepted this revised draft on 2026-12-03. No items from that grill remain open.

## Rejected alternatives

- Occupying `KeyState.user` or `chat_busy` for the lifetime of a background job. It would restore the 2026-10-29 failure mode (short questions become 👀 / steer, Portal stays 409, `begin_scheduled` waits).
- Keeping `/stop` → `cancel_all()` and both lane tokens. It would cancel other sessions' tools, other background loops, and the scheduled lane, and it would violate the locked surgical rule.
- Treating the queue announcement as the only ACK and omitting a running ACK when the loop starts. Rejected by the owner decision in Decision 6.
- In-process queue TTL with a confirm step, auto-start of queued rows on boot, or mid-flight resume via ADR-0067. Rejected by Decision 7.
- A hidden fourth lane for the #460 compiler. Rejected by Decision 14.
- A per-task sandbox subdirectory or a second permission model in this cut. Rejected by Decision 10.
- Changing `search_messages` to be conversation-scoped as a silent side effect of Option A. Out of scope; content is guarded instead (Decision 8).
- Shipping Portal 202 in this cut to “match” ADR-0020 Decision 10. Out of scope (Decision 9).
- An open “for example” catalog for classification class 2. Rejected during Product grill; the table is closed.
- Treating an unmatched or ambiguous request as a long job because false-short has a runtime cost. Rejected by Decision 12: the default remains short.
