//! In-memory prompt preparation and compaction for LLM context management.
//!
//! Tiers 1-2 (sync, 0 LLM cost):
//!   Tier 1: observation_mask — replace old tool results with placeholder,
//!           neutralize old [RustFox compacted:...] markers
//!   Tier 2: collapse_context — remove oldest tool groups entirely,
//!           insert boundary marker
//!
//! Hard-cap safety net: before dropping the oldest messages, a
//! deterministic (zero-LLM) ledger of the dropped range is inserted —
//! goal / done / pending excerpts plus regex-extracted facts and
//! artifacts — so truncation never leaves bare amnesia. Numbers, dates
//! and ids are copied by extractor, never paraphrased by a model.
//! Observation masking first follows Lindenbauer et al., *The
//! Complexity Trap* (arXiv:2508.21433): masking old observations matched
//! or beat LLM summarization at roughly half the cost. The LLM chunk
//! summary layer is deliberately not here (planned v1.1.x).
//!
//! Tiers 3-4 live in agent.rs (async, require LLM call).

use crate::llm::{ChatMessage, ContentPart, MessageContent};

/// A single compressed message, rendered as a structured marker line.
///
/// Part of the public compaction API: the unified `compact_messages` pipeline
/// emits one `CompressedMessage` per summarized message so downstream readers
/// (and the LLM itself) can tell what kind of content was compressed.
#[derive(Debug, Clone)]
pub struct CompressedMessage {
    pub role: String,
    /// "tool_call" | "tool_result" | "user" | "assistant" | "system"
    pub original_type: String,
    pub summary: String,
    pub key_data: Option<serde_json::Value>,
}

impl CompressedMessage {
    /// Render this message as a structured marker line. Tool messages embed
    /// `key_data` (e.g. counts/status codes) when present.
    ///
    /// Formats:
    /// - `[Tool: NAME] description | result: SUMMARY | status: ok|error`
    /// - `[User] TOPIC: SUMMARY`
    /// - `[Assistant] ACTION: DECISION_SUMMARY`
    /// - `[System] EVENT: NOTABLE_INFO`
    pub fn to_marker(&self) -> String {
        let summary = self.summary.trim();
        match self.original_type.as_str() {
            "tool_call" => {
                let name = self
                    .key_data
                    .as_ref()
                    .and_then(|k| k.get("name"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!summary.is_empty()).then_some(summary))
                    .unwrap_or("unknown");
                let args = self
                    .key_data
                    .as_ref()
                    .and_then(|k| k.get("args"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                format!("[Tool: {name}] {args}").trim_end().to_string()
            }
            "tool_result" => {
                let name = self
                    .key_data
                    .as_ref()
                    .and_then(|k| k.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let description = self
                    .key_data
                    .as_ref()
                    .and_then(|k| k.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let status = if let Some(s) = self
                    .key_data
                    .as_ref()
                    .and_then(|k| k.get("status"))
                    .and_then(|v| v.as_str())
                {
                    s.to_string()
                } else if summary.contains("Error") || summary.contains("error") {
                    "error".to_string()
                } else {
                    "ok".to_string()
                };
                let mut marker =
                    format!("[Tool: {name}] {description} | result: {summary} | status: {status}");
                if let Some(kd) = &self.key_data {
                    if let Ok(extra) = serde_json::to_string(kd) {
                        marker.push_str(&format!(" | {extra}"));
                    }
                }
                marker
            }
            "user" => format!("[User] TOPIC: {summary}"),
            "assistant" => format!("[Assistant] ACTION: {summary}"),
            "system" => format!("[System] EVENT: {summary}"),
            other => format!("[{other}] {summary}"),
        }
    }
}

/// Percentage of `context_window` tokens that triggers Tier 1 (observation masking).
const OBSERVATION_MASK_PCT: f64 = 0.70;
/// Percentage of `context_window` tokens that triggers Tier 2 (context collapse).
const COLLAPSE_PCT: f64 = 0.75;
/// Utilization fraction (estimated tokens / context_window) at which the
/// unified compaction pipeline begins summarizing the oldest messages.
///
/// This compares *messages alone* against the full provider window, so it
/// must leave room for what the estimate does not include: routed tool
/// schemas (up to ~20% of the window), the output reserve, and residual
/// estimator error. At the old 0.85 a run estimated at 36,225 tokens in a
/// 49,152 window (74%) never compacted, yet the real prompt overflowed.
/// 0.65 keeps messages + schemas + reserve inside the window.
pub const COMPACT_TRIGGER_PCT: f64 = 0.65;
/// Minimum turns between Tier 3/4 compactions.
pub const PRESERVED_TOOL_GROUPS: usize = 6;
/// Safety-net cap as a fraction of `context_window` tokens. Must stay
/// ≥ 0.90 and above [`COLLAPSE_PCT`]. Tier 3 summary failure does not use
/// this cap; it defers (ADR 0003 Q7).
const PROMPT_HARD_CAP_PCT: f64 = 0.90;
/// Inserted when the token hard cap drops oldest non-protected messages.
/// A safety-net truncation, not a failed summary.
pub(crate) const PROMPT_HARD_CAP_MARKER: &str =
    "★ earlier conversation dropped — prompt hard-cap truncation ★";
/// Floor message count for the Tier 1/2 gate in [`prepare_messages_for_llm`].
/// Not the Tier 3 summarizer trigger, and never a gate on the token-only
/// emergency tool-result cap or the hard-cap safety net.
const COMPACT_MIN_MESSAGE_COUNT: usize = 15;
/// Maximum characters of one tool result admitted to the transcript.
///
/// A single tool result added 10.6k–18.1k estimated tokens in the
/// 2026-12-23 scheduled-run overflows. 16k characters keeps even dense
/// JSON/code to roughly 5k estimated tokens while leaving enough head and
/// tail for ordinary file/command evidence. Larger payloads belong in the
/// vault/workspace and should be re-read in narrower ranges or as a digest.
pub const MAX_TOOL_RESULT_CHARS: usize = 16_000;
const TOOL_RESULT_HEAD_CHARS: usize = 12_000;
const TOOL_RESULT_TAIL_CHARS: usize = 3_000;

/// Keep for backward compat — `is_compacted_regurgitation` references this.
pub const COMPACTION_MARKER_PREFIX: &str = "[RustFox compacted:";

/// Statistics about prompt preparation and compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptStats {
    pub original_message_count: usize,
    pub prepared_message_count: usize,
    pub original_prompt_chars: usize,
    pub prepared_prompt_chars: usize,
    pub compaction_applied: bool,
    /// Estimated tokens before / after preparation (budget telemetry).
    pub original_tokens: usize,
    pub prepared_tokens: usize,
    /// Tool results replaced by masking stubs in the prepared prompt.
    pub masked_tool_results: usize,
    /// The hard-cap safety net dropped oldest messages this prepare.
    pub hard_cap_applied: bool,
    /// A deterministic ledger replaced the dropped range.
    pub ledger_inserted: bool,
    /// Which tiers ran: "none", "tier1", "tier1+tier2+hard-cap", …
    pub tier: &'static str,
}

/// Process-lifetime prompt-budget counters (v1.0.12 telemetry).
///
/// Counts are measured, never estimated from config: every
/// [`prepare_messages_for_llm`] call records its tier outcome and token
/// peaks here. Surfaced in logs and portal `/api/stats` as
/// `promptBudget`, so hard-cap frequency per day and peak tokens are
/// observable instead of guessed. Reset on process restart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptBudgetTelemetry {
    pub prepare_calls: usize,
    pub compaction_calls: usize,
    pub masking_calls: usize,
    pub masked_tool_results: usize,
    pub collapse_calls: usize,
    pub hard_cap_calls: usize,
    pub ledger_insertions: usize,
    pub peak_original_tokens: usize,
    pub peak_prepared_tokens: usize,
}

mod telemetry {
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub static PREPARE_CALLS: AtomicUsize = AtomicUsize::new(0);
    pub static COMPACTION_CALLS: AtomicUsize = AtomicUsize::new(0);
    pub static MASKING_CALLS: AtomicUsize = AtomicUsize::new(0);
    pub static MASKED_TOOL_RESULTS: AtomicUsize = AtomicUsize::new(0);
    pub static COLLAPSE_CALLS: AtomicUsize = AtomicUsize::new(0);
    pub static HARD_CAP_CALLS: AtomicUsize = AtomicUsize::new(0);
    pub static LEDGER_INSERTIONS: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK_ORIGINAL_TOKENS: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK_PREPARED_TOKENS: AtomicUsize = AtomicUsize::new(0);

    pub fn load(counter: &AtomicUsize) -> usize {
        counter.load(Ordering::Relaxed)
    }

    pub fn bump(counter: &AtomicUsize, by: usize) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn peak(counter: &AtomicUsize, value: usize) {
        counter.fetch_max(value, Ordering::Relaxed);
    }
}

/// Snapshot the process prompt-budget counters.
pub fn prompt_budget_telemetry() -> PromptBudgetTelemetry {
    use telemetry as t;
    PromptBudgetTelemetry {
        prepare_calls: t::load(&t::PREPARE_CALLS),
        compaction_calls: t::load(&t::COMPACTION_CALLS),
        masking_calls: t::load(&t::MASKING_CALLS),
        masked_tool_results: t::load(&t::MASKED_TOOL_RESULTS),
        collapse_calls: t::load(&t::COLLAPSE_CALLS),
        hard_cap_calls: t::load(&t::HARD_CAP_CALLS),
        ledger_insertions: t::load(&t::LEDGER_INSERTIONS),
        peak_original_tokens: t::load(&t::PEAK_ORIGINAL_TOKENS),
        peak_prepared_tokens: t::load(&t::PEAK_PREPARED_TOKENS),
    }
}

fn record_telemetry(stats: &PromptStats) {
    use telemetry as t;
    t::bump(&t::PREPARE_CALLS, 1);
    if stats.compaction_applied {
        t::bump(&t::COMPACTION_CALLS, 1);
    }
    if stats.masked_tool_results > 0 {
        t::bump(&t::MASKING_CALLS, 1);
        t::bump(&t::MASKED_TOOL_RESULTS, stats.masked_tool_results);
    }
    if stats.tier.contains("tier2") {
        t::bump(&t::COLLAPSE_CALLS, 1);
    }
    if stats.hard_cap_applied {
        t::bump(&t::HARD_CAP_CALLS, 1);
    }
    if stats.ledger_inserted {
        t::bump(&t::LEDGER_INSERTIONS, 1);
    }
    t::peak(&t::PEAK_ORIGINAL_TOKENS, stats.original_tokens);
    t::peak(&t::PEAK_PREPARED_TOKENS, stats.prepared_tokens);
}

/// A prepared prompt ready for LLM consumption.
#[derive(Debug, Clone)]
pub struct PreparedPrompt {
    pub messages: Vec<ChatMessage>,
    pub stats: PromptStats,
}

/// Cap one tool result before it enters the transcript.
///
/// Small results are returned byte-for-byte. Oversized results keep a
/// generous head and tail plus an explicit marker with the original size
/// and omitted character count, so truncation is never silent and the
/// model knows to re-read a narrower range or use a digest instead of
/// treating the excerpt as complete evidence.
pub fn cap_tool_result_text(text: &str) -> String {
    let total_chars = text.chars().count();
    if total_chars <= MAX_TOOL_RESULT_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(TOOL_RESULT_HEAD_CHARS).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(TOOL_RESULT_TAIL_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let omitted = total_chars - TOOL_RESULT_HEAD_CHARS - TOOL_RESULT_TAIL_CHARS;
    format!(
        "{head}\n\n[tool result truncated by RustFox: original {total_chars} chars / {} bytes; omitted {omitted} chars from the middle; kept first {TOOL_RESULT_HEAD_CHARS} and last {TOOL_RESULT_TAIL_CHARS} chars. Re-read a narrower range or use a digest file for the omitted content.]\n\n{tail}",
        text.len()
    )
}

fn cap_oversized_tool_results(messages: &[ChatMessage]) -> (Vec<ChatMessage>, bool) {
    let mut changed = false;
    let capped = messages
        .iter()
        .map(|msg| {
            if msg.role != "tool" {
                return msg.clone();
            }
            let Some(MessageContent::Text(text)) = msg.content.as_ref() else {
                return msg.clone();
            };
            if text.chars().count() <= MAX_TOOL_RESULT_CHARS {
                return msg.clone();
            }
            changed = true;
            let mut capped = msg.clone();
            capped.content = Some(MessageContent::Text(cap_tool_result_text(text)));
            capped
        })
        .collect();
    (capped, changed)
}

/// Estimate the UTF-8 byte size of a prompt from its messages.
///
/// Budget checks use [`estimate_tokens`]. This remains for logs and for
/// callers that want the raw size.
pub fn estimate_prompt_bytes(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|msg| {
            let content_chars = msg.content.as_ref().map(|c| c.as_text().len()).unwrap_or(0);
            let tool_args_chars = msg
                .tool_calls
                .as_ref()
                .map(|calls| {
                    calls
                        .iter()
                        .map(|call| call.function.arguments.len())
                        .sum::<usize>()
                })
                .unwrap_or(0);
            content_chars + tool_args_chars
        })
        .sum()
}

/// Per-message chat-template overhead (role markers / special tokens).
const MESSAGE_OVERHEAD_TOKENS: usize = 6;
/// Per-tool-call overhead (call framing) on top of name + arguments.
const TOOL_CALL_OVERHEAD_TOKENS: usize = 6;
/// Flat allowance per image part, whose tokens `as_text()` cannot see.
const IMAGE_PART_TOKENS: usize = 1_024;

/// Estimate token count from messages, CJK- and structure-aware.
///
/// Deliberately conservative: this estimate gates compaction, so
/// understating is the dangerous direction. The old Latin/4 + CJK×1 rule
/// understated a real prompt by ~30% (estimated 36,225 tokens, actual over
/// a 49,152 window) because structured content — JSON tool results, URLs,
/// code, digits, punctuation — tokenizes far denser than prose, and
/// per-message template overhead, tool names, reasoning content, and image
/// parts were not counted at all. Weights (milli-tokens per char):
/// CJK 1.15, alphanumeric/space 0.30 (~3.3 chars/token), everything else
/// (punctuation, symbols, newlines, emoji) 0.65. Plus fixed overhead per
/// message and per tool call. This is the single token estimate for the
/// Tier 3 trigger and the Tier 1/2/hard-cap prompt budget (ADR 0003 Q3).
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    let mut milli = 0usize;
    for msg in messages {
        milli += MESSAGE_OVERHEAD_TOKENS * 1_000;
        milli += text_milli_tokens(&msg.role);
        if let Some(content) = msg.content.as_ref() {
            match content {
                MessageContent::Text(text) => milli += text_milli_tokens(text),
                MessageContent::Parts(parts) => {
                    for part in parts {
                        match part {
                            ContentPart::Text { text } => milli += text_milli_tokens(text),
                            ContentPart::ImageUrl { .. } => {
                                milli += IMAGE_PART_TOKENS * 1_000;
                            }
                        }
                    }
                }
            }
        }
        if let Some(reasoning) = msg.reasoning_content.as_ref() {
            milli += text_milli_tokens(reasoning);
        }
        if let Some(id) = msg.tool_call_id.as_ref() {
            milli += text_milli_tokens(id);
        }
        if let Some(calls) = msg.tool_calls.as_ref() {
            for call in calls {
                milli += TOOL_CALL_OVERHEAD_TOKENS * 1_000;
                milli += text_milli_tokens(&call.id);
                milli += text_milli_tokens(&call.function.name);
                milli += text_milli_tokens(&call.function.arguments);
            }
        }
    }
    milli.div_ceil(1_000)
}

/// Estimated tokens for one text blob, same weights as
/// [`estimate_tokens`]. For budget-breakdown telemetry (system prompt,
/// skills section, …) where there is no message framing.
pub fn estimate_text_tokens(text: &str) -> usize {
    text_milli_tokens(text).div_ceil(1_000)
}

fn text_milli_tokens(text: &str) -> usize {
    text.chars()
        .map(|ch| {
            if is_cjk(ch) {
                1_150
            } else if ch.is_alphanumeric() || ch == ' ' {
                300
            } else {
                650
            }
        })
        .sum()
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x2E80..=0x2EFF | // CJK Radicals Supplement
        0x3000..=0x303F | // CJK punctuation
        0x3040..=0x30FF | // Hiragana + Katakana
        0x3400..=0x4DBF | // CJK Extension A
        0x4E00..=0x9FFF | // CJK Unified Ideographs
        0xAC00..=0xD7AF   // Hangul
    )
}

