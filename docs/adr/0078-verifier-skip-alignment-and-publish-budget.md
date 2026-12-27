# ADR-0078: Align home verifier rules, reply contract, and publish verification budget

- **Status:** Proposed
- **Date:** 2026-12-10
- **Amends:** [ADR-0011a](./0011a-control-plane-grill-resolutions.md) R7, in four places only: (1) the operator home files that still require a verifier on every delivery, (2) the user-visible reply contract, for every reply the user sees, (3) what “fail-closed” blocks on a publish-class turn, and (4) how a turn is recognised as publish-class. The three skip checks themselves are not changed. The source ADR file is not edited by this draft; the amendment text lives here.
- **Does not amend:** The “no config off switch” rule in ADR-0011a R7. The interactive non-publish cap of one extra re-verify round, then reply with the residual. ADR-0074 quota-class pre-retry skip (open docs pull request [#465](https://github.com/chinkan/RustFox/pull/465)). Official model config.
- **Product lock:** RustFox Product Owner agreed grill round 1 on 2026-12-10 (Q1–Q6), and added that publish-class is judged by purpose, including Cantonese 「出post」 when that asks for a Threads post. Status stays **Proposed**. This document is a draft only. It is not an implementation GO, not a live-home edit, not a land, tag, deploy, or official-config change. The stuck Muse request is out of scope.
- **Related:** Hard-coded protocol `src/work_verification_protocol.txt` and gate `src/work_verification.rs`, from [#427](https://github.com/chinkan/RustFox/pull/427), which closed [#418](https://github.com/chinkan/RustFox/issues/418). Operator home `/home/kan/.rustfox/AGENTS.md` and `/home/kan/.rustfox/skills/sup-verification-before-completion/SKILL.md`.

## Context

[#418](https://github.com/chinkan/RustFox/issues/418) locked the skip test on 2026-11-14: skip `invoke_agent(verifier)` only when the work is reversible and already evidenced. [#427](https://github.com/chinkan/RustFox/pull/427) put that test into the hard-coded Work Verification Protocol. The same issue said the live home `AGENTS.md` and the local skill `sup-verification-before-completion` must later be aligned to that text, and must not be edited until Product says to apply the home-file change.

Those home files are still stricter than the hard-coded protocol. The skill still says **“DO NOT deliver without running verifier.”** and, on FAIL or NEEDS_IMPROVEMENT, **“fix and re-verify”**, with no cap. The current home `AGENTS.md` verifier section does not restate the three skip checks.

A second gap is the user-visible reply. The parent model writes the Telegram text. That text often opens with a verifier PASS or FAIL, and sometimes apologises, instead of leading with the result or the draft.

A third gap is publish. Publish to Threads is public-facing, so it still needs one public-fact check. The current gate treats scheduled publish as fail-closed and tells the model not to end the turn as done. A verifier call that never returns, or that keeps searching and retrying on 429 or 402, then holds the user reply. The publish detector also matches only English `publish`, `post to threads`, and `threads publish`, plus tool names containing `publish`, `schedule_post`, `create_post`, or `threads_post`. Cantonese 「出post」 is not in that list. A request such as 「幫我出post, muse 登陸香港…」 can miss publish-class and be treated as skippable, while the home skill still pushes a verifier on every delivery.

## Terms

- **Three skip checks:** The 2026-11-14 checks. Skip `invoke_agent(verifier)` only when all three hold and the parent states each one:
  1. Risk class is not high: not a publish or other external post, payment, security/credential change, data delete/migration, or otherwise hard to undo.
  2. A cheap proving observation already exists in this turn (tool result, command exit, or other deterministic artifact from this message — not a remembered earlier run, not a second LLM).
  3. Residual effect is local and reversible, or the change cannot alter behavior.
  Size is not the test.
- **Publish-class:** A turn whose purpose is a public post, including a Threads post, whether the user asked to draft it or to publish it. Judged by purpose, not by an English substring.
- **Fail-closed (publish):** Do not send the post out. It does not mean withhold the user reply.
- **Verified list / unverified list:** What the one check confirmed, and what it did not. An unverified conflict lists both sides.
- **This-turn first-hand evidence:** What the user states in this turn from their own experience. It is evidence for this turn. It does not by itself skip a publish-class check.

## Decision

### 1. Home files follow the three skip checks

The hard-coded protocol already has the three skip checks. The operator home files are aligned to that same text. They are not given a stricter “always verify” rule, and they are not loosened into “never verify”.

This ADR records the wording. The live files `/home/kan/.rustfox/skills/sup-verification-before-completion/SKILL.md` and `/home/kan/.rustfox/AGENTS.md` are not edited until Product Owner confirms the apply of this draft. That later apply is not an official-config change and is not a restart.

**Skill `sup-verification-before-completion`.** Replace these two sentences.

Current:

- Final Check: “If verifier returns NEEDS_IMPROVEMENT or FAIL → fix and re-verify”
- Hard Rules: “**DO NOT** deliver without running verifier.”

Replace with:

- Skip `invoke_agent(verifier)` only when all three 2026-11-14 checks hold and the parent states each one. If any check fails, do not skip. Publish-class and scheduled news do not skip.
- On a publish-class turn, run at most one verifier call, on the evidence already attached. Do not fix-and-re-verify in a loop. If that call does not return and the turn hits the existing request timeout, HTTP 429, or HTTP 402, stop and reply with the draft plus the verified list and the unverified list. Do not publish.

**Home `AGENTS.md`.** Under **Verify 流程 / verifier**, add the three skip checks, and add: publish-class is judged by purpose; Cantonese 「出post」 that asks for a Threads post is publish-class and does not skip. Do not remove the existing notes that a verifier can be wrong, and that a no-conclusion may be narrowed and asked once. Those notes stay, but they do not authorise a second publish-class search of facts already checked.

### 2. User-visible reply contract

This applies to every reply the user sees, not only replies after a verifier.

- The first paragraph is the result or the draft.
- Do not open with verifier PASS, FAIL, or NEEDS_IMPROVEMENT.
- If the verification state is worth saying, put it after the result, as 已核 or 未核.
- Do not apologise or admit fault unless there is a real failure: a tool failure, or a contradiction that has been confirmed. A verifier FAIL against vague web text, while this-turn evidence says otherwise, is not by itself a reason to admit fault.

### 3. Publish still verifies once; fail-closed blocks the post, not the reply

Publish-class and scheduled news do not skip the verifier.

On a publish-class turn, including an interactive “write a Threads post” turn and a scheduled news publish:

- Run at most one `invoke_agent(verifier)`.
- Give that verifier the evidence already attached. The verifier must not Brave-search or fetch a fact that was already checked.
- A second round that re-searches those facts is forbidden.
- If that one call has not returned, and the wait hits the existing request timeout, HTTP 429, or HTTP 402, the parent stops waiting on that verifier and replies. Do not start another verifier. This does not change ADR-0074 quota classification or official retry config.
- Then reply to the user with the draft, the verified list, and the unverified list.
- Do not publish to Threads automatically.

“Fail-closed” in ADR-0011a R7 stays: a non-PASS verifier does not authorise the public post. It is amended so that it does not authorise holding the user reply. The scheduled-publish nudge “Do not end this turn as done” must not be read as “do not reply”. The turn ends by replying with the draft and the two lists, and by not posting.

No new official config key for seconds. The time cap is the existing `[agent] llm_request_timeout_secs` (default 180). This ADR does not change that value.

### 4. Publish-class is judged by purpose

A turn is publish-class when its purpose is a public post, including Threads. The detector must not depend on the English words `publish` or `post to threads` alone.

Cantonese 「出post」, when the user is asking to put a post on Threads, is publish-class and must not skip. The Muse request 「幫我出post, muse 登陸香港…」 is that case.

This is not a new closed phrase table for background admission, and it does not grow ADR-0069 class-2 phrases. It is the high-risk / publish test inside work verification.

### 5. User first-hand experience is this-turn evidence

If the user states a first-hand fact in this turn, that statement is this-turn evidence. Example from 2026-12-10: the user said Hong Kong is already in stepwise support, and that they received a Muse notice in Hong Kong and opened an account.

If that evidence conflicts with a vague web statement, do not FAIL-loop and do not start a second search. Put the conflict on the unverified list, show both sides, and leave the decision to the user. Do not treat the web statement as an automatic FAIL, and do not treat the user’s statement as permission to publish.

## Out of scope

- Implementing this ADR.
- Editing live home `AGENTS.md` or `sup-verification-before-completion` before Product Owner confirms the apply.
- Changing official model config, restarting or stopping the official service, land, tag, or deploy.
- Cancelling the stuck Muse request `188fdb4f-6481-403f-8d4a-246b0e32d000`, sending `/stop`, or stopping the service.
- Merging [#472](https://github.com/chinkan/RustFox/pull/472), [#473](https://github.com/chinkan/RustFox/pull/473), [#474](https://github.com/chinkan/RustFox/pull/474), or [#475](https://github.com/chinkan/RustFox/pull/475).
- Changing ADR-0074 quota classification.

## Consequences

- Home skill and home `AGENTS.md` stop contradicting the hard-coded skip test, once Product confirms the home-file apply.
- A publish-class turn still gets one fact check, and the user still gets the draft when that check fails, times out, or hits 429 or 402.
- Cantonese requests to post on Threads are publish-class.
- The user-visible reply leads with the result or the draft.
