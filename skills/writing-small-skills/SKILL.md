---
name: writing-small-skills
description: Use when the user asks to create or shrink a skill for a small or local model, or a skill is too long, vague, or blowing the context budget.
trigger: Write small skills
tags: [skills, meta]
---

# Writing Small Skills

Write skills a small model can load whole and follow without guessing.

## Principles

- One skill, one job. Two jobs means two skills.
- Imperative bullets only: "Call X", "Write Y". No paragraphs, no explanations of why.
- Every line must change behavior. Delete a line; if nothing changes, it stays deleted.
- Name exact tools, paths, parameters, and output formats. A small model cannot fill gaps.
- State the stop condition and the failure action; never leave "keep trying" implied.

## Size Budget (hard caps)

| Part | Cap |
|---|---|
| `SKILL.md` | ≤80 lines target, 120 max; ≤~500 words |
| `description` | 1 sentence, triggers only |
| `trigger` | ≤24 UTF-8 bytes |
| Examples | ≤1, ≤6 lines |

Over budget? Move tables/specs to `reference.md` (one level deep). Never shrink by going vaguer.

## Template

```markdown
---
name: verb-noun
description: Use when [trigger], [trigger], or [trigger].
trigger: <≤24 bytes>
tags: [topic]
---

# Title

One sentence: the job.

## Process

1. [Action with exact tool/path.]
2. [Action.]
3. [Action.]

## Output

[Exact reply format, with a line cap.]

## Stop / Fail

- Done when: [checkable condition].
- If [failure]: [one action], then stop.
```

## Never Include

- Background, history, motivation, or "this skill helps you…" meta-commentary.
- The workflow inside `description` — triggers only, or the model skips the body.
- Tool documentation copied from the system prompt; name the tool, not its manual.
- Time-sensitive facts, hardcoded dates, secrets, user values, extra examples, edge-case essays.

## Verify Before Saving

```text
☐ name = directory name; lowercase, numbers, hyphens; ≤64 chars
☐ description starts "Use when", third person, no workflow summary
☐ trigger ≤24 bytes (count bytes, not characters)
☐ wc -l SKILL.md ≤120 and word count ≤~500
☐ A fresh small model could follow it with zero questions
☐ One test trigger phrase actually matches the description
```

- Count, do not eyeball: run `wc -l -w`. Read back as the small model; rewrite or cut guessy steps.
- Write with `write_skill_file`, then `reload_skills`. Report name, line count, and trigger phrase.- Archetypes/full process: see `creating-skills`.
