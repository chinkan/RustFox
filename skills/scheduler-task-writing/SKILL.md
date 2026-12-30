---
name: scheduler-task-writing
description: Use when the user asks to schedule a job, split a big scheduled job into subtasks, or fix a run hitting its iteration cap or context limit.
trigger: Write scheduler tasks
tags: [scheduler, workflow]
---

# Scheduler Task Writing

Split scheduled jobs into subtasks a small model finishes in one fresh context.

## Split the Job First

- Split by phase: collect → process → assemble → report. Never one prompt doing all four.
- Batch processing: one source, one page, or ≤10 items per subtask.
- Give each subtask exactly one output file. Pass file paths between subtasks, never raw content.
- Make each subtask idempotent: re-running it overwrites its own output, nothing else.
- Checkpoint done/pending batches in a file; resume from it, never redo done batches.
- Collect with scripts or direct tool calls where possible; spend model turns only on judgement.

## Write Each Subtask Prompt

No chat history exists at run time. Make each prompt self-contained:

```text
Goal: <one sentence>
Input: <exact path, query, or URL — nothing to search for>
Steps:
1. <one action, one tool>
2. <one action, one tool>
Output: write results to <exact path>
Done when: <checkable condition, e.g. file exists with N rows>
If blocked: stop, report the blocker; do not improvise a new plan.
```

- Cap every list ("top 10", "last 2 days"); name exact tools, paths, formats. Delete steps needing a guess.

## Return a Digest Only

Each subtask replies with ≤10 lines, no raw data, no prose:

```text
STATUS: done | blocked | failed
DONE: <batch id / what finished>
OUTPUT: <path>
COUNTS: in=<n> out=<n> skipped=<n>
NEXT: <next batch id, or none>
ERRORS: <one line, or none>
```

The assembler reads output files; never trust pasted content.

## Protect the Context

- Never paste dumps or long lists into prompts/replies: write a file, pass the path.
- Read only the needed slice (one batch, one section), not the whole corpus.
- Summarize per batch at write time; never re-read raw input later.

## Iterations Are Counted Per Subtask

- Each subtask run gets its own `max_iterations` budget; one big task shares a single budget.
- Splitting buys iterations. Never raise the cap for an oversized task — split it.
- Size subtasks to finish well inside budget, or they are still too big.
- On failure, retry only the failed subtask from its checkpoint, not the whole job.

## Schedule It

- Call `schedule_task` (`trigger_type`, `trigger_value`, `prompt`, `description`); set `timezone` (IANA) if local time matters.
- Set `expected_artifact` to the output glob so completion is checked, not claimed.
- One schedule per phase; stagger times so batches finish before assembly.

## Check Before Saving

```text
☐ Every subtask: one input slice, one output file, checkable done condition
☐ No prompt or reply carries raw bulk content — paths only
☐ Digest format stated in every subtask prompt
☐ Each subtask fits one fresh context and one iteration budget
```
