# ADR-0074: Classify quota vs rate-limit before retry (amends ADR-0009, ADR-0043, ADR-0019)

- **Status:** Proposed
- **Date:** 2026-12-07
- **Revision:** First draft after Product grill round 1 (Q1–Q6), Asia/Hong_Kong. Product confirmed this text on 2026-12-07, including Q1–Q6 and the mid-retry reclassification rule. Status stays **Proposed** until this docs-only PR lands. This PR does not implement the decision, change official runtime config, or authorize land, tag, or deploy.
- **Issues:** none filed at the time of this draft.
- **Amends:** [ADR-0009](./0009-llm-http-status-retry-policy.md) (which HTTP errors enter the same-model retry budget, and when that budget is abandoned mid-loop), [ADR-0043](./0043-opencode-detect-and-peer.md) §7 leave-Go (leave becomes a pre-retry skip, not a walk after retries are exhausted), and [ADR-0019](./0019-fallback-any-fail-amends-0012.md) only for two narrow exceptions to the 401 / 403 hard exclude.
- **Does not amend:** [ADR-0073](./0073-destination-context-reprepare.md) (Proposed; destination-context re-prepare, including the last-hop overflow sentence). Timeout / network / DNS behaviour (no same-model retry, then a walk judgement). Official runtime config, land, tag, or deploy.
- **Related:** Current-code citations are from live `main` [`f94f8524b11710fe0520dc9a30dc22e629a6dd06`](https://github.com/chinkan/RustFox/commit/f94f8524b11710fe0520dc9a30dc22e629a6dd06). The highest ADR file on that tree is `docs/adr/0069-interactive-background-tasks.md`. ADR-0070 is a Proposed draft in still-open [PR #463](https://github.com/chinkan/RustFox/pull/463). ADR-0071, ADR-0072, and ADR-0073 are earlier Proposed drafts not yet in the repository, so **0074** is the next free number.
- **Owner path lock:** 2026-12-07 08:24 HKT, the owner wrote that ten retries were too many, and that a definite credit limit should skip immediately unless the error is a rate limit, and asked for OpenCode / OpenRouter research. 2026-12-07 08:32 HKT, the owner answered a Product Owner card: true rate-limit retries go from 10 down to 3, and an OpenCode `CreditsError` 401 is treated as credits exhausted and skipped immediately to the next fallback. This is a product lock only, not an implementation, official-config, land, tag, or deploy GO. The official live `rate_limit_retry_limit = 10` is not changed by accepting this draft.
- **Evidence caveat:** Signal shapes are taken from official OpenRouter docs, OpenCode docs, observed OpenCode gateway / client source, and a read-only review of `f94f8524`. The supporting research brief (`rustfox-quota-vs-ratelimit-signals-2026-12-07.md`) did **not** capture raw error payloads with a live OpenCode or OpenRouter key. Implementations must classify from structured fields, and tests must use fixtures, not a live weekly-limit string.

## Context

On 2026-12-07 01:16 HKT, official Telegram “Hi” hit an OpenCode weekly usage limit (leave-Go 429) and still spent about ten minutes in ADR-0009 retries before walking to OpenRouter, which then returned 402. The leave-Go detector itself was not the failure: at `f94f8524`, `chat_completion_with_retry` treats every HTTP 429 and 5xx as transient and sleeps up to `rate_limit_retry_limit` times (official live **10**; repository / ADR-0009 default **3**). `should_walk_fallback` / `is_go_leave_signal` run only after that budget is exhausted.

OpenCode Go usage limits (weekly / monthly / 5-hour) share HTTP 429 with plain rate limits. The reliable split is the body (`GoUsageLimitError` and related quota types), not the status code. OpenRouter documents a three-way split: credit / key / in-flight limits as **402**, org / workspace / key guardrail budgets as **403**, and rate limits as **429**. One 402 case, `error.metadata.limit_source == "openrouter_in_flight_budget"`, is a short occupancy and should honour `Retry-After` rather than being treated as credits exhausted.

A second gap: OpenCode Console gateway emits `CreditsError` as **401**, not 402. ADR-0019 hard-excludes all 401 / 403, so a credits-exhausted 401 would not walk today. That shape has not been confirmed with a live key, but the product lock is to treat a body-identified `CreditsError` as a credit skip.

ADR-0009 already noted in Consequences that retries can mask persistent quota exhaustion. This ADR closes that follow-up for the classified cases below.

## Decision

### 1. Classify on every response, before and during retry (Q1)

Classification is a layer in front of ADR-0009, not only a walk condition after retries.

On every HTTP error response from a provider, including a response received in the middle of an ADR-0009 retry loop, classify the error as **quota / credit**, **true rate-limit**, **in-flight budget** (OpenRouter only, Decision 4), or **other**.

- **Quota / credit** (Decision 5): zero further sleeps; walk to the next fallback item immediately (or fail the hop if none remains). If a retry loop is already running, abandon it at once.
- **True rate-limit**: plain 429 (no quota-class body) and 5xx enter the ADR-0009 same-model retry budget. The **design** limit is the repository default of **3** (`rate_limit_retry_limit`). Honour `Retry-After` or the existing 4×2^(n−1)s backoff, cap 60s + jitter, as in ADR-0009. Official live config remains 10 until a later explicit GO (Decision 7).
- **Other** errors keep today’s retry / walk / hard-exclude rules, except for the two 401 / 403 exceptions in Decision 3.

Timeout, network, and DNS remain as they are today: no same-model retry, then a walk judgement. This ADR does not change that path.

### 2. OpenCode plain 429 still does not walk (Q2)

After the ADR-0009 budget (design 3) is exhausted, an OpenCode **plain** short 429 — `RateLimitError`, or a 429 with no quota-class body under Decision 5 — **stays on Go**. It does not walk. This is the same product rule as ADR-0043 §7 today; only the leave-Go cases move to a pre-retry skip.

### 3. Narrow exceptions to the 401 / 403 hard exclude (Q3, amends ADR-0019)

ADR-0019’s hard exclude for HTTP 401 and 403 remains the default. Two exceptions only, and never by status code alone:

- OpenCode **401** whose body identifies `CreditsError` is a credit skip: walk immediately, do not treat it as an auth hard exclude.
- OpenRouter **403** whose `error.metadata.limit_source` is one of the documented budget sources `openrouter_guardrail_budget`, `openrouter_workspace_budget`, or `openrouter_key_limit` is a budget skip: walk immediately.

An unparseable 401 or 403, and any 401 or 403 from any other provider, stay hard-excluded and do not walk. Other OpenCode 401 types (for example a missing key or `AuthError`) stay hard-excluded.

### 4. OpenRouter in-flight 402 is a short, separate retry (Q4)

If HTTP 402 and `error.metadata.limit_source == "openrouter_in_flight_budget"`, do **not** walk immediately and do **not** treat it as credits exhausted.

- Parse `limit_source`. Do **not** branch on `remedy_hint`.
- After the first such failure, retry at most **2** more times (at most **3** attempts in total). This budget is independent of `rate_limit_retry_limit` and does not consume those retries.
- Honour `Retry-After` when present and **≤ 60 seconds**. If `Retry-After` is missing, back off 4s then 8s. If `Retry-After` is **greater than 60 seconds**, do not wait; walk.
- When the short budget is exhausted, walk.

Any other 402, including OpenRouter `openrouter_credits` or `openrouter_key_limit`, or a 402 with no in-flight `limit_source`, is quota / credit and walks immediately under Decision 5.

### 5. Quota / credit class (Q5)

Skip / walk immediately, with no ADR-0009 retry, when any of the following holds. Classification uses structured types and the listed extra positive signals. It must **not** use a bare “Weekly usage limit…” (or similar) message string as the sole test. `metadata.limitName` may be logged or used in optional user-facing detail later; it is **not** used to decide skip vs retry.

**OpenCode 429** whose body identifies any of:

- `GoUsageLimitError`
- `BudgetLimitError`, or the existing policy∧budget conjunction (`policy` and `budget`, including documented “Policy budget exceeded” wording already used by leave-Go)
- `FreeUsageLimitError`
- `BlackUsageLimitError` (same family; official Active Go may never see it)

The existing `go_usage_limit` substring remains an **additional** positive signal, not the primary test.

**Any non-in-flight HTTP 402**, for OpenCode or OpenRouter (Decision 4 is the only 402 exception).

**OpenRouter budget 403**, only under Decision 3.

### 6. Scope, logs, and user-facing copy (Q6)

Telegram chat, scheduled jobs, and Portal share these rules.

This cut does **not** change user-visible error sentences. A last-hop failure may still use the existing unavailable / out of quota wrapper. The last-hop context-overflow sentence in ADR-0073 stays in that ADR and is not edited here.

Logs on this path must record the classification and why the hop skipped, retried, or walked.

### 7. Official `rate_limit_retry_limit` 10 → 3 is a design lock only (Q6)

The intended official value for true rate-limit retries is the repository / ADR-0009 default of **3**. Accepting this ADR does not change official runtime config. The live official `rate_limit_retry_limit = 10` is changed only on a later explicit GO, typically after implementation is able to land.

OpenRouter mid-stream rate limits (HTTP 200, then a 429 inside the stream) are out of scope and parked.

## Non-goals

- Implementation, official config / restart, land, tag, or deploy as part of accepting this draft.
- Binding this decision to ADR-0073 or landing them in the same PR.
- Changing OpenCode plain-429 “stay on Go” after retries.
- Widening the 401 / 403 walk exceptions beyond Decision 3.
- Parsing OpenRouter `remedy_hint`, or classifying from a weekly-usage message string alone.
- Changing timeout / network / DNS retry-and-walk behaviour.
- Changing user-visible error copy, including the ADR-0073 overflow sentence.
- Handling OpenRouter mid-stream 429 in this cut.
- Probing live provider keys to capture raw payloads as a prerequisite for the docs PR.

## Acceptance criteria

- A fixture OpenCode 429 with `GoUsageLimitError` (and the other Decision 5 OpenCode quota types) walks on the first response with zero sleeps, even when `rate_limit_retry_limit` is 10.
- If an ADR-0009 loop is already in progress and a later response is quota / credit class, the loop stops and the hop walks without further sleeps.
- An OpenCode plain 429 retries up to the design limit of 3 and then stays on Go.
- An OpenCode 401 `CreditsError` walks; an OpenCode 401 without that body, and any other provider’s 401, do not walk.
- An OpenRouter 403 with a documented budget `limit_source` walks; an unparseable 403 does not.
- An OpenRouter 402 with `openrouter_in_flight_budget` retries at most twice on its own budget, honours a `Retry-After` of 60s or less, walks without waiting when `Retry-After` is greater than 60s, and walks after the short budget is exhausted. Other 402s walk immediately.
- Classification does not succeed from a weekly-usage message string alone. Logs include the class and the skip / retry / walk reason.
- Telegram, scheduled jobs, and Portal share the behaviour. No official config is changed by the docs-only change.

## Consequences

- Official 01:16-class weekly-limit turns should walk to the next fallback in seconds, not after about ten minutes of Retry-After sleeps.
- A true OpenCode throttle still retries a few times and, if it remains a plain 429, stays on Go.
- A live official retry limit of 10 will still apply to true rate-limits until a later config GO; quota-class errors will no longer consume that budget once this decision is implemented.
- Operators must not assume that every 401 is auth or that every 402 is “add credits”: in-flight 402 and `CreditsError` 401 are now distinct cases.
