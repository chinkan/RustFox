# ADR-0070: Wiki+CLI knowledge access (additional episodic corpus + explicit routing)

- **Status:** Proposed
- **Date:** 2026-12-04
- **Revision:** 2026-12-04, Product-accepted draft. Written after the owner locked the two remaining #460 owner calls (2026-12-04 about 14:08, Asia/Hong_Kong). Product routine locks for #460 are folded in. Five implementability items that were open in the first draft were Product-locked on 2026-12-04 about 14:15, Asia/Hong_Kong (see Product locks after draft review). Status stays Proposed until the docs-only land. Not yet in the repository.
- **Issues:** [#460](https://github.com/chinkan/RustFox/issues/460) (primary). [#459](https://github.com/chinkan/RustFox/issues/459) is closed; its Option A design is landed as ADR-0069 and is reused here, not reopened.
- **Amends:** none.
- **Does not amend:** [ADR-0069](./0069-interactive-background-tasks.md) — the compiler follows Decision 14 as landed. [ADR-0055](./0055-soul-visible-window.md) — soul remains standing context, not episodic memory. [ADR-0061](./0061-provenance-aware-knowledge.md) — evidence rules for `knowledge` are reused as vocabulary for wiki sources, not changed. [ADR-0025](./0025-sandbox-confinement.md) — sandbox confinement and trusted mode are unchanged. [ADR-0059](./0059-schedule-run-not-in-interactive-context.md) — schedule history stays as is. [ADR-0028](./0028-cli-service-verbs.md) — OS service verbs are unrelated; no `rustfox wiki …` subcommand is added.
- **Owner locks:** 2026-12-04 about 14:08, Asia/Hong_Kong, two remaining #460 owner calls: (1) one operator vault per home, instance-wide, like `knowledge`, with a per-user layout reserved for a later revision; (2) this version compiles the wiki only on an explicit user-visible compile/rebuild request; scheduled and automatic/nightly compile are later; no mandatory `/compile-wiki` command; the official entry must still call `Hub::admit` and send a visible ACK.
- **Related:** Current-code citations are from live `main` [`f94f8524b11710fe0520dc9a30dc22e629a6dd06`](https://github.com/chinkan/RustFox/commit/f94f8524b11710fe0520dc9a30dc22e629a6dd06) (2026-12-03 22:23:29, Asia/Hong_Kong). A repository-tree read on `main` during this draft (2026-12-04, about 14:10 Asia/Hong_Kong) still resolved to `f94f8524`; the highest ADR file is `docs/adr/0069-interactive-background-tasks.md`, so 0070 is the next free number.

## Context

[#460](https://github.com/chinkan/RustFox/issues/460) adds Wiki+CLI knowledge access **alongside** the existing SQLite FTS and vector RAG. RustFox on `f94f8524` already has three knowledge paths, none of which is a wiki:

1. **Conversation RAG.** `auto_retrieve_context` (`src/memory/rag.rs`) runs at the start of a turn when the text is non-empty and not an event payload (`src/agent.rs`). It skips queries shorter than 5 characters and `/` commands. It uses the conversation-scoped hybrid search `search_messages_in_conversation` (RRF of vector + FTS5, FTS5-only fallback) and injects a `<retrieved_context>` block of snippets.
2. **Memory tools.** `remember`, `recall`, and `search_memory` (`src/memory_tools.rs`). `knowledge` is keyed by `(category, key)` and has no `user_id`; it is instance-wide (`src/memory/mod.rs`). `search_memory` runs both the **unscoped** `search_messages` and `search_knowledge`. ADR-0069 Decision 8 records that `search_messages` has no conversation / user / platform filter and deliberately does not change it. `knowledge.evidence` is the provenance pointer (ADR-0061); missing or `unknown` evidence is shown as untrusted.
3. **Soul files.** `SOUL.md`, `AGENTS.md`, and `USER.md` under the home root (`src/home.rs`) are injected through the ADR-0055 visible window (`Agent::build_system_context`, `learning::soul_visible_window`). They are standing context.

File tools (`read_file`, `write_file`, `list_files`, `send_file`) are confined to the sandbox (`workspace/`) in every mode (ADR-0025; `docs/persistent-home-directory.md`). `execute_command` starts in the workspace and, under the default `trusted` mode, is not OS-confined. There is no built-in tool named `grep`.

There is no wiki corpus, no wiki tool, and no Wiki+CLI ADR on `f94f8524`. `src/background.rs` already anticipates the compiler: its module comment says “#460 (wiki compile) must call `Hub::admit` so the job stays visible and counts toward the cap of three. This module does not open another lane.” `class3_wiki_compile_shipped()` returns `false` with the comment “#460 is not in this cut. A later compiler calls `Hub::admit` directly.” The class-2 matcher `shape_wiki` already treats compile/rebuild + wiki/wikis wording as a long job. `RUNNING_CAP = 3`, `QUEUED_CAP = 10`. The short-status snapshot is redacted with `supervisor::redact::redact`.

Standing #460 Product locks (unless the owner later objects): do not replace SQLite FTS+vector RAG; the wiki is a new episodic / synthesized corpus and is not a compilation of SOUL / AGENTS / USER (ADR-0055 stands); Obsidian is not required; **routing rules are required** — the agent must not be left to “just decide”; the compiler lane uses the landed ADR-0069 design. An earlier 2026-11-28 note said “agent chooses the tool”; the later #460 lock overrides it and is not revived here.

Two owner calls were still open after the Product brief and the Researcher zero-trust review. The owner locked both on 2026-12-04 about 14:08, Asia/Hong_Kong (header above). Product routine locks for location, layout, tool surface, never-ingest list, compile sources, routing, indexing, UI, and ADR count are also binding and are not reopened here.

## Decision

### 1. Product shape (locked)

Wiki+CLI is a fourth knowledge path. It does not replace, wrap, or re-rank conversation RAG, `search_memory`, or `knowledge`. The wiki is a new **episodic / synthesized corpus** of Markdown files that the agent reads and greps with dedicated tools. It is not SOUL / AGENTS / USER and not a `knowledge` backend.

This cut has two parts:

- **Read path:** dedicated read-only tools `wiki_list`, `wiki_read`, `wiki_grep` (Decision 3).
- **Write path:** only a **wiki compiler job**, a visible Option A background job admitted through `Hub::admit` (Decision 6), started only by an explicit user-visible compile/rebuild request (Decision 7).

### 2. Corpus location, layout, and scope (locked)

- **Location.** Default `<home>/wiki/`, which is `~/.rustfox/wiki/` for the default home. It sits beside `rustfox.db`, `config.toml`, and the soul files, **outside** the sandbox (`workspace/`). Config escape hatch: `[wiki].directory`. Empty uses the home default; absolute is used verbatim; relative is rebased onto the home root, following `resolve_data_path` (`src/home.rs`). The resolved directory must not be the sandbox and must not be inside it; if a configured value resolves into the sandbox, startup reports the error and the wiki tools stay disabled (fail closed) rather than silently serving a workspace folder.
- **Layout.**

  ```
  <home>/wiki/
    index.md                 # compiler-maintained directory; human-readable, greppable
    topics/<slug>.md         # synthesized topic pages
    journal/YYYY-MM-DD.md    # optional per-day episodic synthesis, written by the compiler
  ```

- **Format.** Markdown pages. YAML front matter is not required and no Obsidian product format is required. Each page ends with a **Sources** section that records where the page came from, using the ADR-0061 evidence vocabulary (`kind`, `ref`, `captured_at`; kinds `conversation`, `file`, `url`, `unknown`) where it fits. A page with no known source records `kind: unknown` and is treated as untrusted, in the spirit of ADR-0061. The page is not upserted into `knowledge`.
- **Filenames.** `topics/<slug>.md`: slug is lowercase ASCII letters, digits, and `-`, one path segment, no `..`. `journal/YYYY-MM-DD.md`: the date is the operator's effective schedule timezone day. Other files are not published.
- **Scope unit (owner lock).** **One operator vault per home**, instance-wide, like the `knowledge` table and the shared `USER.md`. A per-user layout (for example `<home>/wiki/users/<id>/`) is **reserved for a later revision** and is not created, read, or enforced in this cut. Separate homes (`RUSTFOX_HOME`) are already separate vaults.
- **No Obsidian dependency, no import.** Obsidian is not required as a product. This cut does not import or migrate the owner's existing vault.

### 3. Read-only Wiki CLI tools (locked)

The agent-visible wiki tools in this cut are read-only:

| Tool | Does | Confinement |
| --- | --- | --- |
| `wiki_list` | Lists `index.md` entries and page paths / titles | Vault root only |
| `wiki_read` | Reads one page, or a section of one page | Vault root only |
| `wiki_grep` | Literal or simple regular-expression search over vault pages, returns page path + matching lines | Vault root only |

- These tools are implemented by the host. `wiki_grep` is **not** `execute_command` calling `rg` or `grep`.
- Path resolution uses the ADR-0025 path rules (canonicalize; no symlink escape; no `..`) with the **vault root** as the boundary, not the sandbox. A path outside the vault is rejected with a closed failure. The fallback in `read_soul_file` (`validate_sandbox_path(home, …)` then `home.join(file_name)`) must not be copied; wiki tools fail closed.
- No interactive `wiki_write`, `wiki_edit`, `wiki_delete`, or rename in this cut.
- Tool names must not collide with `read_file`, `grep`, `search_memory`, or `remember`. The three names above are locked.
- Sending a wiki page to the chat uses the existing file-send path only through a vault-validated path; it does not give the model arbitrary home reads.

### 4. Never-ingest list (locked)

The compiler and any other write into the vault must **refuse** these as source or destination, enforced by the host at publish time, not only by prompt text:

- `SOUL.md`, `AGENTS.md`, `USER.md`, and persona `agents/<persona>/SOUL.md`
- `config.toml`, SecretStore values, `rustfox.db`, embedded keys, and other secrets
- `task_messages` and tool traffic
- Messages from another `session_key` / another user
- Scheduled-run prompts and results (ADR-0059)

Compiler output is also redacted with the existing `supervisor::redact` scrubber before publish. A source hit by the never-ingest list is skipped and named in the short summary (Decision 8), without copying its content.

### 5. Compile sources (locked for this cut)

A compile/rebuild job may read only:

1. The **owning session's** interactive `messages[]` (the session that asked for the compile), including that session's ACK / result rows.
2. Files or URLs that the user **explicitly pointed to** in that compile/rebuild request (for example a named workspace file or a URL in the request text). Such files are read through the existing sandbox-confined file tools.

Not in this cut: silently reading all conversations, unscoped `search_messages` results from other sessions, the whole `knowledge` table, soul files, or scheduled-run history. A later revision may widen sources; that is an ADR amendment, not an implementation choice.

### 6. Compiler admission and lifecycle (locked; reuses ADR-0069)

- The compiler is a **visible Option A background job**. Every official compile/rebuild entry calls `Hub::admit`. It counts toward the cap of 3 running and the queue of 10 for that platform identity (Telegram `session_key` and Portal `web` identity counted separately, ADR-0069 Decision 13). It is not a hidden fourth lane.
- The owning chat receives the queue announcement or the running ACK, so the job can be reply-quoted. Reply-quote of origin / queue announcement / ACK / result steers that job; a bare message is a new turn. Intermediate compiler output stays in `task_messages`.
- `/stop`, Portal cancel, queue phrase rules, boot behaviour (running/cancelling → `failed` with `interrupted (process restart)`), and the per-attempt deadline are exactly ADR-0069 Decisions 4–7 and 10. No compiler-specific cancel or resume path.
- **Publish is a host step.** The compiler loop may draft pages in its `task_messages` and, if needed, workspace temporary files. Publishing to the vault is done by the host, which enforces the vault root, filename rules, never-ingest list, and redaction. A page is published by writing a temporary file in the same directory and renaming it, so readers never see a half-written page.
- **Concurrency.** Only one compiler job may be running or queued per home at a time, because there is one vault. A second compile request while one is running or queued is refused with an explanation and does not queue. This does not change the cap of 3 for other background jobs.
- **Restart.** A compile interrupted by restart is `failed` (ADR-0069 Decision 7) and is not resumed. The vault keeps only pages that were fully published. A later explicit compile/rebuild request re-runs the work; publish is idempotent (re-publishing the same page replaces it atomically).
- **Drafts.** Work-in-progress pages are not written into `messages[]`.

### 7. Compile trigger (owner lock)

- This version compiles the wiki **only on an explicit user-visible compile/rebuild request** from the owning user on Telegram or Portal chat. Scheduled compile and automatic / nightly compile are later.
- There is **no mandatory `/compile-wiki` command** in this cut.
- “Explicit user-visible” covers the existing ADR-0069 class-2 shape “compile or rebuild the wiki” (including tense / article variants that `shape_wiki` already accepts) and class-1 explicit background intent combined with a wiki compile request. It does **not** cover a vague request such as “help me remember these”.
- Whatever form the request takes, the official entry calls `Hub::admit` and the owning chat gets a visible ACK (or queue announcement). The class-3 hook `class3_wiki_compile_shipped()` stays `false` until the implementation PR after this ADR is Accepted; that PR wires it so that every host-recognized compile request is a visible background job (ADR-0069 Decision 12 class 3).

### 8. Final summary in `messages[]` (locked; ADR-0069 Decision 14)

The compiler's final result written to interactive `messages[]` and sent to the owning surface is a **short summary**: counts of pages created / updated, pages skipped, skipped never-ingest sources by category, and errors. It must not include corpus text, SOUL / AGENTS / USER text, secrets, or tool traffic. Because ACK and result rows are FTS- and vector-indexed and reachable through unscoped `search_messages` (ADR-0069 Decision 8), this guard is strict.

### 9. Routing rules (locked; host first-hit)

Routing is owned by the host. Tool descriptions and a system-prompt routing block may repeat these rules, but they are not the enforcement. Enforcement comes from: the vault being outside the sandbox, dedicated tools, the compiler publish gate, and no official wiki path through `execute_command`.

For a new interactive turn that is not an ADR-0069 reply-quote binding and not an ADR-0020 steer, choose the knowledge path by the **first matching rule**:

| # | Request shape | Path | Must not |
| --- | --- | --- | --- |
| 1 | Identity, persona, standing preferences, “who am I / what do you remember about how to behave” | Already-injected ADR-0055 visible window; full text only via `read_soul_file` | Use wiki tools; substitute `search_memory` or auto-RAG for identity; write wiki content into soul files |
| 2 | Exact fact stored with `remember`, where the category+key is named or clearly a settings row | `recall` | Compile or grep the wiki for it |
| 3 | Precise, structured, or named lookup over the synthesized corpus (page name, title, date, slug, “what does the wiki say about X”, “list the wiki”) | `wiki_list` / `wiki_read` / `wiki_grep`; wiki hit is the primary source for that question | Run a wiki-targeted vector search (none exists); treat auto-RAG snippets as the wiki's answer |
| 4 | Fuzzy, large-scale, or keyword-unknown recall of past conversation or `knowledge` (“we talked about something like this”, “look through earlier discussions”) | Existing paths: host auto-RAG (conversation-scoped) when eligible; `search_memory` when cross-conversation or knowledge-table search is needed | Rewrite into `wiki_grep` unless the user explicitly says wiki |
| 5 | Workspace project files being edited | `read_file` / `list_files` / (`execute_command` under ADR-0025) | Use wiki tools for workspace drafts |
| 6 | Compile or rebuild the wiki (Decision 7) | Visible Option A compiler job via `Hub::admit` | Run as a short turn, hidden work, or ad hoc `write_file` calls |
| 7 | Ambiguous request (“remember these”, “look it up”, no wiki / key / file named) | Today's short turn + existing auto-RAG; the model may call `search_memory` | Upgrade to compile; hide other tools and leave only wiki |

**Auto-RAG stays.** The host still injects `<retrieved_context>` under today's gates. It searches `messages`, not the wiki. Rule 3 says the wiki hit is primary for a named wiki lookup; it does not switch off auto-RAG.

**Fallback.** If a rule-3 wiki lookup finds nothing, the turn may continue with the existing memory path (`search_memory`) or the already-injected auto-RAG, and the answer says the wiki had no hit. A miss never starts a compile.

**Ambiguous request hosting.** Rule 7 matches ADR-0069 Decision 12: unmatched or ambiguous text stays short.

### 10. No wiki index and no dual-write (locked)

- This cut does not create a wiki FTS table or a wiki vector table. Precise lookup is `wiki_list` / `wiki_read` / `wiki_grep`.
- The compiler does not copy pages into `knowledge`, and does not copy pages into `messages[]` except for the short summary in Decision 8.
- `search_memory` is not extended to search the wiki.
- #460 does not change unscoped `search_messages` (ADR-0069 Decision 8 stands).

### 11. Sandbox and privileges (locked; ADR-0025 and ADR-0069 Decision 10 reused)

- A compiler loop has the same `sandbox.mode` and tool cap as a foreground turn on that session. No per-task sandbox subdirectory, no privilege escalation.
- Because the vault is outside the sandbox, sandbox file tools cannot write it. The host publish step is the only writer.
- Residual, pre-existing: in the default `trusted` mode, `execute_command` is not OS-confined and could in principle reach home files. This ADR does not change that and does not make `execute_command` an official wiki interface.

### 12. Visibility and UI (locked for this cut)

- Telegram / Portal chat: the user sees the queue announcement or running ACK, and the short final summary (Decision 8). Wiki reads are ordinary tool results inside a turn.
- **No Portal wiki UI** and **no Portal wiki editor** in Must.
- Short status questions about a running compile are answered from the ADR-0069 snapshot (goal, state, ACK, latest progress), which is already redacted.
- **No retention policy / TTL** in Must. The operator can inspect the vault as ordinary files. Deleting or editing pages outside the agent is not prevented by this cut; the next compile may recreate pages from its sources.

### 13. In-code copy

User-facing copy stays English, as ADR-0069 Decision 15. New strings for this cut (placeholders in `{braces}`):

- Second compile while one is running or queued: `A wiki compile is already running or queued in this home. Wait for it to finish, or cancel it, before starting another.`
- Rule-3 miss, when the turn continues on the memory path: `No wiki page matched. I checked memory instead.`
- Wiki tool path outside the vault: `That path is outside the wiki, so it cannot be used.`
- Final summary shape: `Wiki compile finished: {created} created, {updated} updated, {skipped} skipped. See the wiki index for details.` The summary may list skipped categories, never their content.

### 14. Must vs Should

**Must (this cut):**

- Vault at `<home>/wiki/` with `[wiki].directory` escape hatch, outside the sandbox; `index.md`, `topics/<slug>.md`, optional `journal/YYYY-MM-DD.md`; Markdown; Sources section per page; no Obsidian; no import.
- One operator vault per home; per-user layout reserved, not implemented.
- `wiki_list`, `wiki_read`, `wiki_grep`, read-only, confined to the vault root, fail closed.
- Compiler-only writes through a host publish step; atomic temp + rename; one compile per home at a time.
- Compile only on an explicit user-visible compile/rebuild request; every official entry calls `Hub::admit` and sends a visible ACK; no mandatory `/compile-wiki`.
- Never-ingest list enforced at publish; redaction.
- Sources limited to the owning session's interactive messages and explicitly pointed files/URLs.
- Host first-hit routing table (Decision 9); auto-RAG unchanged.
- No wiki FTS/vector index; no dual-write into `knowledge`; `search_memory` not extended; `search_messages` unchanged.
- Short redacted final summary in `messages[]`.
- Glossary terms (Decision 15).

**Should / later (not in this cut):**

- Scheduled or automatic / nightly compile.
- Per-user vault layout, enforced.
- A dedicated `/compile-wiki` command, if Product later wants one.
- Portal read-only wiki browser.
- Interactive wiki edit tools for the operator.
- Retention / TTL or stale-page cleanup.
- Wider compile sources (for example trusted `knowledge` rows), by ADR amendment.
- Wiki full-text or vector index, only by a later ADR, because it would blur the additional-path split.
- Import from an existing vault.

### 15. Glossary terms to add

Add to `GLOSSARY.md` when this ADR lands (docs change with the ADR or the implementation PR). Existing meanings of soul, RAG, and memory are not changed.

- **Wiki vault**:
  The on-disk Markdown corpus at `<home>/wiki/` (default `~/.rustfox/wiki/`, override `[wiki].directory`), outside the sandbox. One operator vault per home in this cut. New episodic / synthesized corpus.
  _Avoid_: Obsidian vault, soul files, `knowledge` table
- **Wiki page**:
  One Markdown file in the vault (`topics/<slug>.md`, `journal/YYYY-MM-DD.md`, or `index.md`) with a Sources section.
  _Avoid_: knowledge row, memory
- **Wiki CLI**:
  The read-only agent tools `wiki_list`, `wiki_read`, `wiki_grep`, confined to the vault root. Not a `rustfox` OS subcommand.
  _Avoid_: `read_file`, `execute_command`, ADR-0028 service verbs
- **Wiki compiler job**:
  A visible Option A background job admitted by `Hub::admit` that synthesizes or rebuilds wiki pages from allowed sources and publishes them through the host.
  _Avoid_: hidden lane, scheduled compile (later), `remember`
- **Knowledge routing rule**:
  The host first-hit table that picks among soul / standing context, `recall`, Wiki CLI, existing RAG / `search_memory`, workspace files, and the compiler.
  _Avoid_: agent just decides, model-chosen tool

## Impact on existing ADRs (descriptive; source ADRs are not edited here)

- **ADR-0069.** Reused. Decision 14 already requires a visible compiler job, a cap-3 slot, and a short summary with no corpus or soul dump. Decision 12 class 2 already includes “compile or rebuild the wiki”. Class 3 in code (`class3_wiki_compile_shipped()` → `false`) is wired only in the implementation PR after this ADR is Accepted.
- **ADR-0055.** Stands. Routing rule 1 keeps identity on the visible window and `read_soul_file`. The never-ingest list keeps soul files out of the vault. The 8,000-character budget is not raised.
- **ADR-0061.** Stands. Evidence vocabulary is reused in the page Sources section. `knowledge` rows are not created from wiki pages.
- **ADR-0025.** Stands. Vault confinement reuses its path rules with the vault root as the boundary. Trusted-mode `execute_command` exposure is recorded as a pre-existing residual.
- **ADR-0059.** Stands. Scheduled-run prompts are never-ingest; scheduled compile is later.

## Consequences

- The agent gains a precise, structured, greppable corpus without changing how conversation RAG, `search_memory`, or `knowledge` work.
- Routing is written down and host-enforced; the earlier “agent just decides” note is not revived.
- The vault is outside the sandbox, so ordinary file tools cannot rewrite it; the host publish step is the only writer.
- Only one compile runs per home, so two compilers cannot race on `index.md`.
- The compiler is visible, cancellable, and steerable through the landed Option A rules.
- Because the vault is instance-wide, every allowed user of the same home sees the same pages. That matches `knowledge` today; a per-user split is a later revision.
- Compiler ACK and summary rows enter interactive history, FTS, and unscoped `search_messages`; the short-summary guard keeps corpus and soul text out.
- Docs to update with the landing change: `GLOSSARY.md`; `docs/persistent-home-directory.md` (add `wiki/`; clarify the historical `user_model.md` vs the code's `USER.md`); README tool table.

## Tests / acceptance

Implementation PRs are unit-test first, with a small number of integration tests. No live user identity and no production secrets. Dev / UI are assigned by TL only after this ADR is Accepted; implementation is a later PR.

- **Location:** default vault resolves to `<home>/wiki/`; `[wiki].directory` absolute is verbatim, relative is home-rebased; a value that resolves into the sandbox disables wiki tools with a reported error.
- **Confinement:** `wiki_list` / `wiki_read` / `wiki_grep` reject `..`, absolute paths outside the vault, and symlinks that escape the vault; they fail closed (no fallback join). `read_file` / `write_file` / `list_files` cannot reach `<home>/wiki/`.
- **Read-only:** no registered interactive tool writes, edits, deletes, or renames vault pages.
- **Never-ingest:** a compile whose sources include soul files, `config.toml`, `rustfox.db`, SecretStore values, `task_messages`, another session's messages, or scheduled-run prompts skips them and names the category in the summary; the vault contains none of their content. Redaction runs before publish.
- **Sources:** the compiler reads only the owning session's interactive messages and files/URLs explicitly pointed to in the request; unscoped `search_messages` results from other sessions and the `knowledge` table are not ingested.
- **Admission:** every official compile/rebuild entry calls `Hub::admit`; the owning chat gets a visible ACK or queue announcement; the job occupies one of the 3 running slots (or queues within 10); a second compile for the same home is refused. Class 3 remains `false` until the implementation PR.
- **Publish:** pages are written atomically; an interrupted compile leaves no half-written page; a re-run replaces pages idempotently; `index.md` is refreshed.
- **Summary:** the final `messages[]` row is short, redacted, and contains no corpus or SOUL / AGENTS / USER text.
- **Routing:** table-driven tests for rules 1–7: identity → soul window / `read_soul_file`; exact key → `recall`; named wiki lookup → wiki tools; fuzzy recall → existing RAG / `search_memory`; workspace file → file tools; compile → `Hub::admit`; ambiguous → short turn, no compile. A rule-3 miss may fall back and reports “No wiki page matched”.
- **No index / dual-write:** no wiki FTS or vector table is created; publishing pages does not insert into `knowledge`; `search_memory` output does not include wiki pages.
- **Option A unchanged:** `/stop`, queue, steer, snapshot, and Portal 409 behaviour for compiler jobs match ADR-0069 tests.

## Non-goals

- Replacing SQLite FTS+vector RAG, or indexing the wiki into it.
- Compiling or replacing SOUL / AGENTS / USER.
- Requiring Obsidian or importing an existing vault.
- Scheduled or automatic / nightly compile; mandatory `/compile-wiki`.
- Per-user vault isolation in this cut.
- Portal wiki UI; TTL / retention.
- Changing ADR-0069 caps, `/stop`, steer, or queue rules; changing unscoped `search_messages`.
- Unparking #445 Nix, #436 mDNS, Dependabot, or ESP32.
- Implementing this ADR, or assigning Dev / UI, in the change that lands it.
- Any v1.0.10 retag or deploy.

## Product locks after draft review (2026-12-04 about 14:15, Asia/Hong_Kong)

These five implementability items were proposed in the first draft and are now Product-locked. They are not owner calls. The alternatives below are rejected for this cut.

1. **One compile per home at a time** (Decision 6): a second compile request while one is running or queued is refused. Do not let compiles share the normal cap of 3 and queue, and do not serialize only the publish step. There is one vault; concurrent compilers would race on `index.md` and confuse ACK / steer.
2. **`[wiki].directory` resolving into the sandbox** (Decision 2): startup reports the error and wiki tools stay disabled (fail closed). Do not silently fall back to `<home>/wiki/`; a mis-pointed config must stay visible.
3. **Filename rules** (Decision 2): `topics/<slug>.md` slug is lowercase ASCII letters, digits, and `-`, one path segment, no `..`. Journal date `journal/YYYY-MM-DD.md` uses the operator's effective schedule timezone day.
4. **New English copy** (Decision 13): keep the second-compile refusal, the rule-3 miss line, the outside-vault line, and the summary shape as written.
5. **Atomic temp + rename publish and idempotent re-run** (Decision 6): a page is published by writing a temporary file in the same directory and renaming it; a later explicit compile replaces the same page atomically. An interrupted compile leaves no half-written page.

## Rejected alternatives

- Letting the agent “just decide” which knowledge path to use. Overridden by the later #460 routing lock.
- Putting the vault in `workspace/`. It would make `write_file` / `execute_command` an unrouted write path into the corpus.
- Reusing `read_file` / `write_file` / `list_files` / `execute_command` as the official wiki interface, or `execute_command` calling `rg` for wiki grep.
- Adding a `rustfox wiki …` OS subcommand alongside ADR-0028 service verbs.
- Interactive wiki write tools in this cut.
- Building a wiki FTS / vector index, or dual-writing pages into `knowledge`.
- A hidden fourth lane for the compiler. Rejected by ADR-0069 Decision 14.
- Per-user vaults in this cut. Reserved for a later revision by the owner lock.
- Scheduled or automatic / nightly compile in this version. Later, by owner lock.
- A mandatory `/compile-wiki` command. Not required, by owner lock.
- Silently reading all conversations or the whole `knowledge` table as compile sources.