/// First index of the protected tail — messages from this index on are kept
/// verbatim (ADR 0003 Q4): the last two user turns plus the active exchange,
/// capped at 20% of `window` tokens. The boundary never splits a
/// [tool_call, tool_result] pair, and **never advances past `last_user`** so
/// mid-turn tool traffic after the current ask stays inside the protected
/// active exchange (hard-cap / compact consumers must not drop the ask).
/// Returns 0 when nothing can be protected (no user messages) — callers
/// treat 0 as "do not compact".
pub fn protected_tail_start(messages: &[ChatMessage], window: usize) -> usize {
    let user_idx: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "user")
        .map(|(i, _)| i)
        .collect();
    if user_idx.is_empty() {
        return 0;
    }
    let last_user = *user_idx.last().expect("non-empty");
    let base = if user_idx.len() >= 2 {
        user_idx[user_idx.len() - 2]
    } else {
        user_idx[0]
    };
    if base == 0 {
        return 0; // would protect the system message — nothing to compact
    }

    let mut start = base;
    let cap_tokens = window / 5;
    while start < last_user && estimate_tokens(&messages[start..]) > cap_tokens {
        start += 1;
    }

    // Never split a [tool_call, tool_result] pair — but never eject the
    // current user: tool groups after `last_user` belong to the protected
    // active exchange (mid-turn prepare / hard-cap must keep the ask).
    loop {
        let mut changed = false;
        let mut i = start;
        while i < messages.len() {
            let msg = &messages[i];
            if msg.has_tool_calls() {
                let call_ids: Vec<&str> = msg
                    .tool_calls
                    .iter()
                    .flatten()
                    .map(|c| c.id.as_str())
                    .collect();
                let mut last_result = i;
                for (offset, m) in messages.iter().skip(i + 1).enumerate() {
                    let j = i + 1 + offset;
                    if m.role == "tool"
                        && m.tool_call_id
                            .as_deref()
                            .is_some_and(|id| call_ids.contains(&id))
                    {
                        last_result = j;
                    } else if m.role != "tool" {
                        break;
                    }
                }
                // Advance past a complete pair only when it sits *before*
                // the current user. Clamping at `last_user` keeps post-ask
                // tool traffic in the protected active exchange.
                let candidate = (last_result + 1).min(last_user);
                if candidate > start {
                    start = candidate;
                    changed = true;
                }
            }
            i += 1;
        }
        if start > 0 {
            let prev = &messages[start - 1];
            if prev.role == "tool" {
                let call_in_tail = messages[start..].iter().any(|m| {
                    m.has_tool_calls()
                        && m.tool_calls.as_ref().is_some_and(|calls| {
                            calls
                                .iter()
                                .any(|c| Some(c.id.as_str()) == prev.tool_call_id.as_deref())
                        })
                });
                if call_in_tail {
                    start -= 1;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    start
}

/// Seven level-2 headings of the structured handoff (ADR-0064 / #384).
/// Heading 2 is **Constraints & Preferences**. Empty sections stay present.
pub const HANDOFF_SECTION_HEADINGS: [&str; 7] = [
    "Goal",
    "Constraints & Preferences",
    "Progress",
    "Key Decisions",
    "Relevant Files",
    "Next Steps",
    "Critical Context",
];

/// Progress buckets under `## Progress`.
pub const HANDOFF_PROGRESS_BUCKETS: [&str; 3] = ["Done", "In Progress", "Blocked"];

/// Instructions for the live Tier-3 summarizer and for
/// [`build_compact_summary_prompt`]. One schema, updated in place.
pub fn handoff_summary_instructions() -> String {
    let mut skeleton = String::new();
    for heading in HANDOFF_SECTION_HEADINGS {
        skeleton.push_str(&format!("## {heading}\n"));
        if heading == "Progress" {
            for bucket in HANDOFF_PROGRESS_BUCKETS {
                skeleton.push_str(&format!("### {bucket}\n"));
            }
        }
    }
    format!(
        "You maintain one structured handoff of a long conversation.\n\
         Update each section in place. Output the full document, not a delta \
         and not a second copy of the previous handoff.\n\
         Target length: about 1500–3000 tokens.\n\
         \n\
         HEADINGS (level 2, this order, every section present). \
         Empty sections stay, with the placeholder None.\n\
         {skeleton}\n\
         MUST PRESERVE verbatim (do not paraphrase) from the previous handoff \
         and the new messages:\n\
         - file paths, URLs, issue/PR numbers, commit SHAs, conversation ids, \
         tool_call ids, message ids\n\
         - stated decisions, constraints, and task status strings\n\
         \n\
         Output ONLY the handoff. No preamble and no markers.\n"
    )
}

/// Create a recovery nudge message appropriate for the conversation context.
pub fn recovery_nudge_for(messages: &[ChatMessage]) -> ChatMessage {
    let previous_is_tool = messages.last().is_some_and(|msg| msg.role == "tool");
    let handoff = "Read the structured handoff (Goal, Constraints & Preferences, Progress, Key Decisions, Relevant Files, Next Steps, Critical Context) for context.";

    let content = if previous_is_tool {
        format!(
            "Continue from the tool result above. {handoff} Either call the next required tool or provide a final answer."
        )
    } else {
        format!(
            "Continue from the user's request above. {handoff} Either call the next required tool or provide a final answer."
        )
    };

    ChatMessage {
        role: "system".to_string(),
        content: Some(MessageContent::Text(content)),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

fn excerpt_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

fn result_excerpt(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= 280 {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(180).collect();
    let tail: String = trimmed
        .chars()
        .rev()
        .take(80)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head} …[masked middle]… {tail}")
}

/// First durable pointer in a text blob — vault URI, URL, or file
/// path — so a masked stub still says where the full payload lives.
/// Deterministic scan, no LLM.
pub fn extract_pointer(text: &str) -> Option<String> {
    static POINTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = POINTER_RE.get_or_init(|| {
        regex::Regex::new(
            r#"(vault://[^\s\]\)"']+|https?://[^\s\]\)"']+|~/[^\s\]\)"':]+|(?:/[\w.\-]+){2,})"#,
        )
        .expect("pointer regex")
    });
    re.find(text)
        .map(|m| m.as_str().trim_end_matches(['.', ',', ';']).to_string())
}

/// Evidence-preserving stub for a masked tool result.
///
/// Keeps the reasoning/action side intact (the assistant tool-call
/// message itself is untouched by masking) and replaces only the
/// observation payload with tool name, arguments excerpt, original
/// size, a durable pointer when the result named one, and a head/tail
/// excerpt — the Complexity Trap (arXiv:2508.21433) masking shape.
pub fn masked_tool_result_stub(messages: &[ChatMessage], tool_msg: &ChatMessage) -> String {
    let id = tool_msg.tool_call_id.as_deref().unwrap_or("");
    let call = messages
        .iter()
        .filter_map(|m| m.tool_calls.as_ref())
        .flatten()
        .find(|c| c.id == id);
    let result = tool_msg
        .content
        .as_ref()
        .map(|c| c.as_text())
        .unwrap_or_default();
    let size = format!("size={}chars/{}bytes", result.chars().count(), result.len());
    let pointer = extract_pointer(&result)
        .map(|p| format!(" pointer={}", excerpt_chars(&p, 160)))
        .unwrap_or_default();
    match call {
        Some(call) => format!(
            "[previous tool result — masked; tool={} args={} {size}{pointer} result_excerpt={}]",
            call.function.name,
            excerpt_chars(&call.function.arguments, 120),
            result_excerpt(&result)
        ),
        None => format!(
            "[previous tool result — masked; {size}{pointer} result_excerpt={}]",
            result_excerpt(&result)
        ),
    }
}

/// Tier 1: Observation Masking
///
/// Replace old tool result content with a masked placeholder. The LLM
/// knows it made the call but the bulky payload is gone. Also neutralize
/// any old [RustFox compacted:...] markers in tool call arguments.
///
/// Trigger: estimated tokens > context_window * OBSERVATION_MASK_PCT.
/// Applies to: tool results older than PRESERVED_TOOL_GROUPS.
pub fn observation_mask(messages: &[ChatMessage], context_window: usize) -> Vec<ChatMessage> {
    let threshold = token_threshold(context_window, OBSERVATION_MASK_PCT);
    if estimate_tokens(messages) <= threshold {
        return messages.to_vec();
    }

    // Identify tool groups
    let tool_groups = find_tool_groups(messages);
    let preserved_start = tool_groups.len().saturating_sub(PRESERVED_TOOL_GROUPS);

    let mut preserved_indices = std::collections::HashSet::new();
    for group in tool_groups.iter().skip(preserved_start) {
        preserved_indices.insert(group.assistant_idx);
        for &ti in &group.tool_result_indices {
            preserved_indices.insert(ti);
        }
    }

    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            // System and user: pass through
            if msg.role == "system" || msg.role == "user" {
                return msg.clone();
            }

            // Preserved indices: pass through
            if preserved_indices.contains(&idx) {
                return msg.clone();
            }

            // Neutralize old compaction markers in tool call arguments
            if msg.role == "assistant" && msg.has_tool_calls() {
                let mut compacted = msg.clone();
                if let Some(calls) = &mut compacted.tool_calls {
                    for call in calls.iter_mut() {
                        if call.function.arguments.contains(COMPACTION_MARKER_PREFIX) {
                            call.function.arguments = call
                                .function
                                .arguments
                                .replace(COMPACTION_MARKER_PREFIX, "[compacted");
                        }
                    }
                }
                return compacted;
            }

            // Mask tool results, but retain an evidence stub: tool name,
            // arguments excerpt, and head/tail of the result. A bare
            // placeholder caused small models to forget findings they had
            // already established and re-run discovery (2026-12-15 trace).
            if msg.role == "tool" {
                let mut masked = msg.clone();
                masked.content = Some(MessageContent::Text(masked_tool_result_stub(messages, msg)));
                return masked;
            }

            msg.clone()
        })
        .collect()
}

/// Tier 2: Context Collapse
///
/// Remove the oldest 50% of non-preserved tool groups (assistant + tool
/// messages). Insert a structural boundary marker at the collapse point
/// so the LLM doesn't perceive a confusing jump.
///
/// Trigger: estimated tokens > context_window * COLLAPSE_PCT.
pub fn collapse_context(messages: &[ChatMessage], context_window: usize) -> Vec<ChatMessage> {
    let threshold = token_threshold(context_window, COLLAPSE_PCT);
    if estimate_tokens(messages) <= threshold {
        return messages.to_vec();
    }

    let tool_groups = find_tool_groups(messages);
    let non_preserved_count = tool_groups.len().saturating_sub(PRESERVED_TOOL_GROUPS);
    // Remove oldest 50% of non-preserved groups only
    let keep_start = non_preserved_count / 2;

    let mut keep_indices = std::collections::HashSet::new();

    for (i, group) in tool_groups.iter().enumerate() {
        if i >= keep_start {
            keep_indices.insert(group.assistant_idx);
            for &ti in &group.tool_result_indices {
                keep_indices.insert(ti);
            }
        }
    }

    // Always keep system + user messages
    for (idx, msg) in messages.iter().enumerate() {
        if msg.role == "system" || msg.role == "user" {
            keep_indices.insert(idx);
        }
    }

    // Keep messages after the last kept group
    if let Some(last_keep) = tool_groups
        .iter()
        .rev()
        .find(|g| keep_indices.contains(&g.assistant_idx))
    {
        for idx in (last_keep.assistant_idx + 1)..messages.len() {
            keep_indices.insert(idx);
        }
    }

    // Evidence stubs for groups being collapsed away, so findings survive
    // even though the bulky groups are removed.
    let removed_stubs: Vec<String> = tool_groups
        .iter()
        .filter(|g| !keep_indices.contains(&g.assistant_idx))
        .flat_map(|g| g.tool_result_indices.iter())
        .map(|&ti| masked_tool_result_stub(messages, &messages[ti]))
        .take(12)
        .collect();
    let boundary_text = if removed_stubs.is_empty() {
        "★ earlier conversation collapsed ★".to_string()
    } else {
        format!(
            "★ earlier conversation collapsed ★\nEvidence retained from collapsed tool results:\n{}",
            removed_stubs.join("\n")
        )
    };

    // Build result: filter to kept indices in order, inserting boundary marker
    let mut result: Vec<ChatMessage> = Vec::new();
    let mut inserted_boundary = false;

    // Find the first index that is kept after the removal zone
    let boundary_group_idx = tool_groups
        .iter()
        .position(|g| keep_indices.contains(&g.assistant_idx));

    for (idx, msg) in messages.iter().enumerate() {
        if keep_indices.contains(&idx) {
            if !inserted_boundary {
                if let Some(bg_idx) = boundary_group_idx {
                    if let Some(group) = tool_groups.iter().find(|g| g.assistant_idx == idx) {
                        if tool_groups
                            .iter()
                            .position(|g| g.assistant_idx == group.assistant_idx)
                            == Some(bg_idx)
                        {
                            result.push(ChatMessage {
                                role: "system".to_string(),
                                content: Some(MessageContent::Text(boundary_text.clone())),
                                tool_calls: None,
                                tool_call_id: None,
                                reasoning_content: None,
                            });
                            inserted_boundary = true;
                        }
                    }
                } else {
                    inserted_boundary = true;
                }
            }
            result.push(msg.clone());
        }
    }

    // If boundary still not inserted and messages were removed
    if !inserted_boundary && messages.len() > result.len() {
        let boundary_msg = ChatMessage {
            role: "system".to_string(),
            content: Some(MessageContent::Text(boundary_text.clone())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        if result.is_empty() {
            result.push(boundary_msg);
        } else {
            result.insert(1, boundary_msg);
        }
    }

    result
}

/// Helper: identify tool groups in a message list.
pub struct ToolGroup {
    pub assistant_idx: usize,
    pub tool_result_indices: Vec<usize>,
}

pub fn find_tool_groups(messages: &[ChatMessage]) -> Vec<ToolGroup> {
    let mut groups: Vec<ToolGroup> = Vec::new();
    let mut current: Option<ToolGroup> = None;

    for (idx, msg) in messages.iter().enumerate() {
        if msg.role == "assistant" && msg.has_tool_calls() {
            if let Some(g) = current.take() {
                groups.push(g);
            }
            current = Some(ToolGroup {
                assistant_idx: idx,
                tool_result_indices: Vec::new(),
            });
        } else if msg.role == "tool" {
            if let Some(ref mut g) = current {
                g.tool_result_indices.push(idx);
            }
        } else if current.is_some() {
            if let Some(g) = current.take() {
                groups.push(g);
            }
        }
    }
    if let Some(g) = current {
        groups.push(g);
    }
    groups
}

/// Prepare messages for LLM by applying compaction if needed.
///
/// Sync function: applies Tiers 1-2 only.
/// - Tier 1: observation masking (replace old tool results with placeholder)
/// - Tier 2: context collapse (remove oldest tool groups, insert boundary marker)
///
/// If still over `PROMPT_HARD_CAP_PCT` * `context_window` tokens after both
/// tiers, drop the oldest non-protected messages and insert
/// `PROMPT_HARD_CAP_MARKER`. The protected tail is never trimmed here.
pub fn prepare_messages_for_llm(messages: &[ChatMessage], context_window: usize) -> PreparedPrompt {
    let original_message_count = messages.len();
    let original_prompt_bytes = estimate_prompt_bytes(messages);
    let original_tokens = estimate_tokens(messages);

    let emergency_threshold = token_threshold(context_window, COMPACT_TRIGGER_PCT);
    let obs_threshold = token_threshold(context_window, OBSERVATION_MASK_PCT);
    let coll_threshold = token_threshold(context_window, COLLAPSE_PCT);
    let hard_cap_tokens = token_threshold(context_window, PROMPT_HARD_CAP_PCT);

    // The message-count floor only defers the mild Tier 1/2 masking on
    // short transcripts. Token pressure alone must still fire an emergency
    // pass: on 2026-12-23 three scheduled runs overflowed in under 15
    // messages because one tool result added 10.6k–18.1k estimated tokens
    // and Tier 1/2 never ran. The emergency pass caps oversized tool
    // results (recent/preserved groups included) without masking or
    // collapsing a short conversation; the hard-cap safety net below also
    // ignores the floor.
    let emergency = original_tokens > emergency_threshold;
    let (capped_messages, tool_cap_applied) = if emergency {
        cap_oversized_tool_results(messages)
    } else {
        (messages.to_vec(), false)
    };
    let long_transcript = original_message_count > compact_min_message_count(context_window);
    let should_compact = tool_cap_applied
        || original_tokens > hard_cap_tokens
        || (original_tokens > obs_threshold && long_transcript);

    let (prepared_messages, tier) =
        if should_compact && (long_transcript || original_tokens > hard_cap_tokens) {
            // Tier 1: observation masking (on the emergency-capped copy).
            let after_tier1 = observation_mask(&capped_messages, context_window);

            // Tier 2: context collapse if still over COLLAPSE_PCT
            let tier2 = estimate_tokens(&after_tier1) > coll_threshold;
            let after_tier2 = if tier2 {
                collapse_context(&after_tier1, context_window)
            } else {
                after_tier1
            };

            // Safety net (ADR 0003 Q7 step 3): if still over the token hard cap
            // after Tiers 1-2, drop the OLDEST non-protected traffic only — the
            // last two user turns + active exchange always survive. Summary
            // failure does not reach this branch; it defers without truncating.
            let hard_cap = estimate_tokens(&after_tier2) > hard_cap_tokens;
            let tier = match (tool_cap_applied, tier2, hard_cap) {
                (false, false, false) => "tier1",
                (false, true, false) => "tier1+tier2",
                (false, false, true) => "tier1+hard-cap",
                (false, true, true) => "tier1+tier2+hard-cap",
                (true, false, false) => "tool-cap+tier1",
                (true, true, false) => "tool-cap+tier1+tier2",
                (true, false, true) => "tool-cap+tier1+hard-cap",
                (true, true, true) => "tool-cap+tier1+tier2+hard-cap",
            };
            let prepared = if hard_cap {
                truncate_to_hard_cap(&after_tier2, context_window)
            } else {
                after_tier2
            };
            (prepared, tier)
        } else if tool_cap_applied {
            (capped_messages, "emergency-tool-cap")
        } else {
            (messages.to_vec(), "none")
        };

    let prepared_message_count = prepared_messages.len();
    let prepared_prompt_bytes = estimate_prompt_bytes(&prepared_messages);
    let prepared_tokens = estimate_tokens(&prepared_messages);
    let masked_tool_results = prepared_messages
        .iter()
        .filter(|m| {
            m.role == "tool" && message_text(m).starts_with("[previous tool result — masked;")
        })
        .count();
    let hard_cap_applied = tier.contains("hard-cap");
    let ledger_inserted = hard_cap_applied
        && prepared_messages
            .iter()
            .any(|m| message_text(m).contains("Ledger of the"));

    let stats = PromptStats {
        original_message_count,
        prepared_message_count,
        original_prompt_chars: original_prompt_bytes,
        prepared_prompt_chars: prepared_prompt_bytes,
        compaction_applied: should_compact,
        original_tokens,
        prepared_tokens,
        masked_tool_results,
        hard_cap_applied,
        ledger_inserted,
        tier,
    };
    record_telemetry(&stats);

    if tier == "none" {
        tracing::debug!(
            tokens = original_tokens,
            bytes = original_prompt_bytes,
            context_window,
            tier,
            "prepare_messages_for_llm budget"
        );
    } else {
        let telemetry = prompt_budget_telemetry();
        tracing::info!(
            tokens = original_tokens,
            bytes = original_prompt_bytes,
            prepared_tokens,
            prepared_bytes = prepared_prompt_bytes,
            context_window,
            tier,
            masked_tool_results,
            hard_cap_applied,
            ledger_inserted,
            process_hard_cap_calls = telemetry.hard_cap_calls,
            process_compaction_calls = telemetry.compaction_calls,
            peak_original_tokens = telemetry.peak_original_tokens,
            "prepare_messages_for_llm budget"
        );
    }

    PreparedPrompt {
        messages: prepared_messages,
        stats,
    }
}

/// Force-shrink a prompt to `budget_tokens` after the provider has already
/// rejected it as too long (context overflow). Stronger than
/// [`prepare_messages_for_llm`]: the normal tiers preserve the last
/// [`PRESERVED_TOOL_GROUPS`] tool groups and the protected tail verbatim,
/// so one huge recent tool result can survive every tier and overflow
/// again on retry. Here, if the tiers are not enough, oversized tool
/// results are excerpted (head + tail) regardless of recency, then the
/// largest remaining non-system messages are excerpted down until the
/// estimate fits. The system prompt and the last user turn are excerpted
/// only as a last resort, and never removed. Best-effort: returns the
/// smallest prompt it could build even if still over budget.
pub fn shrink_messages_to_budget(
    messages: &[ChatMessage],
    budget_tokens: usize,
) -> Vec<ChatMessage> {
    if budget_tokens == 0 || estimate_tokens(messages) <= budget_tokens {
        return messages.to_vec();
    }
    // Tier 1/2/hard-cap first (budget here is the message budget, so the
    // percentage thresholds inside prepare apply against it directly).
    let mut shrunk = prepare_messages_for_llm(messages, budget_tokens).messages;
    if estimate_tokens(&shrunk) <= budget_tokens {
        return shrunk;
    }
    // Excerpt every oversized tool result, preserved groups included.
    for msg in shrunk.iter_mut() {
        if msg.role == "tool" {
            excerpt_message_content(msg, 1_000);
        }
    }
    if estimate_tokens(&shrunk) <= budget_tokens {
        return shrunk;
    }
    // Excerpt the largest messages first, sparing system + last user
    // until nothing else can shrink.
    let last_user = shrunk.iter().rposition(|m| m.role == "user");
    for spare_protected in [true, false] {
        loop {
            if estimate_tokens(&shrunk) <= budget_tokens {
                return shrunk;
            }
            let candidate = shrunk
                .iter()
                .enumerate()
                .filter(|(idx, msg)| {
                    let protected = msg.role == "system" || Some(*idx) == last_user;
                    !(spare_protected && protected)
                        && msg
                            .content
                            .as_ref()
                            .is_some_and(|c| c.as_text().chars().count() > 240)
                })
                .max_by_key(|(_, msg)| {
                    msg.content
                        .as_ref()
                        .map(|c| c.as_text().chars().count())
                        .unwrap_or(0)
                })
                .map(|(idx, _)| idx);
            let Some(idx) = candidate else { break };
            let current = shrunk[idx]
                .content
                .as_ref()
                .map(|c| c.as_text().chars().count())
                .unwrap_or(0);
            excerpt_message_content(&mut shrunk[idx], (current / 2).max(240));
        }
    }
    shrunk
}

/// Replace a message's text with a head+tail excerpt of about
/// `max_chars` characters, marked as truncated. No-op when already short.
/// Image parts are dropped by the excerpt (the retry is text-only); the
/// caller only reaches this after the provider rejected the full prompt.
fn excerpt_message_content(msg: &mut ChatMessage, max_chars: usize) {
    let Some(content) = msg.content.as_ref() else {
        return;
    };
    let text = content.as_text();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return;
    }
    let marker = "\n★ truncated to fit context window ★\n";
    let keep = max_chars.saturating_sub(marker.chars().count()).max(80);
    let head = keep / 2;
    let tail = keep - head;
    let excerpt: String = chars[..head]
        .iter()
        .chain(marker.chars().collect::<Vec<_>>().iter())
        .chain(chars[chars.len() - tail..].iter())
        .collect();
    msg.content = Some(MessageContent::Text(excerpt));
}

fn token_threshold(context_window: usize, pct: f64) -> usize {
    (context_window as f64 * pct) as usize
}

/// Deterministic facts from a text blob: dates, times, issue/PR refs,
/// UUIDs, commit-ish hex, and numbers carrying a unit/currency. Copied
/// verbatim by regex — a model never retypes a number into the ledger,
/// so dates and amounts cannot drift (the morning-report date-gate and
/// headline-number lessons). Order-preserving, deduplicated, capped.
pub fn extract_facts(text: &str, cap: usize) -> Vec<String> {
    static FACT_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = FACT_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?x)
              \b\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2})?)?\b
            | \b\d{1,2}:\d{2}(?::\d{2})?\b
            | \#[0-9]{1,6}\b
            | \b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b
            | \b[0-9a-f]{7,40}\b
            | (?:HK\$|US\$|TWD|\$|€|£)\s?[0-9]{1,3}(?:,[0-9]{3})*(?:\.[0-9]+)?|(?:HK\$|US\$|TWD|\$|€|£)\s?[0-9]+(?:\.[0-9]+)?
            | \b[0-9]{1,3}(?:,[0-9]{3})*(?:\.[0-9]+)?%|\b[0-9]+(?:\.[0-9]+)?%
            | \b[0-9]{1,3}(?:,[0-9]{3})*(?:\.[0-9]+)?\s(?:GB|MB|KB|tokens?|chars?|bytes?|iterations?|steps?|days?|hours?|minutes?|seconds?|stars?)\b
            ",
        )
        .expect("fact regex")
    });
    let mut out: Vec<String> = Vec::new();
    for m in re.find_iter(text) {
        let fact = m.as_str().trim().to_string();
        // Bare short hex is too noisy (ordinary words); keep hex only
        // when it mixes digits and a-f letters like a real SHA prefix.
        if fact.len() >= 7
            && fact.chars().all(|c| c.is_ascii_hexdigit())
            && !(fact.chars().any(|c| c.is_ascii_digit())
                && fact.chars().any(|c| c.is_ascii_alphabetic()))
        {
            continue;
        }
        if !out.contains(&fact) {
            out.push(fact);
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// Durable artifacts named in a text blob: URLs, vault URIs, paths.
pub fn extract_artifacts(text: &str, cap: usize) -> Vec<String> {
    static ARTIFACT_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ARTIFACT_RE.get_or_init(|| {
        regex::Regex::new(
            r#"(vault://[^\s\]\)"']+|https?://[^\s\]\)"']+|~/[^\s\]\)"':]+|(?:/[\w.\-]+){2,}|[\w.\-]+/[\w.\-/]+\.[A-Za-z0-9]{1,8})"#,
        )
        .expect("artifact regex")
    });
    let mut out: Vec<String> = Vec::new();
    for m in re.find_iter(text) {
        let artifact = m
            .as_str()
            .trim_end_matches(['.', ',', ';', ':'])
            .to_string();
        if artifact.chars().count() > 200 {
            continue;
        }
        if !out.contains(&artifact) {
            out.push(artifact);
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

fn message_text(msg: &ChatMessage) -> String {
    msg.content
        .as_ref()
        .map(|c| c.as_text())
        .unwrap_or_default()
}

fn one_line_excerpt(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    excerpt_chars(flat.trim(), max)
}

/// Zero-LLM ledger of the range the hard cap is about to drop.
///
/// Extractive only: goal is the first dropped user ask, done is recent
/// assistant/tool activity, pending is the last dropped user ask plus
/// lines that name themselves pending, and facts/artifacts are regex
/// copies. Bounded (~2.4k chars) so the ledger itself cannot re-overflow
/// the prompt it rescues. This replaces the bare truncation marker —
/// the model must never be left saying it cannot see what was asked.
pub fn build_hard_cap_ledger(dropped: &[ChatMessage]) -> String {
    let corpus: String = dropped
        .iter()
        .map(|m| {
            let mut text = message_text(m);
            if let Some(calls) = &m.tool_calls {
                for call in calls {
                    text.push('\n');
                    text.push_str(&call.function.name);
                    text.push(' ');
                    text.push_str(&call.function.arguments);
                }
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n");

    let user_texts: Vec<String> = dropped
        .iter()
        .filter(|m| m.role == "user")
        .map(message_text)
        .filter(|t| !t.trim().is_empty())
        .collect();
    let goal = user_texts
        .first()
        .map(|t| one_line_excerpt(t, 240))
        .unwrap_or_else(|| "(no user ask in dropped range)".to_string());
    let last_ask = (user_texts.len() > 1)
        .then(|| user_texts.last().map(|t| one_line_excerpt(t, 240)))
        .flatten();

    let mut done: Vec<String> = Vec::new();
    for msg in dropped.iter().rev() {
        if done.len() >= 6 {
            break;
        }
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                if done.len() >= 6 {
                    break;
                }
                done.push(format!(
                    "tool {} {}",
                    call.function.name,
                    one_line_excerpt(&call.function.arguments, 100)
                ));
            }
        } else if msg.role == "assistant" {
            let text = message_text(msg);
            if !text.trim().is_empty() {
                done.push(one_line_excerpt(&text, 160));
            }
        }
    }
    done.reverse();

    let mut pending: Vec<String> = Vec::new();
    if let Some(ask) = last_ask {
        pending.push(format!("last dropped ask: {ask}"));
    }
    for line in corpus.lines() {
        if pending.len() >= 5 {
            break;
        }
        let lower = line.to_lowercase();
        if [
            "pending",
            "todo",
            "to-do",
            "blocked",
            "next step",
            "未完成",
            "待辦",
        ]
        .iter()
        .any(|k| lower.contains(k))
        {
            let excerpt = one_line_excerpt(line, 160);
            if !excerpt.is_empty() && !pending.contains(&excerpt) {
                pending.push(excerpt);
            }
        }
    }

    let facts = extract_facts(&corpus, 24);
    let artifacts = extract_artifacts(&corpus, 12);

    let mut ledger = format!(
        "{PROMPT_HARD_CAP_MARKER}\n\
         Ledger of the {} dropped messages (deterministic extract, facts copied verbatim):\n\
         Goal: {goal}",
        dropped.len()
    );
    if !done.is_empty() {
        ledger.push_str(&format!("\nDone (recent): {}", done.join(" | ")));
    }
    if !pending.is_empty() {
        ledger.push_str(&format!("\nPending: {}", pending.join(" | ")));
    }
    if !facts.is_empty() {
        ledger.push_str(&format!("\nFacts: {}", facts.join(", ")));
    }
    if !artifacts.is_empty() {
        ledger.push_str(&format!("\nArtifacts: {}", artifacts.join(", ")));
    }
    ledger.push_str(
        "\nContinue from this ledger plus the preserved tail; re-read an artifact instead of guessing dropped detail.",
    );
    // Hard bound: the rescue must not itself overflow the window.
    excerpt_chars(&ledger, 2_400)
}

/// Drop messages before the protected tail. The first message (system prompt)
/// is kept, and a deterministic ledger of the dropped range is inserted
/// when anything between it and the tail is removed — never a bare
/// truncation marker.
fn truncate_to_hard_cap(messages: &[ChatMessage], context_window: usize) -> Vec<ChatMessage> {
    let tail_start = protected_tail_start(messages, context_window).max(1);
    let mut hard_cap_messages: Vec<ChatMessage> =
        Vec::with_capacity(messages.len().saturating_sub(tail_start) + 2);
    if let Some(system) = messages.first() {
        hard_cap_messages.push(system.clone());
    }
    if tail_start < messages.len() {
        if tail_start > 1 {
            hard_cap_messages.push(ChatMessage {
                role: "system".to_string(),
                content: Some(MessageContent::Text(build_hard_cap_ledger(
                    &messages[1..tail_start],
                ))),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }
        hard_cap_messages.extend(messages.iter().skip(tail_start).cloned());
    }
    hard_cap_messages
}

/// Message-count floor for Tier 1/2 in [`prepare_messages_for_llm`].
///
/// Short transcripts skip Tier 1/2 masking/collapse, but not the
/// token-only emergency tool-result cap or the hard cap. The floor is
/// [`COMPACT_MIN_MESSAGE_COUNT`] below a 512_000-token window, then half
/// that base again for every further 512_000 tokens (15, then 22 at
/// 512_000, 30 at 1_024_000). Tier 3 does not consult this floor; it
/// triggers only on [`COMPACT_TRIGGER_PCT`].
fn compact_min_message_count(context_window: usize) -> usize {
    let base = COMPACT_MIN_MESSAGE_COUNT;
    let window_k = context_window / 512_000;
    base + (base / 2) * window_k
}

/// Summary prompt for Tier-3 handoff compaction (ADR-0064).
/// Same schema as the live `summarize_with_llm` instructions.
pub fn build_compact_summary_prompt() -> ChatMessage {
    ChatMessage {
        role: "system".to_string(),
        content: Some(MessageContent::Text(handoff_summary_instructions())),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

/// Build the compact boundary marker message (pre-compact stats).
pub fn build_compact_boundary_marker(original_count: usize, compacted_count: usize) -> ChatMessage {
    ChatMessage {
        role: "system".to_string(),
        content: Some(MessageContent::Text(format!(
            "★ COMPACT SUMMARY — previous {} messages → structured handoff ({} messages) ★",
            original_count, compacted_count,
        ))),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, ToolCall};

    #[test]
    fn estimate_prompt_bytes_counts_content_and_tool_arguments() {
        let messages = vec![
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Text("Hello".to_string())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "assistant".to_string(),
                content: Some(MessageContent::Text("Hi".to_string())),
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "test_tool".to_string(),
                        arguments: r#"{"arg":"value"}"#.to_string(),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("result".to_string())),
                tool_calls: None,
                tool_call_id: Some("call_1".to_string()),
                reasoning_content: None,
            },
        ];

        let total = estimate_prompt_bytes(&messages);
        assert_eq!(total, 5 + 2 + 15 + 6);
    }

    #[test]
    fn recovery_nudge_mentions_tool_result_when_previous_message_is_tool() {
        let messages = vec![
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Text("Hello".to_string())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("result".to_string())),
                tool_calls: None,
                tool_call_id: Some("call_1".to_string()),
                reasoning_content: None,
            },
        ];

        let nudge = recovery_nudge_for(&messages);
        assert_eq!(nudge.role, "system");
        assert!(nudge
            .content
            .as_ref()
            .unwrap()
            .as_text()
            .contains("tool result above"));
    }

    #[test]
    fn recovery_nudge_mentions_user_request_when_previous_message_is_user() {
        let messages = vec![ChatMessage {
            role: "user".to_string(),
            content: Some(MessageContent::Text("Hello".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }];

        let nudge = recovery_nudge_for(&messages);
        assert_eq!(nudge.role, "system");
        assert!(nudge
            .content
            .as_ref()
            .unwrap()
            .as_text()
            .contains("user's request above"));
    }

    #[test]
    fn prepare_messages_skips_compaction_for_short_prompts() {
        let messages: Vec<ChatMessage> = (0..5)
            .map(|i| ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Text(format!("message {}", i))),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            })
            .collect();

        let result = prepare_messages_for_llm(&messages, 512_000);
        assert!(!result.stats.compaction_applied);
        assert_eq!(result.messages.len(), messages.len());
    }

    #[test]
    fn observation_mask_keeps_recent_six_groups_verbatim() {
        // Latin payload is ~335 tokens; threshold is 0.70 * ctx.
        let ctx = 400;
        let mut messages = Vec::new();

        messages.push(ChatMessage {
            role: "system".to_string(),
            content: Some(MessageContent::Text("sys".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "user".to_string(),
            content: Some(MessageContent::Text("hello".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });

        let old_args = "x".repeat(500);
        messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "old_tool".to_string(),
                    arguments: old_args,
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("y".repeat(800))),
            tool_calls: None,
            tool_call_id: Some("call_1".to_string()),
            reasoning_content: None,
        });

        messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_2".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "recent_tool".to_string(),
                    arguments: "test".to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("recent result".to_string())),
            tool_calls: None,
            tool_call_id: Some("call_2".to_string()),
            reasoning_content: None,
        });

        messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_3".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "latest".to_string(),
                    arguments: "tiny".to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("latest result".to_string())),
            tool_calls: None,
            tool_call_id: Some("call_3".to_string()),
            reasoning_content: None,
        });

        let result = observation_mask(&messages, ctx);

        assert_eq!(result[0].role, "system");
        assert_eq!(result[1].role, "user");

        // Only 3 groups: all within the preserved recent-6 window, so
        // current-turn evidence stays verbatim (masking older groups is
        // covered by observation_mask_retains_evidence_stub_and_recent_groups).
        let old_content = result[3].content.as_ref().unwrap().as_text();
        assert_eq!(old_content, "y".repeat(800));

        let recent_content = result[5].content.as_ref().unwrap().as_text();
        assert_eq!(recent_content, "recent result");

        let latest_content = result[7].content.as_ref().unwrap().as_text();
        assert_eq!(latest_content, "latest result");

        assert_eq!(result.len(), messages.len());
    }

    #[test]
    fn collapse_context_removes_oldest_tool_groups_and_inserts_boundary_marker() {
        // Latin payload is ~1_300 tokens; threshold is 0.75 * ctx.
        let ctx = 1_000;
        let mut messages = Vec::new();

        messages.push(ChatMessage {
            role: "system".to_string(),
            content: Some(MessageContent::Text("sys".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "user".to_string(),
            content: Some(MessageContent::Text("user msg".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });

        for i in 0..4 {
            messages.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("c{}", i),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: format!("t{}", i),
                        arguments: "x".repeat(500),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            messages.push(ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("y".repeat(800))),
                tool_calls: None,
                tool_call_id: Some(format!("c{}", i)),
                reasoning_content: None,
            });
        }

        messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: Some(MessageContent::Text("done".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });

        let result = collapse_context(&messages, ctx);

        assert_eq!(result[0].role, "system");
        assert_eq!(result[1].role, "user");

        let collapse_idx = result.iter().position(|m| {
            m.role == "system" && m.content.as_ref().unwrap().as_text().contains("collapsed")
        });
        assert!(
            collapse_idx.is_some(),
            "should have collapse boundary marker"
        );

        let preserved_start = collapse_idx.unwrap() + 1;
        assert!(
            preserved_start < result.len(),
            "should have messages after boundary"
        );
    }

    #[test]
    #[allow(clippy::vec_init_then_push)]
    fn find_tool_groups_detects_consecutive_tool_calls() {
        let mut messages = Vec::new();
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: Some(MessageContent::Text("sys".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        // Group 1
        messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "c1".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "t1".to_string(),
                    arguments: "{}".to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("r1".to_string())),
            tool_calls: None,
            tool_call_id: Some("c1".to_string()),
            reasoning_content: None,
        });
        // Group 2
        messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "c2".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "t2".to_string(),
                    arguments: "{}".to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("r2".to_string())),
            tool_calls: None,
            tool_call_id: Some("c2".to_string()),
            reasoning_content: None,
        });

        let groups = find_tool_groups(&messages);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].assistant_idx, 1);
        assert_eq!(groups[0].tool_result_indices, vec![2]);
        assert_eq!(groups[1].assistant_idx, 3);
        assert_eq!(groups[1].tool_result_indices, vec![4]);
    }

    #[test]
    fn prepare_messages_applies_tier2_when_tier1_not_enough() {
        // ~24_000 tokens before Tier 1, ~12_000 after masking, ~6_000 after
        // collapse. Window keeps Tier 2 above the 0.75 line and the result
        // under the 0.90 hard cap.
        let ctx = 10_000;
        let mut messages = Vec::new();
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: Some(MessageContent::Text("sys".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        messages.push(ChatMessage {
            role: "user".to_string(),
            content: Some(MessageContent::Text("do things".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        for i in 0..6 {
            messages.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("c{}", i),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "tool".to_string(),
                        arguments: "x".repeat(8000),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            messages.push(ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("y".repeat(8000))),
                tool_calls: None,
                tool_call_id: Some(format!("c{}", i)),
                reasoning_content: None,
            });
        }
        for i in 6..8 {
            messages.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("c{}", i),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "tool".to_string(),
                        arguments: "short".to_string(),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            messages.push(ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("preserved".to_string())),
                tool_calls: None,
                tool_call_id: Some(format!("c{}", i)),
                reasoning_content: None,
            });
        }

        let result = prepare_messages_for_llm(&messages, ctx);
        assert!(result.stats.compaction_applied);
        assert!(result.messages.len() < messages.len());
        let has_boundary = result.messages.iter().any(|m| {
            m.role == "system" && m.content.as_ref().unwrap().as_text().contains("collapsed")
        });
        assert!(has_boundary);
    }

    #[test]
    fn hard_cap_fallback_drops_oldest_only_keeps_latest_user_intent() {
        let mut msgs = vec![chat_msg("system", "sys")];
        msgs.push(chat_msg("user", "request 0"));
        // 7 tool groups (16 msgs + sys + last user = 17 > compact_min_message_count(15)).
        // Preserved tool groups alone exceed PROMPT_HARD_CAP_PCT * window, so
        // the obs/coll tiers cannot reduce below the cap → the hard-cap branch fires.
        for i in 0..7 {
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("c{i}"),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "tool".to_string(),
                        arguments: "x".repeat(60_000),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            msgs.push(ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("y".repeat(60_000))),
                tool_calls: None,
                tool_call_id: Some(format!("c{i}")),
                reasoning_content: None,
            });
        }
        msgs.push(chat_msg("user", "request last"));
        let prepared = prepare_messages_for_llm(&msgs, 1_000);
        assert!(
            prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .map(|c| c.as_text() == "request last")
                .unwrap_or(false)),
            "last user turn survives the hard cap"
        );
        assert!(
            !prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .map(|c| c.as_text() == "request 0")
                .unwrap_or(false)),
            "oldest traffic dropped"
        );
        assert!(
            prepared
                .messages
                .iter()
                .any(|m| m.content.as_ref().is_some_and(|c| {
                    let t = c.as_text();
                    t.starts_with(PROMPT_HARD_CAP_MARKER) && t.contains("Ledger of the")
                })),
            "hard-cap ledger names the truncation and replaces dropped range"
        );
    }

    #[test]
    fn compact_summary_prompt_requests_seven_section_handoff() {
        let msg = build_compact_summary_prompt();
        let text = msg.content.as_ref().unwrap().as_text();
        for heading in [
            "## Goal",
            "## Constraints & Preferences",
            "## Progress",
            "## Key Decisions",
            "## Relevant Files",
            "## Next Steps",
            "## Critical Context",
        ] {
            assert!(text.contains(heading), "missing {heading}");
        }
        assert!(text.contains("### Done"));
        assert!(text.contains("### In Progress"));
        assert!(text.contains("### Blocked"));
        assert!(text.contains("MUST PRESERVE"));
        assert!(text.contains("in place"));
        assert!(text.contains("1500"));
        assert!(text.contains("3000"));
        assert!(
            !text.contains("## STATE"),
            "YAML STATE schema is retired: {text}"
        );
        assert!(
            !text.contains("at most 300 words"),
            "blind 300-word extend is retired"
        );
    }

    #[test]
    fn recovery_nudge_points_at_structured_handoff_not_state_block() {
        let messages = vec![ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("result".to_string())),
            tool_calls: None,
            tool_call_id: Some("call_1".to_string()),
            reasoning_content: None,
        }];
        let text = recovery_nudge_for(&messages)
            .content
            .as_ref()
            .unwrap()
            .as_text();
        assert!(text.contains("tool result above"));
        assert!(text.contains("Constraints & Preferences"));
        assert!(!text.contains("## STATE"), "STATE hint is retired: {text}");
    }

    #[test]
    fn compact_boundary_marker_names_structured_handoff() {
        let msg = build_compact_boundary_marker(10, 1);
        let text = msg.content.as_ref().unwrap().as_text();
        assert!(text.contains("structured handoff"), "{text}");
        assert!(!text.contains("YAML"), "{text}");
    }

    fn chat_msg(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::Text(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn tool_call_msg(id: &str, name: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: id.to_string(),
                call_type: "function".to_string(),
                function: crate::llm::FunctionCall {
                    name: name.to_string(),
                    arguments: "{}".to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn tool_result_msg(id: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("result payload".to_string())),
            tool_calls: None,
            tool_call_id: Some(id.to_string()),
            reasoning_content: None,
        }
    }

    #[test]
    fn protected_tail_start_keeps_last_two_user_turns() {
        let mut msgs = vec![chat_msg("system", "sys")];
        for i in 0..10 {
            msgs.push(chat_msg("user", &format!("turn {i}")));
            msgs.push(chat_msg("assistant", &format!("reply {i}")));
        }
        let start = protected_tail_start(&msgs, 1_000_000);
        let tail: Vec<&str> = msgs[start..].iter().map(|m| m.role.as_str()).collect();
        assert!(tail.contains(&"user"), "tail keeps user turns");
        assert_eq!(
            msgs[start..].iter().filter(|m| m.role == "user").count(),
            2,
            "exactly the last two user turns survive"
        );
        assert!(
            msgs[start..].iter().any(|m| {
                m.content
                    .as_ref()
                    .map(|c| c.as_text() == "turn 8")
                    .unwrap_or(false)
            }),
            "second-to-last user turn verbatim"
        );
        assert!(
            msgs[start..].iter().any(|m| {
                m.content
                    .as_ref()
                    .map(|c| c.as_text() == "turn 9")
                    .unwrap_or(false)
            }),
            "last user turn verbatim"
        );
    }

    #[test]
    fn protected_tail_start_keeps_user_when_tools_follow_last_user() {
        // Mid-turn shape: tools after the current ask must stay in the
        // protected active exchange — start must not advance past last_user.
        let mut msgs = vec![
            chat_msg("system", "sys"),
            chat_msg("user", "prior ask"),
            chat_msg("assistant", "prior reply"),
            chat_msg("user", "request last"),
        ];
        for i in 0..4 {
            msgs.push(tool_call_msg(&format!("mid_{i}"), "lookup"));
            msgs.push(tool_result_msg(&format!("mid_{i}")));
        }
        let last_user = msgs
            .iter()
            .rposition(|m| m.role == "user")
            .expect("last user");
        let start = protected_tail_start(&msgs, 1_000_000);
        assert!(
            start <= last_user,
            "protected_tail must not advance past last user"
        );
        assert!(
            msgs[start..].iter().any(|m| {
                m.content
                    .as_ref()
                    .map(|c| c.as_text() == "request last")
                    .unwrap_or(false)
            }),
            "current ask must remain in the protected tail"
        );
    }

    #[test]
    fn hard_cap_keeps_current_ask_when_huge_tools_follow_last_user() {
        // Mid-turn hard-cap shape: last user *before* huge trailing tool
        // groups (the existing hard-cap test places the user after them).
        let mut msgs = vec![chat_msg("system", "sys")];
        msgs.push(chat_msg("user", "request 0"));
        msgs.push(chat_msg("assistant", "reply 0"));
        msgs.push(chat_msg("user", "request last"));
        // Enough oversized groups that T1/T2 cannot shrink under the token hard cap.
        for i in 0..7 {
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("mid{i}"),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "tool".to_string(),
                        arguments: "x".repeat(60_000),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            msgs.push(ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("y".repeat(60_000))),
                tool_calls: None,
                tool_call_id: Some(format!("mid{i}")),
                reasoning_content: None,
            });
        }
        let prepared = prepare_messages_for_llm(&msgs, 1_000);
        assert!(
            prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .map(|c| c.as_text() == "request last")
                .unwrap_or(false)),
            "current ask must survive hard-cap with tools-after-last-user"
        );
        assert!(
            !prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .map(|c| c.as_text() == "request 0")
                .unwrap_or(false)),
            "oldest traffic still dropped"
        );
        assert!(
            prepared
                .messages
                .iter()
                .any(|m| m.content.as_ref().is_some_and(|c| {
                    let t = c.as_text();
                    t.starts_with(PROMPT_HARD_CAP_MARKER) && t.contains("Ledger of the")
                })),
            "hard-cap ledger names the truncation and replaces dropped range"
        );
    }

    #[test]
    fn protected_tail_start_never_splits_tool_pair() {
        // user, call, result, user — boundary must not land between call and result.
        let msgs = vec![
            chat_msg("system", "sys"),
            chat_msg("user", "old request"),
            tool_call_msg("call_a", "lookup_thing"),
            tool_result_msg("call_a"),
            chat_msg("assistant", "old answer"),
            chat_msg("user", "latest request"),
        ];
        let start = protected_tail_start(&msgs, 1_000_000);
        let tail = &msgs[start..];
        assert!(
            !(tail
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("call_a"))
                && !tail.iter().any(|m| {
                    m.has_tool_calls()
                        && m.tool_calls
                            .as_ref()
                            .is_some_and(|calls| calls.iter().any(|c| c.id == "call_a"))
                })),
            "orphaned tool result in tail"
        );
        assert!(
            !(tail.iter().any(|m| {
                m.has_tool_calls()
                    && m.tool_calls
                        .as_ref()
                        .is_some_and(|calls| calls.iter().any(|c| c.id == "call_a"))
            }) && !tail
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("call_a"))),
            "orphaned tool call in tail"
        );
    }

    #[test]
    fn protected_tail_start_caps_at_20_percent() {
        let mut msgs = vec![chat_msg("system", "sys")];
        for i in 0..8 {
            msgs.push(chat_msg("user", &format!("request {i}")));
            msgs.push(chat_msg("assistant", &"reply ".repeat(500)));
        }
        // window sized so the full tail (~4K chars) exceeds 20% of window tokens
        let window = estimate_tokens(&msgs) * 5 / 2; // tail cap = window/5 < tail tokens
        let start = protected_tail_start(&msgs, window);
        let tail_tokens = estimate_tokens(&msgs[start..]);
        assert!(
            tail_tokens <= window / 5 + estimate_tokens(&msgs[msgs.len() - 2..]),
            "tail must be capped near 20% (plus the mandatory last turn): {tail_tokens} > {}",
            window / 5
        );
        // last user turn always survives the cap
        assert!(
            msgs[start..].iter().any(|m| {
                m.content
                    .as_ref()
                    .map(|c| c.as_text().starts_with("request 7"))
                    .unwrap_or(false)
            }),
            "last user turn must never be dropped by the cap"
        );
    }

    #[test]
    fn protected_tail_start_returns_zero_without_user_messages() {
        let msgs = vec![
            chat_msg("system", "sys"),
            chat_msg("assistant", "a"),
            chat_msg("tool", "t"),
        ];
        assert_eq!(protected_tail_start(&msgs, 1_000_000), 0);
    }

    #[test]
    fn estimate_tokens_counts_cjk_and_latin() {
        use crate::llm::{ChatMessage, MessageContent};

        fn msg(text: &str) -> ChatMessage {
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Text(text.to_string())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }
        }

        // Conservative weights + 6-token message overhead + role:
        // "abcd" = 6 + 4*0.3 (role) + 4*0.3 = 8.4 → 9.
        assert_eq!(estimate_tokens(&[msg("abcd")]), 9);
        // CJK at 1.15/char: 6 + 1.2 + 4*1.15 = 11.8 → 12.
        assert_eq!(estimate_tokens(&[msg("中文测试")]), 12);
        // Mixed: 6 + 1.2 + 5*0.3 + 2*1.15 = 11.0 → 11.
        assert_eq!(estimate_tokens(&[msg("hello中文")]), 11);

        // Tool-call name + arguments + framing all count.
        let with_tool = vec![ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: "c1".to_string(),
                call_type: "function".to_string(),
                function: crate::llm::FunctionCall {
                    name: "search".to_string(),
                    arguments: r#"{"q":"abcd"}"#.to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        }];
        // 6 overhead + 9*0.3 role + 6 framing + 2*0.3 id + 6*0.3 name
        // + (7 punct*0.65 + 5 alnum*0.3) args = 23.05 → 24.
        assert_eq!(estimate_tokens(&with_tool), 24);
    }

    #[test]
    fn estimate_tokens_structured_content_is_denser_than_prose() {
        // Same character count: JSON/tool-result-shaped text must estimate
        // materially higher than prose — the old chars/4 rule treated them
        // alike and understated a real prompt by ~30%.
        let prose = vec![chat_msg("tool", &"the quick brown fox jumps ".repeat(400))];
        let json = vec![chat_msg(
            "tool",
            &r#"{"id":12345,"url":"https://arxiv.org/abs/2512.12345","score":0.987},"#.repeat(140),
        )];
        let prose_chars = prose[0].content.as_ref().unwrap().as_text().chars().count();
        let json_chars = json[0].content.as_ref().unwrap().as_text().chars().count();
        assert!(json_chars <= prose_chars, "fixture: json not longer");
        assert!(
            estimate_tokens(&json) > estimate_tokens(&prose),
            "structured {} must exceed prose {}",
            estimate_tokens(&json),
            estimate_tokens(&prose)
        );
        // And prose itself estimates above the old chars/4 rule.
        assert!(estimate_tokens(&prose) > prose_chars / 4);
    }

    #[test]
    fn cap_tool_result_text_keeps_small_output_verbatim() {
        let text = "small result\nwith lines";
        assert_eq!(cap_tool_result_text(text), text);
    }

    #[test]
    fn cap_tool_result_text_marks_oversized_output_and_keeps_head_tail() {
        let text = format!("HEAD{}TAIL", "文".repeat(MAX_TOOL_RESULT_CHARS));
        let capped = cap_tool_result_text(&text);
        assert!(capped.starts_with("HEAD"), "head evidence survives");
        assert!(capped.ends_with("TAIL"), "tail evidence survives");
        assert!(
            capped.contains("[tool result truncated by RustFox:"),
            "truncation must be explicit: {}",
            &capped[..200]
        );
        assert!(capped.contains("omitted"), "marker names omitted size");
        assert!(
            capped.chars().count() < text.chars().count(),
            "capped output must shrink"
        );
    }

    #[test]
    fn short_transcript_high_tokens_emergency_caps_recent_tool_result() {
        // 2026-12-23 shape: few messages, one huge recent tool result.
        // The message-count floor must not leave it uncompacted.
        let window = 49_152usize;
        let msgs = vec![
            chat_msg("system", &"s".repeat(30_000)),
            chat_msg("user", "run the pipeline"),
            tool_call_msg("call_big", "execute_command"),
            chat_msg("tool", &format!("HEAD{}TAIL", "x".repeat(80_000))),
        ];
        assert!(msgs.len() <= compact_min_message_count(window));
        assert!(estimate_tokens(&msgs) > token_threshold(window, COMPACT_TRIGGER_PCT));
        let prepared = prepare_messages_for_llm(&msgs, window);
        assert!(prepared.stats.compaction_applied);
        assert!(estimate_tokens(&prepared.messages) < estimate_tokens(&msgs));
        let tool = prepared
            .messages
            .iter()
            .find(|m| m.role == "tool")
            .expect("tool result retained");
        let text = tool.content.as_ref().unwrap().as_text();
        assert!(text.contains("[tool result truncated by RustFox:"));
        assert!(text.starts_with("HEAD") && text.ends_with("TAIL"));
        assert!(
            prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text() == "run the pipeline")),
            "current ask survives emergency cap"
        );
    }

    #[test]
    fn short_normal_transcript_does_not_compact() {
        let msgs = vec![
            chat_msg("system", "sys"),
            chat_msg("user", "hello"),
            chat_msg("assistant", "hi"),
            chat_msg("tool", "small result"),
        ];
        let prepared = prepare_messages_for_llm(&msgs, 49_152);
        assert!(!prepared.stats.compaction_applied);
        assert_eq!(prepared.messages.len(), msgs.len());
        assert_eq!(
            prepared.messages[3].content.as_ref().unwrap().as_text(),
            "small result"
        );
    }

    #[test]
    fn short_transcript_over_hard_cap_still_compacts() {
        // Regression: a few huge tool results overflowed a 49,152 window
        // uncompacted because Tier 1/2 required >15 messages. The hard
        // cap must fire regardless of message count.
        let window = 49_152usize;
        let message_budget = window - 9_830 - 4_096; // schemas + output reserve
        let msgs = vec![
            chat_msg("system", "sys"),
            chat_msg("user", "summarize the papers"),
            chat_msg("assistant", "working"),
            chat_msg("tool", &"x".repeat(160_000)),
            chat_msg("user", "and then?"),
        ];
        assert!(msgs.len() <= compact_min_message_count(message_budget));
        let prepared = prepare_messages_for_llm(&msgs, message_budget);
        assert!(
            prepared.stats.compaction_applied,
            "hard cap must compact short transcripts"
        );
        assert!(
            estimate_tokens(&prepared.messages) < estimate_tokens(&msgs),
            "prepared prompt must shrink"
        );
        assert!(
            prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text() == "and then?")),
            "last user turn survives"
        );
    }

    #[test]
    fn shrink_messages_to_budget_excerpts_huge_recent_tool_result() {
        // The protected/preserved tail keeps recent tool results verbatim
        // in the normal tiers; the overflow shrink must excerpt them.
        let msgs = vec![
            chat_msg("system", "sys"),
            chat_msg("user", "summarize the papers"),
            chat_msg("tool", &"y".repeat(120_000)),
            chat_msg("user", "and then?"),
        ];
        let shrunk = shrink_messages_to_budget(&msgs, 8_000);
        assert!(
            estimate_tokens(&shrunk) <= 8_000,
            "shrunk estimate {} must fit budget",
            estimate_tokens(&shrunk)
        );
        assert!(
            shrunk.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text() == "and then?")),
            "last user turn survives verbatim"
        );
    }

    #[test]
    fn regression_36225_estimate_now_triggers_compaction() {
        // 2026-12-21: 144,900 latin chars estimated 36,225 tokens under
        // chars/4 — under the old 85% Tier-3 trigger (41,779) for a
        // 49,152 window, so nothing compacted and the real prompt
        // overflowed. The conservative estimate must clear the new
        // trigger and the effective message budget.
        let msgs = vec![
            chat_msg("system", "sys"),
            chat_msg("user", "summarize the papers"),
            chat_msg("tool", &"a".repeat(144_900)),
            chat_msg("user", "and then?"),
        ];
        let est = estimate_tokens(&msgs);
        assert!(est > 36_225, "estimate {est} must exceed the old 36,225");
        let trigger = (49_152f64 * COMPACT_TRIGGER_PCT) as usize;
        assert!(est > trigger, "estimate {est} must clear trigger {trigger}");
    }

    /// CJK is ~3 UTF-8 bytes per token. A prompt whose bytes exceed
    /// `context_window * OBSERVATION_MASK_PCT` but whose `estimate_tokens`
    /// does not must not enter Tier 1/2 or the hard cap.
    #[test]
    fn cjk_bytes_over_token_threshold_does_not_false_trigger() {
        let window = 10_000usize;
        let obs = (window as f64 * OBSERVATION_MASK_PCT) as usize;
        // 24 × 150 CJK ≈ 4_313 estimated tokens and 10_800 bytes.
        let text = "文".repeat(150);
        let messages: Vec<ChatMessage> = (0..24).map(|_| chat_msg("user", &text)).collect();
        let tokens = estimate_tokens(&messages);
        let bytes = estimate_prompt_bytes(&messages);
        assert!(
            bytes > obs,
            "fixture bytes must clear the old byte-vs-token comparison: bytes={bytes} obs={obs}"
        );
        assert!(
            tokens <= obs,
            "fixture tokens must sit under the Tier 1 budget: tokens={tokens} obs={obs}"
        );
        assert!(messages.len() > compact_min_message_count(window));
        // Retired absolute cap was 100_000 bytes. Stay under it so a pass
        // here is about the unit mismatch, not that cap.
        assert!(bytes < 100_000, "bytes={bytes}");

        let prepared = prepare_messages_for_llm(&messages, window);
        assert!(
            !prepared.stats.compaction_applied,
            "CJK under the token budget must not compact (tokens={tokens} bytes={bytes} window={window})"
        );
        assert_eq!(prepared.messages.len(), messages.len());
        assert!(
            prepared.messages.iter().all(|m| {
                m.content
                    .as_ref()
                    .is_none_or(|c| !c.as_text().contains("earlier conversation"))
            }),
            "no drop/collapse marker"
        );
    }

    /// Same false-trigger, with latin and CJK in one prompt.
    #[test]
    fn mixed_latin_and_cjk_under_token_budget_does_not_false_trigger() {
        let window = 10_000usize;
        let obs = (window as f64 * OBSERVATION_MASK_PCT) as usize;
        // Per message: 400 latin + 100 CJK, conservative estimate 243 tokens.
        let text = format!("{}{}", "a".repeat(400), "文".repeat(100));
        let messages: Vec<ChatMessage> = (0..24).map(|_| chat_msg("user", &text)).collect();
        let tokens = estimate_tokens(&messages);
        let bytes = estimate_prompt_bytes(&messages);
        assert_eq!(
            estimate_tokens(&messages[..1]),
            243,
            "conservative latin + cjk + overhead"
        );
        assert!(
            bytes > obs,
            "mixed bytes must clear the old comparison: bytes={bytes} obs={obs}"
        );
        assert!(
            tokens <= obs,
            "mixed tokens must sit under the Tier 1 budget: tokens={tokens} obs={obs}"
        );
        assert!(messages.len() > compact_min_message_count(window));

        let prepared = prepare_messages_for_llm(&messages, window);
        assert!(
            !prepared.stats.compaction_applied,
            "latin+CJK under the token budget must not compact (tokens={tokens} bytes={bytes})"
        );
        assert_eq!(prepared.messages.len(), messages.len());
        assert!(prepared.messages.iter().all(|m| {
            m.content.as_ref().is_some_and(|c| {
                !c.as_text().contains("memory compaction failed")
                    && !c.as_text().contains("hard-cap truncation")
            })
        }));
    }

    /// Tokens over 90% of the window must hard-cap even when UTF-8 bytes stay
    /// under the retired 100_000 cap. Oldest traffic drops; the last user
    /// turn stays; the marker names the cap, not a failed summary.
    #[test]
    fn scaled_hard_cap_keeps_last_user_and_uses_truncation_marker() {
        let window = 10_000usize;
        let hard_cap_tokens = (window as f64 * 0.90) as usize;
        let mut msgs = vec![chat_msg("system", "sys")];
        msgs.push(chat_msg("user", "request 0"));
        for i in 0..6 {
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("s{i}"),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "tool".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            msgs.push(ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("ok".to_string())),
                tool_calls: None,
                tool_call_id: Some(format!("s{i}")),
                reasoning_content: None,
            });
        }
        msgs.push(chat_msg("user", "request last"));
        // Preserved tool groups (last two) hold the token mass so Tier 1/2
        // cannot shrink the prompt under the scaled cap. 80_000 latin bytes
        // is under the retired 100_000 byte cap and is 20_000 tokens.
        for i in 0..2 {
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("h{i}"),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "tool".to_string(),
                        arguments: "x".repeat(20_000),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            msgs.push(ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("y".repeat(20_000))),
                tool_calls: None,
                tool_call_id: Some(format!("h{i}")),
                reasoning_content: None,
            });
        }

        let tokens = estimate_tokens(&msgs);
        let bytes = estimate_prompt_bytes(&msgs);
        assert!(
            tokens > hard_cap_tokens,
            "fixture must exceed 90% of the window: tokens={tokens} cap={hard_cap_tokens}"
        );
        assert!(
            bytes < 100_000,
            "fixture must stay under the retired byte cap so only the scaled cap fires: bytes={bytes}"
        );
        assert!(msgs.len() > compact_min_message_count(window));

        let prepared = prepare_messages_for_llm(&msgs, window);
        assert!(
            prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text() == "request last")),
            "last user turn survives the hard cap"
        );
        assert!(
            !prepared.messages.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text() == "request 0")),
            "oldest user turn is dropped"
        );
        let marker = "★ earlier conversation dropped — prompt hard-cap truncation ★";
        assert!(
            prepared.messages.iter().any(|m| {
                m.role == "system"
                    && m.content
                        .as_ref()
                        .is_some_and(|c| c.as_text().starts_with(marker))
            }),
            "hard-cap marker must name the truncation, got: {:?}",
            prepared
                .messages
                .iter()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_ref().map(|c| c.as_text()).unwrap_or_default())
                .collect::<Vec<_>>()
        );
        assert!(
            prepared.messages.iter().all(|m| m
                .content
                .as_ref()
                .is_none_or(|c| !c.as_text().contains("memory compaction failed"))),
            "hard-cap must not claim memory compaction failed"
        );
    }

    #[test]
    fn hard_cap_pct_is_at_least_90_and_above_collapse() {
        assert!(
            PROMPT_HARD_CAP_PCT >= 0.90,
            "hard cap must be at least 90% of the window"
        );
        assert!(
            PROMPT_HARD_CAP_PCT > COLLAPSE_PCT,
            "hard cap must sit above Tier 2"
        );
        assert_eq!(
            PROMPT_HARD_CAP_MARKER,
            "★ earlier conversation dropped — prompt hard-cap truncation ★"
        );
        assert!(!PROMPT_HARD_CAP_MARKER.contains("memory compaction failed"));
        assert!(!PROMPT_HARD_CAP_MARKER.contains("deferring"));
    }

    #[test]
    fn compressed_message_to_marker_formats() {
        let tool = CompressedMessage {
            role: "tool".to_string(),
            original_type: "tool_result".to_string(),
            summary: "wrote config file".to_string(),
            key_data: Some(serde_json::json!({"name": "write_file", "bytes": 42})),
        };
        let tool_marker = tool.to_marker();
        assert!(
            tool_marker.starts_with("[Tool: write_file]"),
            "{}",
            tool_marker
        );
        assert!(tool_marker.contains("| status: ok"), "{}", tool_marker);
        assert!(tool_marker.contains("\"bytes\":42"), "{}", tool_marker);

        let err_tool = CompressedMessage {
            role: "tool".to_string(),
            original_type: "tool_result".to_string(),
            summary: "Error: permission denied".to_string(),
            key_data: None,
        };
        assert!(
            err_tool.to_marker().contains("| status: error"),
            "{}",
            err_tool.to_marker()
        );

        let user = CompressedMessage {
            role: "user".to_string(),
            original_type: "user".to_string(),
            summary: "fix the bug".to_string(),
            key_data: None,
        };
        assert_eq!(user.to_marker(), "[User] TOPIC: fix the bug");

        let assistant = CompressedMessage {
            role: "assistant".to_string(),
            original_type: "assistant".to_string(),
            summary: "decided to use tokio".to_string(),
            key_data: None,
        };
        assert_eq!(
            assistant.to_marker(),
            "[Assistant] ACTION: decided to use tokio"
        );

        let system = CompressedMessage {
            role: "system".to_string(),
            original_type: "system".to_string(),
            summary: "sandbox dir set".to_string(),
            key_data: None,
        };
        assert_eq!(system.to_marker(), "[System] EVENT: sandbox dir set");
    }
    #[test]
    fn observation_mask_retains_evidence_stub_and_recent_groups() {
        let mut messages = vec![
            ChatMessage {
                role: "system".into(),
                content: Some(MessageContent::Text("sys".into())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "user".into(),
                content: Some(MessageContent::Text("check schedule jobs".into())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
        ];
        for i in 0..8 {
            messages.push(ChatMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: format!("c{i}"),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: "execute_command".into(),
                        arguments: format!("sqlite3 rustfox.db cron_runs {i}"),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            });
            let result = if i == 0 {
                format!(
                    "cron_runs: all overnight jobs failed ollama prompt longer than context {}",
                    "x".repeat(2000)
                )
            } else {
                format!("result {i} {}", "y".repeat(2000))
            };
            messages.push(ChatMessage {
                role: "tool".into(),
                content: Some(MessageContent::Text(result)),
                tool_calls: None,
                tool_call_id: Some(format!("c{i}")),
                reasoning_content: None,
            });
        }
        let result = observation_mask(&messages, 4_000);
        let stub = result[3].content.as_ref().unwrap().as_text();
        assert!(stub.contains("tool=execute_command"), "{stub}");
        assert!(stub.contains("cron_runs"), "{stub}");
        assert!(stub.contains("ollama prompt longer than context"), "{stub}");
        // Most recent group stays verbatim.
        let last = result.last().unwrap().content.as_ref().unwrap().as_text();
        assert!(last.starts_with("result 7"), "{last:.80}");
    }

    fn plain(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: Some(MessageContent::Text(text.into())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    #[test]
    fn masked_stub_carries_size_and_pointer() {
        let call = ChatMessage {
            role: "assistant".into(),
            content: Some(MessageContent::Text("checking the vault".into())),
            tool_calls: Some(vec![ToolCall {
                id: "c0".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: "{\"path\":\"~/vault/note.md\"}".into(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: Some("reasoning stays".into()),
        };
        let tool = ChatMessage {
            role: "tool".into(),
            content: Some(MessageContent::Text(
                "saved to vault://newspaper/2026-12-25/pending.md with 297 chars".into(),
            )),
            tool_calls: None,
            tool_call_id: Some("c0".into()),
            reasoning_content: None,
        };
        let stub = masked_tool_result_stub(&[call, tool.clone()], &tool);
        assert!(stub.contains("tool=read_file"), "{stub}");
        assert!(stub.contains("size="), "{stub}");
        assert!(stub.contains("chars/"), "{stub}");
        assert!(
            stub.contains("pointer=vault://newspaper/2026-12-25/pending.md"),
            "{stub}"
        );
    }

    #[test]
    fn hard_cap_ledger_preserves_goal_facts_and_artifacts_verbatim() {
        let dropped = vec![
            plain("user", "Publish issue #505 on 2026-12-26 at 13:00, budget HK$240"),
            plain("assistant", "Draft ready, pending your approval"),
            plain(
                "tool",
                "wrote ~/obsidian-vault/_pipeline/newspaper/2026-12-25/pending.md 297 chars, commit d54c867",
            ),
            plain("user", "also check https://example.com/report"),
        ];
        let ledger = build_hard_cap_ledger(&dropped);
        assert!(ledger.starts_with(PROMPT_HARD_CAP_MARKER), "{ledger}");
        assert!(ledger.contains("Goal: Publish issue #505"), "{ledger}");
        assert!(ledger.contains("2026-12-26"), "{ledger}");
        assert!(ledger.contains("13:00"), "{ledger}");
        assert!(ledger.contains("HK$240"), "{ledger}");
        assert!(ledger.contains("297 chars"), "{ledger}");
        assert!(ledger.contains("d54c867"), "{ledger}");
        assert!(
            ledger.contains("~/obsidian-vault/_pipeline/newspaper/2026-12-25/pending.md"),
            "{ledger}"
        );
        assert!(ledger.contains("https://example.com/report"), "{ledger}");
        assert!(ledger.contains("Pending:"), "{ledger}");
        assert!(ledger.chars().count() <= 2_401, "ledger bounded");
    }

    #[test]
    fn extract_facts_copies_numbers_without_inventing() {
        let facts = extract_facts(
            "on 2026-12-25 #505 cost HK$240, 49,152 tokens, word deadbeef",
            24,
        );
        assert!(facts.contains(&"2026-12-25".to_string()), "{facts:?}");
        assert!(facts.contains(&"#505".to_string()), "{facts:?}");
        assert!(facts.contains(&"HK$240".to_string()), "{facts:?}");
        assert!(facts.contains(&"49,152 tokens".to_string()), "{facts:?}");
        // Pure-letter hex-looking words are not commit facts.
        assert!(!facts.contains(&"deadbeef".to_string()), "{facts:?}");
    }

    #[test]
    fn telemetry_counts_prepare_and_peaks() {
        let before = prompt_budget_telemetry();
        let msgs = vec![plain("system", "sys"), plain("user", "hello")];
        let prepared = prepare_messages_for_llm(&msgs, 49_152);
        assert_eq!(prepared.stats.tier, "none");
        assert!(prepared.stats.original_tokens > 0);
        assert_eq!(prepared.stats.masked_tool_results, 0);
        assert!(!prepared.stats.hard_cap_applied);
        let after = prompt_budget_telemetry();
        assert!(after.prepare_calls > before.prepare_calls);
        assert!(after.peak_original_tokens >= prepared.stats.original_tokens);
    }
}
