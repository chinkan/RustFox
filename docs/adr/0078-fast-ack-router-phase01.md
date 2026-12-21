# ADR-0078: Fast-ack router Phase 0+1 — task registry and steer/new routing

Status: implemented (Phase 0+1). Tier-2 local-model judgement and
multi-intent splitting are Phase 2.

## Context

ADR-0069 background jobs could only be steered by reply-quoting their ACK.
A new message while the interactive lane was busy queued into the running
turn regardless of topic, so a/b/a topic switches were mis-steered or lost,
and live steers lived in an in-memory Vec that a restart dropped.

## Decision

1. **Registry on `background_tasks`.** Add `topic`, `digest`, `keywords`
   (JSON), `last_user_at`, `last_progress_at`, `parent_task_id` with an
   idempotent migration and backfill. Topic/digest/keywords are derived
   deterministically at admit and on progress/finish — no LLM. Short ids
   `T1`, `T2`, … are the stable per-session chronological rank; the UUID
   stays underneath. The prompt snapshot, `/tasks`, the portal
   background-tasks API, and the router all read this one registry.
2. **Persistent steer inbox.** `task_inbox` rows (`steer|correction|
   question|cancel`, `pending|applied|superseded|dropped`) replace the
   in-memory steer Vec. Workers drain pending rows at iteration
   boundaries; queued jobs also merge into `pre_start_steer` (marked
   applied on promote so they are not delivered twice). A correction
   (`唔係，係 T2`) supersedes a still-pending steer and re-routes it.
3. **Ingress router before TurnGate, including lane-busy.** Tier-0
   deterministic rules (reply-quote, explicit `T<n>`, commands, status
   questions, cancel) then Tier-1 BM25-style lexical scoring over
   topic/keywords/digest with time decay (tool-router tokenizer, CJK
   bigrams). Decisions: steer, new task, continue-done (new job with
   `parent_task_id`), short, status, ask-user. Zero LLM, so the ack is a
   template that names the destination.
4. **Ask instead of guessing.** Low-confidence or ambiguous continuation
   asks with a template question listing candidates; the reply (`T1` /
   `新`) resolves the stored ask. Inline buttons are a follow-up, not
   Phase 1. Destructive cancel steers require a named/strong target.
5. **Audit.** Every router decision lands in `routing_decisions` (tier,
   confidence, per-task scores, reason) for threshold tuning and eval
   cases.
6. **Fail-safe.** Registry/router failure, attachments, and short answers
   fall through to the existing host-table / residual / TurnGate flow.
   While the lane is idle, unclassified new work still goes through the
   residual judgement; only explicit new-task wording bypasses it.
   Scheduled runs are never steered (ADR-0020/0052 unchanged).

## Evaluation

A 40-case Cantonese a/b/a labelled set lives in `src/fast_ack.rs` tests
and asserts accuracy, mis-steer rate (<2% target), and ask rate on every
run.

## Known limitations (Phase 1)

- AskUser is a text question, not inline buttons.
- One message, one route: multi-intent sentences ask instead of splitting.
- Portal chat-busy still returns 409 before routing; portal routing covers
  steer/status/ask/continue when the lane is free.
- Messages with attachments skip the router (existing flow).
- Short ids are chronological rank among existing rows; deleting a queued
  row (P3 drop) renumbers later tasks.
