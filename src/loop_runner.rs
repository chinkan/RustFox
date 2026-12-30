use anyhow::Result;
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::conversation::ConversationManager;
use crate::langsmith::LangSmithClient;
use crate::llm::{ChatMessage, LlmClient, MessageContent};
use crate::loop_detector::{delegation_dispatch_names, LoopDetector};
use crate::mcp::McpManager;
use crate::platform::sender::PlatformSender;
use crate::platform::tool_notifier::ToolEvent;
use crate::tool_registry::{ToolContext, ToolRegistry};

/// Await `fut`, but return `Err(())` immediately when `cancel` fires.
/// Leaves the tool future dropped (dangling tool call stays in the transcript
/// for ADR-0039 checkpoint). Used so wall-clock timeout's ~2s wait can land
/// `LoopOutcome::Cancelled` even when stuck in a long tool (#250).
async fn await_tool_or_cancel<T>(
    cancel: Option<&CancellationToken>,
    fut: impl Future<Output = T>,
) -> Result<T, ()> {
    match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => Err(()),
                result = fut => Ok(result),
            }
        }
        None => Ok(fut.await),
    }
}

pub type ToolHandlerFn = Box<
    dyn Fn(
            &str,
            &Value,
            &str,
            &str,
        ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        + Send
        + Sync,
>;

/// ADR-0020 steer source: returns user messages that arrived mid-run, already
/// processed (attachments, `[Steer] ` prefix) and persisted. Empty = none.
pub type SteerFn<'a> =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Vec<ChatMessage>> + Send + 'a>> + Send + Sync + 'a>;

/// Scheduled runs only (ADR-0067). Awaited after each completed tool, before
/// the next tool starts. Not set for interactive turns.
pub type ToolCompletedHook = std::sync::Arc<
    dyn Fn(Vec<ChatMessage>, u32) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
>;

/// Per-run dispatch budget per subagent (#468). The loop detector only sees
/// consecutive repeats, so alternating agents (A, B, A, B…) evade it; this
/// counter is the hard bound. One counter per `AgenticLoop::run`, so a
/// nested subagent loop gets its own budget.
#[derive(Debug, Default)]
struct DispatchCap {
    cap: u32,
    counts: std::collections::HashMap<String, u32>,
}

impl DispatchCap {
    fn new(cap: u32) -> Self {
        Self {
            cap,
            counts: std::collections::HashMap::new(),
        }
    }

    /// Count one delegation call's children (each `spawn_agents` child
    /// counts separately) or reject the whole call when any child would
    /// exceed the cap. Rejection counts nothing, so the model can retry
    /// with a smaller batch or a different agent. Cap 0 disables.
    fn check_and_count(&mut self, names: &[String]) -> Result<(), String> {
        if self.cap == 0 || names.is_empty() {
            return Ok(());
        }
        let mut batch: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
        for name in names {
            *batch.entry(name.as_str()).or_default() += 1;
        }
        for (name, in_batch) in &batch {
            let already = self.counts.get(*name).copied().unwrap_or(0);
            if already + in_batch > self.cap {
                return Err(format!(
                    "Error: Subagent dispatch cap reached for '{name}' \
                     ({already}/{} dispatches this run, this call would add {in_batch}). \
                     Do not dispatch '{name}' again in this run. \
                     Report what you have, do the remaining work yourself, \
                     or use a different agent.",
                    self.cap
                ));
            }
        }
        for (name, in_batch) in batch {
            *self.counts.entry(name.to_string()).or_default() += in_batch;
        }
        Ok(())
    }
}

pub struct LoopConfig {
    pub max_iterations: u32,
    pub empty_response_retry_limit: u32,
    pub context_window: usize,
    pub loop_detection_enabled: bool,
    /// Exact-repetition threshold for [`crate::loop_detector::LoopDetector`] (default 3).
    pub loop_detection_threshold: usize,
    /// Per-run cap on dispatches to the same subagent (#468, default 3;
    /// 0 disables). Counts `invoke_agent` and each `spawn_agents` child.
    pub max_dispatches_per_subagent: u32,
    pub interactive_loop_callback: bool,
    pub allowed_tools: Option<Vec<String>>,
    pub langsmith_project: Option<String>,
    pub model: Option<String>,
    pub tool_event_tx: Option<mpsc::Sender<ToolEvent>>,
    pub stream_token_tx: Option<mpsc::Sender<String>>,
    pub recovery_nudge: Option<String>,
    /// Extra progress-aware auto-continue segments after the first
    /// `max_iterations` segment (interactive main loop only; scheduled runs
    /// already auto-resume externally, subagents get 0). Total budget is
    /// `max_iterations * (1 + auto_continue_segments)`, with a checkpoint
    /// summary and no-progress stop at each segment boundary.
    pub auto_continue_segments: u32,
    /// ADR-0023 §7: `session_key(bot_id, user_id)` for once-per-conversation Exa offer.
    pub session_key: Option<String>,
}

/// Parent chain created by `process_message_outcome`. Subagent loops reuse it
/// and must not open a second `rustfox_request` run.
#[derive(Debug, Clone)]
pub struct TurnTrace {
    pub chain_run_id: String,
    pub project: String,
}

/// Which guard replaced the model's FinalResponse text.
///
/// Interactive chat still shows that text. The scheduler treats
/// `Some` as "not a real completion" unless a fresh artifact proves the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardKind {
    /// Capability cold-intro survived one regenerate (`COLD_INTRO_CLARIFY_REWRITE`).
    ColdIntroClarify,
    /// Post–empty-progress lost-context / empty-inbound claim was rewritten.
    LostContextClarify,
    /// Short meta-token filler aborted to the clarify sentence.
    MetaFillerAbort,
    /// Final text was a leaked pseudo tool call (model wrote the call as
    /// prose instead of emitting it); replaced with an honest residual.
    LeakedToolCallRewrite,
}

impl GuardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ColdIntroClarify => "cold_intro_clarify",
            Self::LostContextClarify => "lost_context_clarify",
            Self::MetaFillerAbort => "meta_filler_abort",
            Self::LeakedToolCallRewrite => "leaked_tool_call_rewrite",
        }
    }
}

#[derive(Debug)]
pub enum LoopOutcome {
    /// `iterations` is the number of LLM rounds in this loop.
    /// A turn that answers on the first round is 1.
    FinalResponse {
        text: String,
        iterations: u32,
        /// Which guard replaced the model text. Interactive chat still
        /// delivers `text`. The scheduler treats `Some` as unverified unless
        /// a fresh artifact matches (#330 / #333).
        rewritten_by_guard: Option<GuardKind>,
        /// True when this text is a draft surfaced at a resumable stop
        /// (iteration cap / no-progress / time limit / empty-progress),
        /// not a clean final answer. The caller must persist a
        /// `[CHECKPOINT]` so a later bare "resume" reconnects.
        resumable: bool,
    },
    /// Cancelled before/at iteration boundary. `iterations` is completed LLM
    /// rounds so far (0 if cancelled before the first completion).
    Cancelled {
        iterations: u32,
    },
    MaxIterations,
    /// ADR-0077 P3. The host already sent or returned the running ACK.
    /// `visible` is empty when that ACK was delivered on the chat surface.
    Detached {
        visible: String,
    },
}

/// ADR-0045 (B) / #231 empty-progress clarify: user-visible FinalResponse when
/// loop_detection sees N consecutive empty-progress iterations. Do **not**
/// mention MCP or duplicate-tool internals.
pub const EMPTY_PROGRESS_CLARIFY: &str =
    "I wasn't making progress on that. Could you clarify what you'd like me to do next?";

/// ADR-0045 / #315: one-shot nudge after empty-progress threshold so the model
/// can produce a real FinalResponse; post-guard rewrites dishonest lost-context FN.
pub const EMPTY_PROGRESS_CLARIFY_NUDGE: &str = "[System] You weren't making progress on the prior step. Ask a short clarifying question about the user's latest message. Do not claim the inbound message was empty or that prior conversation context was lost. Do not list capabilities or greet as if starting fresh.";

/// ADR-0045 / #298 short meta-token allowlist (trim; optional trailing `.`).
/// `Done` deliberately omitted — legitimate FinalResponse `"done"` / `"Done."` must not clarify.
const META_TOKEN_ALLOWLIST: &[&str] = &["Output", "Emit", "Final", "Write", "Ok"];

/// True when `line` (already conceptually one line) is an allowlist stub.
fn is_meta_token_stub(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let t = t.strip_suffix('.').unwrap_or(t);
    META_TOKEN_ALLOWLIST
        .iter()
        .any(|tok| t.eq_ignore_ascii_case(tok))
}

/// ADR-0045 / #298: short meta-token FinalResponse filler.
///
/// Filler when:
/// - **single stub:** entire trimmed content is only an allowlist token + optional `.`; or
/// - **≥3-line / alternating streak:** ≥3 non-empty lines, each an allowlist stub.
///
/// Benign short substantive answers must return false.
pub fn is_meta_token_filler(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    let non_empty: Vec<&str> = trimmed.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return false;
    }
    // Single stub (one non-empty line that is only the allowlist token).
    if non_empty.len() == 1 {
        return is_meta_token_stub(non_empty[0]);
    }
    // ≥3-line / alternating streak of allowlist stubs.
    non_empty.len() >= 3 && non_empty.iter().all(|l| is_meta_token_stub(l))
}

/// Per-run delegation budget (zero-config): at most this many non-verifier
/// subagent dispatches in one loop run. Simple tasks a model could do
/// directly were exploding into 100+ LLM calls via repeated delegation on
/// small local models (2026-12-20 QA). Over-budget calls are refused with
/// an instruction to do the work directly or answer.
pub const MAX_DELEGATION_DISPATCHES: u32 = 3;
/// Hard cap on verifier dispatches per run (protocol allows 1 + 1 extra).
/// Enforced by count, not verdict parsing: an unparseable verdict used to
/// leave the gate open for unlimited verifier rounds.
pub const MAX_VERIFIER_DISPATCHES: u32 = 2;

pub const LEAKED_TOOL_CALL_NUDGE: &str = "[System] Your last message was a tool call written as plain text; it was not executed and must not be sent to the user. Either emit it as a real tool call now, or answer the user directly with the evidence you already have.";

pub const LEAKED_TOOL_CALL_REWRITE: &str =
    "I got stuck formatting my next step and did not finish that. Please ask me again and I will retry directly.";

/// True when final-answer text is a pseudo tool call the model wrote as
/// prose (e.g. `invoke_agent(agent="verifier", ...)` or
/// `execute_command({"command": ...})`) instead of emitting a tool call.
/// Conservative: the call syntax must start a line (after optional
/// markdown/code-fence decoration) for a known delegation/exec tool, or
/// the text must contain explicit tool-call markup.
pub fn looks_like_leaked_tool_call(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("<tool_call")
        || lower.contains("<function_calls")
        || lower.contains("<atem:function_calls")
        || lower.contains("<atem:invoke")
        || lower.contains("\"tool_calls\"")
    {
        return true;
    }
    const NAMES: &[&str] = &[
        "invoke_agent",
        "spawn_agents",
        "execute_command",
        "search_tools",
    ];
    for line in text.lines() {
        let t = line.trim().trim_start_matches(['`', '-', '*', '>', ' ']);
        for name in NAMES {
            if let Some(rest) = t.strip_prefix(name) {
                let rest = rest.trim_start();
                if rest.starts_with('(') {
                    return true;
                }
            }
        }
    }
    false
}

/// Number of subagent dispatches a delegation tool call would start.
fn delegation_dispatch_count(name: &str, args: &Value) -> u32 {
    match name {
        "invoke_agent" => 1,
        "spawn_agents" => args
            .get("tasks")
            .and_then(|v| v.as_array())
            .map(|a| a.len() as u32)
            .unwrap_or(1)
            .max(1),
        _ => 0,
    }
}

/// Coerce string values to numbers where the tool schema declares an
/// integer/number field. Small local models often emit `"3"`, `"3 days"`
/// or `""` for numeric parameters; downstream MCP servers and builtin
/// tools then fail with a bare `invalid digit found in string` that gives
/// the model nothing to self-correct from, and it retries identically
/// (Glimmer QA, 2026-12-20). Schema-driven, so string fields (ids, dates)
/// are never touched. Empty strings drop the field (use the default).
pub fn coerce_numeric_args(args: &mut Value, schema: &Value) {
    let ty = schema.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "integer" | "number" => {
            if let Value::String(s) = args {
                if let Some(n) = parse_loose_number(s, ty == "integer") {
                    *args = n;
                }
            }
        }
        "object" => {
            if let (Value::Object(map), Some(props)) =
                (args, schema.get("properties").and_then(|v| v.as_object()))
            {
                let mut drop = Vec::new();
                for (key, prop_schema) in props {
                    if let Some(v) = map.get_mut(key) {
                        let pty = prop_schema
                            .get("type")
                            .and_then(|t| t.as_str())
                            .unwrap_or("");
                        if (pty == "integer" || pty == "number")
                            && matches!(v, Value::String(s) if s.trim().is_empty())
                        {
                            drop.push(key.clone());
                        } else {
                            coerce_numeric_args(v, prop_schema);
                        }
                    }
                }
                for key in drop {
                    map.remove(&key);
                }
            }
        }
        "array" => {
            if let (Value::Array(items), Some(item_schema)) = (args, schema.get("items")) {
                for item in items {
                    coerce_numeric_args(item, item_schema);
                }
            }
        }
        _ => {}
    }
}

fn parse_loose_number(s: &str, integer: bool) -> Option<Value> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if integer {
        if let Ok(n) = t.parse::<i64>() {
            return Some(Value::from(n));
        }
        // "3.0" or "3 days" / "7d": take a leading numeric token.
        let head: String = t
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-' || *c == '.')
            .collect();
        if let Ok(f) = head.parse::<f64>() {
            if f.fract() == 0.0 && f.abs() < 9.0e15 {
                return Some(Value::from(f as i64));
            }
        }
        None
    } else {
        if let Ok(f) = t.parse::<f64>() {
            return serde_json::Number::from_f64(f).map(Value::Number);
        }
        let head: String = t
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-' || *c == '.')
            .collect();
        head.parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
    }
}

/// Names of integer/number fields in a tool schema (top level), for
/// error guidance the model can act on.
pub fn numeric_field_names(schema: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(props) = schema.get("properties").and_then(|v| v.as_object()) {
        for (key, prop) in props {
            let ty = prop.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if ty == "integer" || ty == "number" {
                out.push(key.clone());
            }
        }
    }
    out
}

/// True for tool errors that are really "a numeric argument was not a
/// number", where naming the numeric fields helps the model retry once
/// correctly instead of identically.
pub fn is_numeric_arg_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("invalid digit")
        || lower.contains("must be an integer")
        || lower.contains("expected integer")
        || lower.contains("expected number")
        || lower.contains("not a number")
}

/// Same tool + same arguments failing this many times: refuse further
/// identical calls so a stuck model stops burning iterations.
pub const MAX_IDENTICAL_TOOL_ERRORS: u32 = 3;

/// Parse XML-style tool calls some local models emit as plain text
/// (`<atem:function_calls><atem:invoke name="x">...`) into real tool calls.
/// Without this the loop treats the call as a final draft, the verification
/// gate nudges, the model re-emits it, and iterations explode (Glimmer QA,
/// 2026-12-20). Empty when no complete invoke block is present.
pub fn parse_xml_tool_calls(text: &str) -> Vec<crate::llm::ToolCall> {
    let mut calls = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<atem:invoke") {
        let after = &rest[start..];
        let Some(ns) = after.find("name=\"") else {
            break;
        };
        let nrest = &after[ns + 6..];
        let Some(ne) = nrest.find('"') else { break };
        let name = &nrest[..ne];
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            break;
        }
        let Some(block_end) = after.find("</atem:invoke>") else {
            break;
        };
        let block = &after[..block_end];
        let mut args = serde_json::Map::new();
        let mut prest = block;
        while let Some(ps) = prest.find("<atem:parameter") {
            let pafter = &prest[ps..];
            let Some(pns) = pafter.find("name=\"") else {
                break;
            };
            let pnrest = &pafter[pns + 6..];
            let Some(pne) = pnrest.find('"') else { break };
            let pname = pnrest[..pne].to_string();
            let Some(tag_end) = pnrest.find('>') else {
                break;
            };
            let vrest = &pnrest[tag_end + 1..];
            let Some(ve) = vrest.find("</atem:parameter>") else {
                break;
            };
            let raw = vrest[..ve].trim();
            let value = serde_json::from_str::<Value>(raw)
                .unwrap_or_else(|_| Value::String(raw.to_string()));
            args.insert(pname, value);
            prest = &vrest[ve..];
        }
        calls.push(crate::llm::ToolCall {
            id: format!("xml_call_{}", calls.len() + 1),
            call_type: "function".to_string(),
            function: crate::llm::FunctionCall {
                name: name.to_string(),
                arguments: Value::Object(args).to_string(),
            },
        });
        rest = &after[block_end..];
    }
    calls
}

/// True when the last 12 tool signatures show no real progress: at most 3
/// distinct semantic signatures (same tool re-checking same file/db/tool
/// with tweaked args). Small local models can burn 90+ calls this way
/// without ever drafting an answer (Glimmer QA, 2026-12-20).
pub fn tool_streak_without_progress(signatures: &[String]) -> bool {
    if signatures.len() < 12 {
        return false;
    }
    let tail = &signatures[signatures.len() - 12..];
    let unique: std::collections::HashSet<&String> = tail.iter().collect();
    unique.len() <= 3
}

/// Best complete-looking assistant draft in the transcript (longest
/// non-tool assistant text after the last real user turn). Used to surface
/// work already done instead of a generic cap message.
pub fn best_draft(messages: &[ChatMessage]) -> Option<String> {
    let start = messages
        .iter()
        .rposition(|m| {
            m.role == "user"
                && !m
                    .content
                    .as_ref()
                    .map(|c| c.as_text().starts_with("[System]"))
                    .unwrap_or(false)
        })
        .map(|i| i + 1)
        .unwrap_or(0);
    messages[start..]
        .iter()
        .filter(|m| m.role == "assistant" && !m.has_tool_calls())
        .filter_map(|m| m.content.as_ref().map(|c| c.as_text()))
        .filter(|t| t.trim().chars().count() >= 200 && !looks_like_leaked_tool_call(t))
        .max_by_key(|t| t.chars().count())
}

/// Deterministic checkpoint summary injected at an auto-continue boundary.
pub fn checkpoint_summary(messages: &[ChatMessage], segment: u32) -> String {
    let task = messages
        .iter()
        .rev()
        .find(|m| {
            m.role == "user"
                && !m
                    .content
                    .as_ref()
                    .map(|c| c.as_text().starts_with("[System]"))
                    .unwrap_or(false)
        })
        .and_then(|m| m.content.as_ref().map(|c| c.as_text()))
        .unwrap_or_default();
    let mut tool_counts: std::collections::BTreeMap<String, usize> = Default::default();
    for call in messages
        .iter()
        .filter_map(|m| m.tool_calls.as_ref())
        .flatten()
    {
        *tool_counts.entry(call.function.name.clone()).or_default() += 1;
    }
    let tools = tool_counts
        .iter()
        .map(|(n, c)| format!("{n}×{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let draft = best_draft(messages)
        .map(|d| {
            let excerpt: String = d.chars().take(1200).collect();
            format!("\nBest draft so far:\n{excerpt}")
        })
        .unwrap_or_default();
    format!(
        "[System] Auto-continue checkpoint (segment {segment} done). Original task: {task}\nTools already used: {tools}.{draft}\nContinue from this evidence. Do not re-run discovery you already completed. Next: verify only if still required, then give the final answer."
    )
}

/// Semantic signature for progress checks: same tool re-checking the same
/// file/db/table with tweaked arguments counts as the same work, not new
/// progress (exact-args loop detection missed this in the cap-30 trace).
pub fn normalize_tool_signature(name: &str, arguments: &str) -> String {
    let mut tokens: Vec<String> = arguments
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '/' | '_' | '-')))
        .filter(|t| t.contains('.') || t.contains('/') || t.contains('_'))
        .map(|t| t.trim_matches(['.', '/']).to_lowercase())
        .filter(|t| t.len() > 2)
        .collect();
    tokens.sort();
    tokens.dedup();
    if tokens.is_empty() {
        format!("{name}:{}", arguments.chars().take(80).collect::<String>())
    } else {
        format!("{name}:{}", tokens.join(","))
    }
}

/// Progress in a finished segment: enough new tool signatures, or a
/// substantial draft was produced.
pub fn segment_made_progress(
    segment_signatures: &[String],
    prior_signatures: &std::collections::HashSet<String>,
    segment_draft_chars: usize,
) -> bool {
    let new_unique = segment_signatures
        .iter()
        .filter(|sig| !prior_signatures.contains(*sig))
        .collect::<std::collections::HashSet<_>>()
        .len();
    new_unique >= 3 || segment_draft_chars >= 500
}

#[allow(dead_code)]
#[allow(clippy::type_complexity)]
pub struct AgenticLoop<'a> {
    llm: &'a LlmClient,
    tools: &'a ToolRegistry,
    mcp: &'a McpManager,
    config: &'a LoopConfig,
    cancel: Option<CancellationToken>,
    chain_run_id: Option<String>,
    langsmith: Option<&'a LangSmithClient>,
    platform_sender: &'a dyn PlatformSender,
    make_tool_ctx: Box<dyn Fn(&str, &str) -> ToolContext + Send + Sync + 'a>,
    special_tool_handler: Option<ToolHandlerFn>,
    steer: Option<SteerFn<'a>>,
    on_tool_completed: Option<ToolCompletedHook>,
    /// Parent-loop gate (ADR-0011a R7 / #418). `Some(scheduled)` enforces it.
    /// Subagent loops leave this unset so the verifier does not verify itself.
    work_verification: Option<bool>,
    /// ADR-0077 P3. Set only for an interactive main turn.
    detach: Option<DetachFn<'a>>,
    /// ADR-0080 routing (lane + config) for bounded escalation.
    routing: Option<(crate::routing::RoutingConfig, crate::routing::Lane)>,
    escalated_model: std::sync::Mutex<Option<String>>,
}

/// Transcript plus remaining objective at a completed-tool boundary.
pub struct DetachHandoff {
    pub objective: String,
    pub transcript: Vec<ChatMessage>,
}

pub enum DetachHostResult {
    Started { visible: String },
    Failed { reason: String },
}

pub type DetachFn<'a> = Box<
    dyn Fn(DetachHandoff) -> Pin<Box<dyn Future<Output = DetachHostResult> + Send + 'a>>
        + Send
        + Sync
        + 'a,
>;

#[allow(clippy::type_complexity)]
impl<'a> AgenticLoop<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        llm: &'a LlmClient,
        tools: &'a ToolRegistry,
        mcp: &'a McpManager,
        config: &'a LoopConfig,
        cancel: Option<CancellationToken>,
        chain_run_id: Option<String>,
        langsmith: Option<&'a LangSmithClient>,
        platform_sender: &'a dyn PlatformSender,
        make_tool_ctx: Box<dyn Fn(&str, &str) -> ToolContext + Send + Sync + 'a>,
        special_tool_handler: Option<ToolHandlerFn>,
    ) -> Self {
        Self {
            llm,
            tools,
            mcp,
            config,
            cancel,
            chain_run_id,
            langsmith,
            platform_sender,
            make_tool_ctx,
            special_tool_handler,
            steer: None,
            on_tool_completed: None,
            work_verification: None,
            detach: None,
            routing: None,
            escalated_model: std::sync::Mutex::new(None),
        }
    }

    /// Interactive main turns may detach the remainder to Hub (ADR-0077 P3).
    pub fn with_detach(mut self, detach: DetachFn<'a>) -> Self {
        self.detach = Some(detach);
        self
    }

    pub fn with_routing(
        mut self,
        routing: crate::routing::RoutingConfig,
        lane: crate::routing::Lane,
    ) -> Self {
        self.routing = Some((routing, lane));
        self
    }

    /// Enforce the hard-coded work-verification protocol on this parent loop.
    /// `scheduled` is true for a scheduled run (publish on that lane stays
    /// fail-closed). Interactive and scheduled parent loops both set this.
    pub fn with_work_verification(mut self, scheduled: bool) -> Self {
        self.work_verification = Some(scheduled);
        self
    }

    /// Drain mid-run user messages at each step (ADR-0020 drain points A/B).
    pub fn with_steer(mut self, steer: SteerFn<'a>) -> Self {
        self.steer = Some(steer);
        self
    }

    /// Persist a scheduled transcript after each completed tool (ADR-0067).
    pub fn with_tool_completed(mut self, hook: ToolCompletedHook) -> Self {
        self.on_tool_completed = Some(hook);
        self
    }

    async fn persist_completed_tool(&self, messages: &MessageContainer, iterations: u32) {
        let Some(hook) = &self.on_tool_completed else {
            return;
        };
        hook(messages.messages_snapshot(), iterations).await;
    }

    /// Drained steer messages (empty when steering is off).
    async fn drain_steer(&self) -> Vec<ChatMessage> {
        match &self.steer {
            Some(steer) => steer().await,
            None => Vec::new(),
        }
    }

    fn trace_now() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn session_name(&self) -> String {
        self.config
            .langsmith_project
            .clone()
            .unwrap_or_else(|| "default".to_string())
    }

    /// Start a child run under the parent chain. Returns None when this loop
    /// has no chain (nothing to parent). A disabled client still receives the
    /// call; `LangSmithClient` returns before any HTTP.
    fn begin_child(
        &self,
        name: &str,
        run_type: crate::langsmith::RunType,
        inputs: Value,
    ) -> Option<String> {
        let (Some(ls), Some(parent)) = (self.langsmith, self.chain_run_id.as_ref()) else {
            return None;
        };
        let id = uuid::Uuid::new_v4().to_string();
        ls.start_run(crate::langsmith::RunParams {
            id: id.clone(),
            name: name.to_string(),
            run_type,
            parent_run_id: Some(parent.clone()),
            inputs,
            session_name: self.session_name(),
            start_time: Self::trace_now(),
        });
        Some(id)
    }

    fn finish_child(&self, id: Option<String>, outputs: Option<Value>, error: Option<String>) {
        let (Some(ls), Some(id)) = (self.langsmith, id) else {
            return;
        };
        ls.end_run(crate::langsmith::EndRunParams {
            id,
            outputs,
            error,
            end_time: Self::trace_now(),
        });
    }

    pub async fn run(
        &self,
        messages: &mut MessageContainer,
        user_id: &str,
        chat_id: &str,
    ) -> Result<LoopOutcome> {
        let outcome = self.run_inner(messages, user_id, chat_id).await?;
        // ADR-0080 M2 bounded escalation: one stronger-model segment after
        // a hard quality signal, continuing from a checkpoint. Completed
        // tool calls are summarised as done, never replayed. Scheduled
        // publish stays fail-closed: escalation only continues the loop,
        // the caller's gate logic is unchanged.
        let signal = match &outcome {
            LoopOutcome::MaxIterations => Some(crate::routing::HardSignal::MaxIterations),
            LoopOutcome::FinalResponse {
                resumable: true, ..
            } => Some(crate::routing::HardSignal::EmptyProgress),
            _ => None,
        };
        let (Some(signal), Some((routing, lane))) = (signal, &self.routing) else {
            return Ok(outcome);
        };
        let current = self.config.model.clone().unwrap_or_default();
        let Some(target) = crate::routing::escalation_target(routing, *lane, &current, false)
        else {
            return Ok(outcome);
        };
        let target = target.to_string();
        tracing::warn!(
            lane = lane.as_str(),
            signal = signal.as_str(),
            from = %current,
            to = %target,
            "ADR-0080 escalation: one bounded segment on stronger model"
        );
        let summary = checkpoint_summary(&messages.messages_snapshot(), 0);
        messages.push_user(ChatMessage {
            role: "user".to_string(),
            content: Some(MessageContent::from_text(format!(
                "[CHECKPOINT] Escalated after {} on the previous model. Completed tool calls below are done — do not repeat side effects. Continue and finish the task.\n{summary}",
                signal.as_str()
            ))),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        });
        *self
            .escalated_model
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(target.clone());
        let second = self.run_inner(messages, user_id, chat_id).await?;
        // Never chains: whatever the escalated segment returns is final.
        Ok(match second {
            LoopOutcome::FinalResponse {
                text,
                iterations,
                rewritten_by_guard,
                resumable,
            } => LoopOutcome::FinalResponse {
                text: crate::routing::append_cloud_marker(&text, &target),
                iterations,
                rewritten_by_guard,
                resumable,
            },
            other => other,
        })
    }

    async fn run_inner(
        &self,
        messages: &mut MessageContainer,
        user_id: &str,
        chat_id: &str,
    ) -> Result<LoopOutcome> {
        let context_window = self.config.context_window;
        let mut empty_count = 0u32;
        let mut iterations;
        // Wire the existing LoopDetector (dropped when AgenticLoop was extracted).
        // Exact tool+args repetition → recovery nudge; repeated detection → stop.
        // Auto-nudge for all paths (incl. portal); Telegram interactive pause stays
        // out of this ponytail so portal cannot hang waiting on a oneshot.
        let mut loop_detector = LoopDetector::new(
            self.config.loop_detection_threshold,
            self.config.loop_detection_enabled,
        );
        let mut loop_recovery_count = 0u32;
        // Tool RAG state: tools called or explicitly loaded via search_tools
        // stay resident for the rest of this run (sticky), and the latest
        // full (whitelist-filtered) catalog backs search_tools lookups.
        let mut pinned_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
        // System gates must never name a tool the model cannot call: the
        // work-verification gate demands invoke_agent(verifier), so pin it
        // whenever verification is enforced (tool RAG would otherwise leave
        // delegation unretrieved and the gate unsatisfiable).
        if self.work_verification.is_some() {
            pinned_tools.insert("invoke_agent".to_string());
        }
        let segment_cap = self.config.max_iterations.max(1);
        let total_cap = segment_cap.saturating_mul(1 + self.config.auto_continue_segments);
        let mut verification_nudges = 0u32;
        let mut delegation_dispatches = 0u32;
        let mut verifier_dispatches = 0u32;
        let mut leaked_tool_call_nudges = 0u32;
        let mut all_signatures: Vec<String> = Vec::new();
        let mut no_progress_wrap_up = false;
        let mut tool_calls_this_segment = 0u32;
        let mut identical_tool_errors: std::collections::HashMap<String, u32> = Default::default();
        let mut wrap_up_injected = false;
        let mut prior_signatures: std::collections::HashSet<String> = Default::default();
        let mut segment_signatures: Vec<String> = Vec::new();
        let mut segment_draft_chars = 0usize;
        let run_started = std::time::Instant::now();
        const AUTO_CONTINUE_WALL_CLOCK_SECS: u64 = 45 * 60;
        let mut tool_catalog: Vec<crate::llm::ToolDefinition>;
        const MAX_LOOP_RECOVERIES: u32 = 2;
        // #468: per-run per-subagent dispatch cap (hard bound behind the
        // consecutive-only loop detector).
        let mut dispatch_cap = DispatchCap::new(self.config.max_dispatches_per_subagent);
        // ADR-0045 (B): consecutive empty-progress / no-FinalResponse streak.
        // Reuses agent.loop_detection.threshold (default 3) when enabled.
        let mut empty_progress_streak = 0usize;
        // ADR-0043 / #277: anti cold-intro on shared Active final-reply path.
        let has_prior_continuity =
            crate::cold_intro::has_prior_continuity(&messages.messages_snapshot());
        let mut cold_intro_regen_used = false;
        // ADR-0045 / #315: armed when empty-progress threshold forces clarify;
        // subsequent FinalResponse lost-context claims (menu or not) rewrite.
        let mut after_empty_progress_clarify = false;
        // ADR-0077. Detach is accepted only after a non-detach tool has
        // finished, and never while a tool future or the LLM call is open.
        // Detach is judged only after the LLM completion returns and before
        // the next tool future starts, so both flags are false at that boundary.
        let mut completed_tools = 0u32;

        for iteration in 0..total_cap {
            if let Some(ref cancel) = self.cancel {
                if cancel.is_cancelled() {
                    return Ok(LoopOutcome::Cancelled {
                        iterations: iteration,
                    });
                }
            }
            // Drain point A: messages that arrived during the last step.
            for msg in self.drain_steer().await {
                messages.push_user(msg);
            }

            // Auto-continue segment boundary: checkpoint + progress gate.
            if iteration > 0 && iteration % segment_cap == 0 {
                let segment = iteration / segment_cap;
                if run_started.elapsed().as_secs() > AUTO_CONTINUE_WALL_CLOCK_SECS
                    || !segment_made_progress(
                        &segment_signatures,
                        &prior_signatures,
                        segment_draft_chars,
                    )
                {
                    tracing::warn!(
                        segment,
                        "Auto-continue stopped: no progress in finished segment"
                    );
                    if let Some(draft) = best_draft(&messages.messages_snapshot()) {
                        return Ok(LoopOutcome::FinalResponse {
                            text: draft,
                            iterations: iteration,
                            rewritten_by_guard: None,
                            resumable: true,
                        });
                    }
                    return Ok(LoopOutcome::MaxIterations);
                }
                let summary = checkpoint_summary(&messages.messages_snapshot(), segment);
                messages.push_user(ChatMessage {
                    role: "user".to_string(),
                    content: Some(MessageContent::from_text(summary)),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                });
                prior_signatures.extend(segment_signatures.drain(..));
                tool_calls_this_segment = 0;
                no_progress_wrap_up = false;
                segment_draft_chars = 0;
                loop_detector.clear();
            }
            // Final-answer reserve: last two iterations synthesize, the
            // last one gets no tools so a final answer is forced.
            let remaining = total_cap - iteration;
            let final_reserve = (remaining <= 2 && total_cap >= 4) || no_progress_wrap_up;
            if final_reserve && !wrap_up_injected {
                wrap_up_injected = true;
                messages.push_user(ChatMessage {
                    role: "user".to_string(),
                    content: Some(MessageContent::from_text(
                        "[System] Iteration budget nearly exhausted. Stop investigating.                          Use the evidence already gathered and give your final answer now.                          If verification is still pending, state the residual briefly instead of looping."
                            .to_string(),
                    )),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                });
            }

            // Assemble builtin → MCP, then exact keep-first dedupe (ADR-0019 slice ②).
            let builtin_tools = self.tools.all_definitions();
            let mcp_tools = self.mcp.tool_definitions();
            // Budget telemetry (v1.0.12): measured schema composition per
            // iteration — builtin vs MCP, server count, sent vs total.
            let builtin_schema_tokens = crate::tool_router::estimate_schema_tokens(&builtin_tools);
            let mcp_schema_tokens = crate::tool_router::estimate_schema_tokens(&mcp_tools);
            let builtin_tool_count = builtin_tools.len();
            let mcp_tool_count = mcp_tools.len();
            let mut all = builtin_tools;
            all.extend(mcp_tools);
            let all = crate::llm::dedupe_tool_definitions_keep_first(all);
            let catalog = if let Some(ref whitelist) = self.config.allowed_tools {
                all.into_iter()
                    .filter(|d| whitelist.contains(&d.function.name))
                    .collect::<Vec<_>>()
            } else {
                all
            };
            tool_catalog = catalog.clone();
            // Tool RAG: on small-context models send core + pinned +
            // retrieved tools instead of every schema. No-op when the full
            // set fits comfortably in the window.
            let routed = crate::tool_router::route_tools(
                &catalog,
                &crate::tool_router::query_from_messages(&messages.messages_snapshot()),
                context_window,
                &pinned_tools,
            );
            if routed.routed {
                tracing::info!(
                    sent_tools = routed.tools.len(),
                    total_tools = routed.total_tools,
                    sent_schema_tokens = routed.sent_schema_tokens,
                    total_schema_tokens = routed.total_schema_tokens,
                    context_window,
                    "Tool RAG: routed tool set for small-context model"
                );
            }
            // Message budget must count tool schemas + output reserve:
            // compaction thresholds otherwise fire too late on small
            // windows (schemas ate the space messages assumed they had).
            let message_budget = context_window
                .saturating_sub(routed.sent_schema_tokens)
                .saturating_sub(4096)
                .max(context_window / 2);
            let prepared = messages.prepare(message_budget);
            tracing::info!(
                iteration,
                context_window,
                message_budget,
                system_tokens = prepared
                    .messages
                    .first()
                    .filter(|m| m.role == "system")
                    .map(|m| crate::agent_prompt::estimate_tokens(std::slice::from_ref(m)))
                    .unwrap_or(0),
                history_tokens = prepared.stats.original_tokens,
                prepared_tokens = prepared.stats.prepared_tokens,
                tier = prepared.stats.tier,
                masked_tool_results = prepared.stats.masked_tool_results,
                hard_cap_applied = prepared.stats.hard_cap_applied,
                builtin_tools = builtin_tool_count,
                builtin_schema_tokens,
                mcp_servers = self.mcp.server_count(),
                mcp_tools = mcp_tool_count,
                mcp_schema_tokens,
                sent_tools = routed.tools.len(),
                sent_schema_tokens = routed.sent_schema_tokens,
                total_schema_tokens = routed.total_schema_tokens,
                initial_budget_tokens = prepared
                    .stats
                    .prepared_tokens
                    .saturating_add(routed.sent_schema_tokens),
                "prompt budget breakdown: iteration"
            );
            let tool_defs = if no_progress_wrap_up || (final_reserve && remaining == 1) {
                Vec::new()
            } else {
                routed.tools
            };

            let llm_run = self.begin_child(
                "llm_call",
                crate::langsmith::RunType::Llm,
                serde_json::json!({ "messages": &prepared.messages }),
            );
            let escalated = self
                .escalated_model
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let effective_model = escalated.as_deref().or(self.config.model.as_deref());
            let llm_result = if let Some(model) = effective_model {
                self.llm
                    .chat_completion_with_model(&prepared.messages, &tool_defs, model)
                    .await
                    .map(|completion| completion.message)
            } else {
                self.llm.chat(&prepared.messages, &tool_defs).await
            };
            let msg = match llm_result {
                Ok(msg) => msg,
                Err(e) => {
                    self.finish_child(llm_run, None, Some(format!("{e:#}")));
                    return Err(e);
                }
            };
            let text = msg
                .content
                .as_ref()
                .map(|c| c.as_text())
                .unwrap_or_default();
            let mut tool_calls = msg.tool_calls.clone().unwrap_or_default();
            if tool_calls.is_empty() && !no_progress_wrap_up {
                let parsed = parse_xml_tool_calls(&text);
                if !parsed.is_empty() {
                    tracing::info!(
                        count = parsed.len(),
                        "Parsed XML-style tool calls emitted as text"
                    );
                    tool_calls = parsed;
                }
            }
            self.finish_child(
                llm_run,
                Some(serde_json::json!({
                    "content": text,
                    "tool_calls": msg.tool_calls,
                })),
                None,
            );
            iterations = iteration + 1;
            for call in &tool_calls {
                all_signatures.push(normalize_tool_signature(
                    &call.function.name,
                    &call.function.arguments,
                ));
                segment_signatures.push(normalize_tool_signature(
                    &call.function.name,
                    &call.function.arguments,
                ));
            }
            if tool_calls.is_empty() {
                segment_draft_chars = segment_draft_chars.max(text.chars().count());
            }

            if text.is_empty() && tool_calls.is_empty() {
                if let Some(ref nudge) = self.config.recovery_nudge {
                    let nudge_msg = ChatMessage {
                        role: "user".to_string(),
                        content: Some(MessageContent::from_text(nudge.clone())),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    };
                    messages.push_user(nudge_msg);
                }
                // ADR-0045 (B): when loop_detection is enabled, N consecutive
                // empty-progress iterations → clarify FinalResponse (no silent
                // burn / no MCP-duplicate internals in user copy).
                if self.config.loop_detection_enabled {
                    empty_progress_streak += 1;
                    if empty_progress_streak >= self.config.loop_detection_threshold {
                        tracing::warn!(
                            streak = empty_progress_streak,
                            threshold = self.config.loop_detection_threshold,
                            "Empty-progress loop detected — forcing clarify FinalResponse"
                        );
                        // A resumable checkpoint / substantial draft exists:
                        // surface it instead of claiming no progress and
                        // forcing a clarify question. Interactive only:
                        // a scheduled run (publish stays fail-closed) must
                        // never deliver a gate-held unverified draft via
                        // this shortcut, so it stops as MaxIterations.
                        let snapshot = messages.messages_snapshot();
                        let draft = best_draft(&snapshot);
                        let checkpoint = snapshot.iter().rev().find(|m| {
                            m.content
                                .as_ref()
                                .map(|c| c.as_text().contains("[CHECKPOINT]"))
                                .unwrap_or(false)
                        });
                        if self.work_verification != Some(false)
                            && (draft.is_some() || checkpoint.is_some())
                        {
                            return Ok(LoopOutcome::MaxIterations);
                        }
                        if let Some(draft) = draft {
                            return Ok(LoopOutcome::FinalResponse {
                                text: draft,
                                iterations,
                                rewritten_by_guard: None,
                                resumable: true,
                            });
                        }
                        if let Some(cp) = checkpoint {
                            let text = cp.content.as_ref().map(|c| c.as_text()).unwrap_or_default();
                            return Ok(LoopOutcome::FinalResponse {
                                text: format!("Continuing from the saved checkpoint:\n{text}"),
                                iterations,
                                rewritten_by_guard: None,
                                resumable: true,
                            });
                        }
                        // First hit: arm #315 post-clarify guard + nudge once so a
                        // dishonest lost-context / menu regen can be caught on the
                        // shared FinalResponse path. Still-empty after arm → ship
                        // fixed clarify (ADR-0045 B unchanged outcome).
                        if !after_empty_progress_clarify {
                            after_empty_progress_clarify = true;
                            messages.push_user(ChatMessage {
                                role: "user".to_string(),
                                content: Some(MessageContent::from_text(
                                    EMPTY_PROGRESS_CLARIFY_NUDGE.to_string(),
                                )),
                                tool_calls: None,
                                tool_call_id: None,
                                reasoning_content: None,
                            });
                            continue;
                        }
                        return Ok(LoopOutcome::FinalResponse {
                            text: EMPTY_PROGRESS_CLARIFY.to_string(),
                            iterations,
                            rewritten_by_guard: None,
                            resumable: false,
                        });
                    }
                    continue;
                }
                empty_count += 1;
                if empty_count >= self.config.empty_response_retry_limit {
                    return Ok(LoopOutcome::FinalResponse {
                        text: "I'm having trouble processing that. Please try again.".to_string(),
                        iterations,
                        rewritten_by_guard: None,
                        resumable: false,
                    });
                }
                continue;
            }

            // Non-empty progress resets the empty-progress streak.
            empty_progress_streak = 0;

            if !tool_calls.is_empty() {
                loop_detector.record(&tool_calls, iteration as usize);
                if let Some(loop_info) = loop_detector.detect_loop() {
                    tracing::warn!(
                        tool = %loop_info.tool_name,
                        count = loop_info.call_count,
                        recovery = loop_recovery_count,
                        "Tool-call loop detected — repeated tool call without progress"
                    );
                    loop_recovery_count += 1;
                    if loop_recovery_count > MAX_LOOP_RECOVERIES {
                        return Ok(LoopOutcome::FinalResponse {
                            text: format!(
                                "I noticed I was calling {} repeatedly without progress, so I stopped. Please try rephrasing your request.",
                                loop_info.tool_name
                            ),
                            iterations,
                            rewritten_by_guard: None,
                            resumable: false,
                        });
                    }
                    // Push the assistant tool_calls, then nudge results (do not re-execute).
                    messages.push(ChatMessage {
                        role: "assistant".to_string(),
                        content: Some(MessageContent::Text(text.clone())),
                        tool_calls: Some(tool_calls.clone()),
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                    // Wording stays neutral about *what* repeated: for most
                    // tools it is the arguments, for delegation tools it is
                    // the dispatched agent (#469).
                    let nudge_text = format!(
                        "Error: You have called {} {} times in a row without progress. \
                         Repeating it will not change the result. \
                         Try a different approach or answer the user now.",
                        loop_info.tool_name, loop_info.call_count,
                    );
                    for tc in &tool_calls {
                        messages.push_tool_result(&tc.id, nudge_text.clone());
                    }
                    loop_detector.clear();
                    continue;
                }

                messages.push(ChatMessage {
                    role: "assistant".to_string(),
                    content: Some(MessageContent::Text(text.clone())),
                    tool_calls: Some(tool_calls.clone()),
                    tool_call_id: None,
                    reasoning_content: None,
                });

                for tc in &tool_calls {
                    let mut args: Value = serde_json::from_str(&tc.function.arguments)
                        .unwrap_or(Value::Object(serde_json::Map::new()));
                    // Schema-driven numeric coercion ("3" / "3 days" / ""
                    // for integer fields) before any handler sees the args.
                    let tool_schema = tool_catalog
                        .iter()
                        .find(|d| d.function.name == tc.function.name)
                        .map(|d| d.function.parameters.clone());
                    if let Some(schema) = &tool_schema {
                        coerce_numeric_args(&mut args, schema);
                    }
                    let error_signature = format!("{}:{}", tc.function.name, args);
                    if identical_tool_errors
                        .get(&error_signature)
                        .copied()
                        .unwrap_or(0)
                        >= MAX_IDENTICAL_TOOL_ERRORS
                    {
                        let refused = format!(
                            "Error: {} with these exact arguments already failed {} times. \
                             Do not retry it unchanged. Change the arguments, use a different \
                             tool, or answer the user now stating what is missing.",
                            tc.function.name, MAX_IDENTICAL_TOOL_ERRORS
                        );
                        messages.push_tool_result(&tc.id, refused);
                        self.persist_completed_tool(messages, iterations).await;
                        continue;
                    }
                    if tc.function.name == crate::residual::DETACH_TOOL {
                        let objective = crate::residual::remaining_objective(&args);
                        let boundary = crate::residual::P3Boundary {
                            interactive: self.detach.is_some(),
                            completed_tools,
                            tool_in_flight: false,
                            llm_stream: false,
                            already_detached: false,
                            objective: objective.clone(),
                        };
                        let tool_run = self.begin_child(
                            &tc.function.name,
                            crate::langsmith::RunType::Tool,
                            serde_json::json!({ "arguments": &args }),
                        );
                        if let Some(reason) = crate::residual::p3_reject(&boundary) {
                            let reason = reason.to_string();
                            self.finish_child(tool_run, None, Some(reason.clone()));
                            messages.push_tool_result(&tc.id, reason);
                            self.persist_completed_tool(messages, iterations).await;
                            continue;
                        }
                        let handler = self
                            .detach
                            .as_ref()
                            .expect("p3_reject allows detach only when the handler is set");
                        let handoff = DetachHandoff {
                            objective,
                            transcript: messages.messages_snapshot(),
                        };
                        match handler(handoff).await {
                            DetachHostResult::Started { visible } => {
                                self.finish_child(
                                    tool_run,
                                    Some(serde_json::json!({ "detached": true })),
                                    None,
                                );
                                return Ok(LoopOutcome::Detached { visible });
                            }
                            DetachHostResult::Failed { reason } => {
                                self.finish_child(tool_run, None, Some(reason.clone()));
                                messages.push_tool_result(&tc.id, reason);
                                self.persist_completed_tool(messages, iterations).await;
                                continue;
                            }
                        }
                    }
                    let tool_run = self.begin_child(
                        &tc.function.name,
                        crate::langsmith::RunType::Tool,
                        serde_json::json!({ "arguments": &args }),
                    );

                    if let Some(draft) =
                        crate::event_trigger::outbound_draft(&tc.function.name, &args)
                    {
                        self.finish_child(
                            tool_run,
                            Some(serde_json::json!({ "result": &draft })),
                            None,
                        );
                        messages.push_tool_result(&tc.id, draft);
                        self.persist_completed_tool(messages, iterations).await;
                        completed_tools += 1;
                        continue;
                    }

                    if tc.function.name == crate::tool_router::SEARCH_TOOLS_NAME {
                        let query = args.get("query").and_then(|v| v.as_str());
                        let names: Vec<String> = args
                            .get("names")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let loaded =
                            crate::tool_router::search_catalog(&tool_catalog, query, &names, 8);
                        for name in &loaded {
                            pinned_tools.insert(name.clone());
                        }
                        let result = if loaded.is_empty() {
                            "No matching tools found in the catalog. Try different keywords."
                                .to_string()
                        } else {
                            format!(
                                "Loaded tools (callable on the next step): {}",
                                loaded.join(", ")
                            )
                        };
                        self.finish_child(
                            tool_run,
                            Some(serde_json::json!({ "result": &result })),
                            None,
                        );
                        messages.push_tool_result(&tc.id, result);
                        self.persist_completed_tool(messages, iterations).await;
                        continue;
                    }
                    // Sticky: anything actually called stays resident.
                    pinned_tools.insert(tc.function.name.clone());

                    if let Some(ref whitelist) = self.config.allowed_tools {
                        if !whitelist.contains(&tc.function.name) {
                            let rejected = format!(
                                "Tool '{}' is not available to this agent.",
                                tc.function.name
                            );
                            self.finish_child(tool_run, None, Some(rejected.clone()));
                            messages.push_tool_result(&tc.id, rejected);
                            self.persist_completed_tool(messages, iterations).await;
                            completed_tools += 1;
                            continue;
                        }
                    }

                    // Delegation / verifier budgets (zero-config). Refused
                    // calls return an instruction instead of executing, so
                    // the model must work directly or answer.
                    let is_verifier = crate::work_verification::is_verifier_invoke(
                        &tc.function.name,
                        &tc.function.arguments,
                    );
                    let dispatches = delegation_dispatch_count(&tc.function.name, &args);
                    if dispatches > 0 {
                        let (used, cap, label) = if is_verifier {
                            (verifier_dispatches, MAX_VERIFIER_DISPATCHES, "verifier")
                        } else {
                            (delegation_dispatches, MAX_DELEGATION_DISPATCHES, "subagent")
                        };
                        if used + dispatches > cap {
                            let refused = format!(
                                "Error: {label} dispatch budget for this run is exhausted ({used}/{cap}). Do not delegate again. Do the remaining work directly with your own tools, or answer the user now with the evidence already gathered and state any residual."
                            );
                            self.finish_child(tool_run, None, Some(refused.clone()));
                            messages.push_tool_result(&tc.id, refused);
                            self.persist_completed_tool(messages, iterations).await;
                            continue;
                        }
                        if is_verifier {
                            verifier_dispatches += dispatches;
                        } else {
                            delegation_dispatches += dispatches;
                        }
                    }

                    if let Some(scheduled) = self.work_verification {
                        if crate::work_verification::is_verifier_invoke(
                            &tc.function.name,
                            &tc.function.arguments,
                        ) {
                            let turn = crate::work_verification::observe(
                                &messages.messages_snapshot(),
                                "",
                                scheduled,
                            );
                            if crate::work_verification::block_extra_verifier(&turn) {
                                let blocked =
                                    crate::work_verification::TERMINAL_VERIFIER_BLOCK.to_string();
                                self.finish_child(tool_run, None, Some(blocked.clone()));
                                messages.push_tool_result(&tc.id, blocked);
                                self.persist_completed_tool(messages, iterations).await;
                                completed_tools += 1;
                                continue;
                            }
                        }
                    }

                    // #468: cap dispatches per subagent within this run.
                    // Over-cap calls get a tool error (not executed), so the
                    // model can report, do the work itself, or switch agent.
                    if let Some(names) = delegation_dispatch_names(&tc.function.name, &args) {
                        if let Err(blocked) = dispatch_cap.check_and_count(&names) {
                            tracing::warn!(
                                tool = %tc.function.name,
                                agents = ?names,
                                cap = self.config.max_dispatches_per_subagent,
                                "Subagent dispatch cap reached"
                            );
                            self.finish_child(tool_run, None, Some(blocked.clone()));
                            messages.push_tool_result(&tc.id, blocked);
                            self.persist_completed_tool(messages, iterations).await;
                            continue;
                        }
                    }

                    // Check special tool handler first (for invoke_agent/spawn_agents)
                    if let Some(ref handler) = self.special_tool_handler {
                        let fut = (handler)(&tc.function.name, &args, user_id, chat_id);
                        let special = match await_tool_or_cancel(self.cancel.as_ref(), fut).await {
                            Ok(v) => v,
                            Err(()) => {
                                self.finish_child(
                                    tool_run,
                                    None,
                                    Some("cancelled during tool".into()),
                                );
                                return Ok(LoopOutcome::Cancelled { iterations });
                            }
                        };
                        if let Some(result) = special {
                            // Peer cycle/depth/self-invoke must abort the turn so
                            // Telegram clears Working and surfaces an error reply
                            // (soft tool results left the UI stuck on hung LLM retries).
                            if crate::peer_invoke::is_hard_invoke_error(&result) {
                                self.finish_child(tool_run, None, Some(result.clone()));
                                return Err(anyhow::anyhow!("{result}"));
                            }
                            self.finish_child(
                                tool_run,
                                Some(serde_json::json!({ "result": &result })),
                                None,
                            );
                            messages.push_tool_result(&tc.id, result);
                            self.persist_completed_tool(messages, iterations).await;
                            completed_tools += 1;
                            continue;
                        }
                    }

                    let tool_fut = async {
                        if tc.function.name.starts_with("mcp_") {
                            self.mcp.call_tool(&tc.function.name, &args).await
                        } else if tc.function.name == "web_search"
                            && !self.mcp.is_connected(crate::mcp_presets::EXA_NAME)
                        {
                            if let Some(key) = self.config.session_key.as_deref() {
                                let _ = self
                                    .platform_sender
                                    .offer_exa_web_search(chat_id, key)
                                    .await;
                            }
                            Ok(crate::mcp_presets::WEB_SEARCH_STUB_RESULT.to_string())
                        } else {
                            let ctx = (self.make_tool_ctx)(user_id, chat_id);
                            self.tools.execute(&tc.function.name, args, ctx).await
                        }
                    };
                    let executed = match await_tool_or_cancel(self.cancel.as_ref(), tool_fut).await
                    {
                        Ok(v) => v,
                        Err(()) => {
                            self.finish_child(tool_run, None, Some("cancelled during tool".into()));
                            return Ok(LoopOutcome::Cancelled { iterations });
                        }
                    };
                    match executed {
                        Ok(result) => {
                            self.finish_child(
                                tool_run,
                                Some(serde_json::json!({ "result": &result })),
                                None,
                            );
                            messages.push_tool_result(&tc.id, result);
                            self.persist_completed_tool(messages, iterations).await;
                        }
                        Err(e) => {
                            let mut err = format!("Error: {e}");
                            // Name the tool in the log: a bare
                            // `invalid digit found in string` in the
                            // transcript was unattributable (2026-12-20 QA).
                            tracing::warn!(
                                tool = %tc.function.name,
                                error = %e,
                                "tool call failed"
                            );
                            if is_numeric_arg_error(&err) {
                                if let Some(schema) = &tool_schema {
                                    let fields = numeric_field_names(schema);
                                    if !fields.is_empty() {
                                        err.push_str(&format!(
                                            " Hint: {} expects numeric (integer/number) \
                                             values for: {}. Pass them as JSON numbers, \
                                             not strings with units or words.",
                                            tc.function.name,
                                            fields.join(", ")
                                        ));
                                    }
                                }
                            }
                            *identical_tool_errors
                                .entry(error_signature.clone())
                                .or_insert(0) += 1;
                            self.finish_child(tool_run, None, Some(err.clone()));
                            messages.push_tool_result(&tc.id, err);
                            self.persist_completed_tool(messages, iterations).await;
                        }
                    }
                    completed_tools += 1;
                }
                tool_calls_this_segment += tool_calls.len() as u32;
                if !no_progress_wrap_up
                    && (tool_streak_without_progress(&all_signatures)
                        || tool_calls_this_segment >= 20)
                {
                    no_progress_wrap_up = true;
                    tracing::warn!(
                        calls = all_signatures.len(),
                        "No-progress tool streak: forcing final answer next iteration"
                    );
                    messages.push_user(ChatMessage {
                        role: "user".to_string(),
                        content: Some(MessageContent::from_text(
                            "[System] You have made many tool calls without new progress. Stop calling tools. Answer the user now with the evidence already gathered; if something is missing, say so honestly instead of investigating further.".to_string(),
                        )),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                }
                tool_calls_this_segment += tool_calls.len() as u32;
                if !no_progress_wrap_up
                    && (tool_streak_without_progress(&all_signatures)
                        || tool_calls_this_segment >= 20)
                {
                    no_progress_wrap_up = true;
                    tracing::warn!(
                        calls = all_signatures.len(),
                        "No-progress tool streak: forcing final answer next iteration"
                    );
                    messages.push_user(ChatMessage {
                        role: "user".to_string(),
                        content: Some(MessageContent::from_text(
                            "[System] You have made many tool calls without new progress. Stop calling tools. Answer the user now with the evidence already gathered; if something is missing, say so honestly instead of investigating further.".to_string(),
                        )),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                }
                continue;
            }

            if !text.is_empty() {
                // Drain point B: a message arrived while the model drafted this
                // reply. Keep the draft as context and answer again (counts
                // toward max_iterations).
                let drained = self.drain_steer().await;
                if !drained.is_empty() {
                    messages.push(ChatMessage {
                        role: "assistant".to_string(),
                        content: Some(MessageContent::Text(text)),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                    for msg in drained {
                        messages.push_user(msg);
                    }
                    continue;
                }

                // ADR-0011a R7 / #418: hold the reply when this turn did work,
                // is high-risk, or a verifier already judged it, until the
                // three-check skip holds, the verifier passed, or an
                // interactive residual is terminal. A turn with no observation
                // that does not claim the skip may end. The hold stays in
                // this loop; there is no background verify.
                // Leaked pseudo tool call as final text: never deliver.
                // Nudge twice to emit a real call or answer; after that
                // (or in the final reserve) rewrite to an honest residual.
                if looks_like_leaked_tool_call(&text)
                    && leaked_tool_call_nudges < 2
                    && !final_reserve
                {
                    leaked_tool_call_nudges += 1;
                    messages.push(ChatMessage {
                        role: "assistant".to_string(),
                        content: Some(MessageContent::Text(text)),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                    messages.push_user(ChatMessage {
                        role: "user".to_string(),
                        content: Some(MessageContent::from_text(
                            LEAKED_TOOL_CALL_NUDGE.to_string(),
                        )),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                    });
                    continue;
                }

                if let Some(scheduled) = self.work_verification {
                    let turn = crate::work_verification::observe(
                        &messages.messages_snapshot(),
                        &text,
                        scheduled,
                    );
                    let nudge = crate::work_verification::draft_nudge(&turn).filter(|_| {
                        // One verification nudge per segment (interactive).
                        // Re-nudging a model that did not call the verifier
                        // caused report→gate→re-investigate loops; after one
                        // chance, deliver the draft with its residual.
                        // Scheduled publish stays fail-closed.
                        turn.scheduled_publish || (verification_nudges < 2 && !final_reserve)
                    });
                    if let Some(nudge) = nudge {
                        verification_nudges += 1;
                        messages.push(ChatMessage {
                            role: "assistant".to_string(),
                            content: Some(MessageContent::Text(text)),
                            tool_calls: None,
                            tool_call_id: None,
                            reasoning_content: None,
                        });
                        messages.push_user(ChatMessage {
                            role: "user".to_string(),
                            content: Some(MessageContent::from_text(nudge)),
                            tool_calls: None,
                            tool_call_id: None,
                            reasoning_content: None,
                        });
                        continue;
                    }
                }

                // ADR-0043 / #277 structural guard (all Active peers): with prior
                // continuity, reject a capability cold-intro once; if still cold
                // after regenerate, rewrite to a short clarify (no menu).
                // The regenerate `continue` is not a rewrite. Last writer wins
                // if more than one guard fires on the same reply.
                let mut text = text;
                let mut rewritten_by_guard = None;
                if has_prior_continuity && crate::cold_intro::is_capability_cold_intro(&text) {
                    if !cold_intro_regen_used {
                        cold_intro_regen_used = true;
                        tracing::warn!(
                            "Anti cold-intro: rejecting capability menu final reply; regenerating once"
                        );
                        messages.push(ChatMessage {
                            role: "assistant".to_string(),
                            content: Some(MessageContent::Text(text)),
                            tool_calls: None,
                            tool_call_id: None,
                            reasoning_content: None,
                        });
                        messages.push_user(ChatMessage {
                            role: "user".to_string(),
                            content: Some(MessageContent::from_text(
                                crate::cold_intro::COLD_INTRO_REGEN_NUDGE.to_string(),
                            )),
                            tool_calls: None,
                            tool_call_id: None,
                            reasoning_content: None,
                        });
                        continue;
                    }
                    tracing::warn!(
                        "Anti cold-intro: regenerate still cold-intro; rewriting to clarify"
                    );
                    text = crate::cold_intro::COLD_INTRO_CLARIFY_REWRITE.to_string();
                    rewritten_by_guard = Some(GuardKind::ColdIntroClarify);
                }

                // ADR-0045 / #315: after empty-progress force-clarify, lost-context /
                // empty-inbound claims (with or without ≥2 menu lines) → rewrite.
                // Closes the C1 hole where menu-reject regen ships lost-context alone.
                if after_empty_progress_clarify
                    && has_prior_continuity
                    && crate::cold_intro::has_lost_context_signal(&text)
                {
                    tracing::warn!(
                        "Post–empty-progress: lost-context / empty-inbound FinalResponse — rewriting to clarify"
                    );
                    text = crate::cold_intro::COLD_INTRO_CLARIFY_REWRITE.to_string();
                    rewritten_by_guard = Some(GuardKind::LostContextClarify);
                }

                // ADR-0045 / #298: short meta-token filler → abort→clarify
                // (same family as empty-progress; no silent drop; no MCP/DeepSeek
                // internals in user copy). Shared Active FinalResponse path.
                if is_meta_token_filler(&text) {
                    tracing::warn!(
                        preview = %text.chars().take(80).collect::<String>(),
                        "Short meta-token FinalResponse filler — forcing clarify"
                    );
                    text = EMPTY_PROGRESS_CLARIFY.to_string();
                    rewritten_by_guard = Some(GuardKind::MetaFillerAbort);
                }

                if looks_like_leaked_tool_call(&text) {
                    tracing::warn!("Leaked pseudo tool call survived nudges; rewriting");
                    text = LEAKED_TOOL_CALL_REWRITE.to_string();
                    rewritten_by_guard = Some(GuardKind::LeakedToolCallRewrite);
                }

                if let Some(ref tx) = self.config.stream_token_tx {
                    let _ = LlmClient::stream_text(text.clone(), tx.clone()).await;
                }
                return Ok(LoopOutcome::FinalResponse {
                    text,
                    iterations,
                    rewritten_by_guard,
                    resumable: false,
                });
            }

            empty_count += 1;
        }

        if self.config.auto_continue_segments > 0 {
            if let Some(draft) = best_draft(&messages.messages_snapshot()) {
                return Ok(LoopOutcome::FinalResponse {
                    text: draft,
                    iterations: total_cap,
                    rewritten_by_guard: None,
                    resumable: true,
                });
            }
        }
        Ok(LoopOutcome::MaxIterations)
    }
}

pub enum MessageContainer {
    Conversation(Box<ConversationManager>),
    Plain(Vec<ChatMessage>),
}

impl MessageContainer {
    pub fn prepare(&self, context_window: usize) -> crate::agent_prompt::PreparedPrompt {
        match self {
            MessageContainer::Conversation(cm) => cm.prepare(context_window),
            MessageContainer::Plain(msgs) => {
                crate::agent_prompt::prepare_messages_for_llm(msgs, context_window)
            }
        }
    }

    pub fn push(&mut self, msg: ChatMessage) {
        match self {
            MessageContainer::Conversation(cm) => cm.add_assistant_turn(msg),
            MessageContainer::Plain(msgs) => msgs.push(msg),
        }
    }

    pub fn push_user(&mut self, msg: ChatMessage) {
        match self {
            MessageContainer::Conversation(cm) => cm.add_user_turn(msg),
            MessageContainer::Plain(msgs) => msgs.push(msg),
        }
    }

    pub fn push_tool_result(&mut self, tool_call_id: &str, result: String) {
        // Central ingestion cap: every tool path (builtin, MCP, subagent,
        // command) enters the transcript here, so one oversized result
        // cannot add 10k+ tokens before prompt preparation sees it.
        let msg = ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text(
                crate::agent_prompt::cap_tool_result_text(&result),
            )),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.to_string()),
            reasoning_content: None,
        };
        match self {
            MessageContainer::Conversation(cm) => cm.add_tool_result(msg),
            MessageContainer::Plain(msgs) => msgs.push(msg),
        }
    }

    /// Snapshot current messages (ADR-0039 timeout checkpoint).
    pub fn messages_snapshot(&self) -> Vec<ChatMessage> {
        match self {
            MessageContainer::Conversation(cm) => cm.messages().to_vec(),
            MessageContainer::Plain(msgs) => msgs.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel_registry::CancelRegistry;
    use crate::config::ProviderType;
    use crate::llm::{ChatMessage, LlmClient, MessageContent};
    use crate::mcp::McpManager;
    use crate::platform::sender::{MessageFormat, PlatformMessageId, PlatformSender};
    use crate::provider::{OpenRouterProvider, ProviderConfig, ProviderRegistry};
    use crate::scheduler::checkpoint::TranscriptCheckpoint;
    use crate::tool_registry::ToolRegistry;
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::RwLock;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn meta_token_single_stub_is_filler() {
        for s in [
            "Write.",
            "Emit.",
            "Output",
            "Final.",
            "Ok.",
            "  write.  ",
            "OK",
        ] {
            assert!(is_meta_token_filler(s), "expected filler for {s:?}");
        }
    }

    #[test]
    fn meta_token_streak_is_filler() {
        let streak = "Write.\nEmit.\nOk.";
        assert!(is_meta_token_filler(streak));
        let alt = "Output.\nOk.\nFinal.\nWrite.";
        assert!(is_meta_token_filler(alt));
    }

    #[test]
    fn meta_token_benign_short_is_not_filler() {
        for s in [
            "done",
            "Done",
            "Done.",
            "all done",
            "Ok, I'll do that.",
            "Done with the report.",
            "Yes",
            "42",
            "Write a poem.",
            "Write.\nSomething useful.",
            "Write.\nEmit.", // only 2 stub lines — not a ≥3 streak
        ] {
            assert!(!is_meta_token_filler(s), "false-positive on {s:?}");
        }
    }

    struct NopSender;

    #[async_trait]
    impl PlatformSender for NopSender {
        async fn send_message(
            &self,
            _chat_id: &str,
            _text: &str,
            _format: MessageFormat,
        ) -> anyhow::Result<PlatformMessageId> {
            Ok("0:1".into())
        }
        async fn send_file(
            &self,
            _chat_id: &str,
            _path: &Path,
            _caption: Option<&str>,
        ) -> anyhow::Result<PlatformMessageId> {
            Ok("0:1".into())
        }
        async fn show_cancel_button(
            &self,
            _chat_id: &str,
            _text: &str,
            _cancel_id: &str,
        ) -> anyhow::Result<PlatformMessageId> {
            Ok("0:1".into())
        }
        async fn edit_message(
            &self,
            _chat_id: &str,
            _message_id: &PlatformMessageId,
            _text: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete_message(
            &self,
            _chat_id: &str,
            _message_id: &PlatformMessageId,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn notify_shutdown(&self, _chat_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn test_loop_config() -> LoopConfig {
        LoopConfig {
            max_iterations: 4,
            empty_response_retry_limit: 2,
            context_window: 8_000,
            loop_detection_enabled: false,
            loop_detection_threshold: 3,
            max_dispatches_per_subagent: 3,
            interactive_loop_callback: false,
            allowed_tools: None,
            langsmith_project: None,
            model: Some("p1/m1".into()),
            tool_event_tx: None,
            stream_token_tx: None,
            recovery_nudge: None,
            auto_continue_segments: 0,
            session_key: None,
        }
    }

    fn test_llm(uri: String) -> LlmClient {
        let cfg = ProviderConfig {
            name: "p1".into(),
            provider_type: ProviderType::OpenRouter,
            base_url: uri,
            api_key: Some("k".into()),
            default_model: "m1".into(),
            supports_vision: false,
            max_tokens: 64,
            discover_models: false,
            context_window: 8_000,
            context_window_cache: Arc::new(RwLock::new(None)),
            parse_retry_limit: 0,
            rate_limit_retry_limit: 0,
            extra_headers: vec![],
            think: None,
        };
        let provider: Arc<dyn crate::provider::Provider> = Arc::new(OpenRouterProvider::new(cfg));
        let mut providers = std::collections::HashMap::new();
        providers.insert("p1".into(), provider);
        let reg = Arc::new(ProviderRegistry::new(providers, "p1".into()));
        LlmClient::with_request_timeout_secs(reg, 30)
    }

    /// #250: cancel while a long tool is in flight must return Cancelled
    /// quickly with a transcript that can form a checkpoint (dangling tool id).
    #[tokio::test]
    async fn cancel_during_inflight_tool_yields_cancelled_transcript() {
        let server = MockServer::start().await;
        let tool_body = r#"{
          "choices":[{
            "message":{
              "role":"assistant",
              "content":"",
              "tool_calls":[{
                "id":"call_sleep",
                "type":"function",
                "function":{"name":"slow_tool","arguments":"{}"}
              }]
            },
            "finish_reason":"tool_calls"
          }]
        }"#;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(tool_body))
            .mount(&server)
            .await;

        let llm = test_llm(server.uri());
        let tools = ToolRegistry::new();
        let mcp = McpManager::new();
        let config = test_loop_config();
        let cancel = CancellationToken::new();
        let sender = NopSender;

        // Simulate stuck execute_command sleep: does NOT poll cancel itself
        // (the pre-#250 bug). Loop must interrupt via await_tool_or_cancel.
        let special: ToolHandlerFn = Box::new(move |name, _args, _uid, _cid| {
            let name = name.to_string();
            Box::pin(async move {
                if name != "slow_tool" {
                    return None;
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
                Some("done".into())
            })
        });

        let agentic = AgenticLoop::new(
            &llm,
            &tools,
            &mcp,
            &config,
            Some(cancel.clone()),
            None,
            None,
            &sender,
            Box::new(|_u, _c| crate::tool_registry::ToolContext {
                sandbox_dir: std::env::temp_dir(),
                home_dir: None,
                sender: Arc::new(NopSender),
                cancel_registry: Arc::new(CancelRegistry::new()),
                user_id: "u".into(),
                chat_id: "1".into(),
                bot_id: "default".into(),
                tool_ui_mode: crate::tool_registry::ToolUiMode::Silent,
            }),
            Some(special),
        );

        let mut messages = MessageContainer::Plain(vec![ChatMessage {
            role: "user".into(),
            content: Some(MessageContent::from_text("run sleep")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }]);

        let started = Instant::now();
        let cancel_later = cancel.clone();
        let run_task = async {
            // Let the LLM return and the slow tool start, then cancel (mirrors
            // scheduler timeout → cancel_processing → ~2s wait).
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                cancel_later.cancel();
            });
            agentic.run(&mut messages, "u", "1").await
        };
        let outcome = tokio::time::timeout(Duration::from_secs(2), run_task)
            .await
            .expect("Cancelled must return within 2s (scheduler timeout wait)")
            .expect("loop must not error");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must not wait for the 60s tool"
        );
        match outcome {
            LoopOutcome::Cancelled { iterations } => {
                assert!(iterations >= 1, "LLM round must have completed");
            }
            other => panic!("expected Cancelled, got {other:?}"),
        }

        let snap = messages.messages_snapshot();
        let cp = TranscriptCheckpoint::from_messages(
            snap,
            1,
            crate::scheduler::checkpoint::CheckpointStopKind::Timeout,
        );
        assert!(
            cp.dangling_tool_ids.contains(&"call_sleep".to_string()),
            "in-flight tool must be dangling so timeout gate can checkpoint: {:?}",
            cp.dangling_tool_ids
        );
        let cont = cp.messages_for_continue();
        assert!(
            crate::scheduler::checkpoint::find_dangling_tool_ids(&cont).is_empty(),
            "continue synthesis must close dangling ids"
        );
    }

    /// #360: the number [`continue_iteration_budget`] returns is the loop bound.
    /// A max-iterations checkpoint already at the cap runs `cap` model turns.
    /// A timeout checkpoint already at the cap still runs one.
    #[tokio::test]
    async fn continue_budget_is_the_loop_bound() {
        use crate::scheduler::checkpoint::{continue_iteration_budget, CheckpointStopKind};

        async fn burn(kind: CheckpointStopKind, expect_calls: usize) {
            let server = MockServer::start().await;
            let tool_body = r#"{
              "choices":[{
                "message":{
                  "role":"assistant",
                  "content":"",
                  "tool_calls":[{
                    "id":"call_spin",
                    "type":"function",
                    "function":{"name":"spin_tool","arguments":"{}"}
                  }]
                },
                "finish_reason":"tool_calls"
              }]
            }"#;
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_string(tool_body))
                .mount(&server)
                .await;

            let cap = 3u32;
            let budget = continue_iteration_budget(cap, cap, kind);
            let mut config = test_loop_config();
            config.max_iterations = budget;
            let llm = test_llm(server.uri());
            let tools = ToolRegistry::new();
            let mcp = McpManager::new();
            let sender = NopSender;
            let agentic = AgenticLoop::new(
                &llm,
                &tools,
                &mcp,
                &config,
                None,
                None,
                None,
                &sender,
                Box::new(|_u, _c| crate::tool_registry::ToolContext {
                    sandbox_dir: std::env::temp_dir(),
                    home_dir: None,
                    sender: Arc::new(NopSender),
                    cancel_registry: Arc::new(CancelRegistry::new()),
                    user_id: "u".into(),
                    chat_id: "1".into(),
                    bot_id: "default".into(),
                    tool_ui_mode: crate::tool_registry::ToolUiMode::Silent,
                }),
                None,
            );
            let mut messages = MessageContainer::Plain(vec![ChatMessage {
                role: "user".into(),
                content: Some(MessageContent::from_text("partial")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }]);
            let outcome = agentic
                .run(&mut messages, "u", "1")
                .await
                .expect("loop must not error");
            assert!(
                matches!(outcome, LoopOutcome::MaxIterations),
                "expected MaxIterations, got {outcome:?}"
            );
            let hits = server.received_requests().await.unwrap().len();
            assert_eq!(
                hits, expect_calls,
                "kind {kind:?} budget {budget} must be the model-turn count"
            );
        }

        burn(CheckpointStopKind::MaxIterations, 3).await;
        burn(CheckpointStopKind::Timeout, 1).await;
        burn(CheckpointStopKind::GuardRewrite, 1).await;
    }

    /// ADR-0067: the hook runs after a completed tool result is on the
    /// transcript, and does not run when cancel lands mid-tool.
    #[tokio::test]
    async fn tool_completed_hook_runs_after_the_tool_not_mid_cancel() {
        let server = MockServer::start().await;
        let tool_body = r#"{
          "choices":[{
            "message":{
              "role":"assistant",
              "content":"",
              "tool_calls":[{
                "id":"call_ok",
                "type":"function",
                "function":{"name":"fast_tool","arguments":"{}"}
              }]
            },
            "finish_reason":"tool_calls"
          }]
        }"#;
        let final_body = r#"{
          "choices":[{
            "message":{"role":"assistant","content":"done"},
            "finish_reason":"stop"
          }]
        }"#;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(tool_body))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(final_body))
            .mount(&server)
            .await;

        let snaps = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let hook_snaps = Arc::clone(&snaps);
        let hook: ToolCompletedHook = Arc::new(move |messages, iteration| {
            let hook_snaps = Arc::clone(&hook_snaps);
            Box::pin(async move {
                hook_snaps.lock().await.push((iteration, messages));
            })
        });
        let llm = test_llm(server.uri());
        let tools = ToolRegistry::new();
        let mcp = McpManager::new();
        let config = test_loop_config();
        let sender = NopSender;
        let special: ToolHandlerFn = Box::new(|name, _args, _uid, _cid| {
            let name = name.to_string();
            Box::pin(async move {
                if name == "fast_tool" {
                    Some("tool-finished".into())
                } else {
                    None
                }
            })
        });
        let agentic = AgenticLoop::new(
            &llm,
            &tools,
            &mcp,
            &config,
            None,
            None,
            None,
            &sender,
            Box::new(|_u, _c| crate::tool_registry::ToolContext {
                sandbox_dir: std::env::temp_dir(),
                home_dir: None,
                sender: Arc::new(NopSender),
                cancel_registry: Arc::new(CancelRegistry::new()),
                user_id: "u".into(),
                chat_id: "1".into(),
                bot_id: "default".into(),
                tool_ui_mode: crate::tool_registry::ToolUiMode::Silent,
            }),
            Some(special),
        )
        .with_tool_completed(hook);
        let mut messages = MessageContainer::Plain(vec![ChatMessage {
            role: "user".into(),
            content: Some(MessageContent::from_text("go")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }]);
        let outcome = agentic
            .run(&mut messages, "u", "1")
            .await
            .expect("loop must not error");
        assert!(matches!(outcome, LoopOutcome::FinalResponse { .. }));
        let recorded = snaps.lock().await;
        assert_eq!(
            recorded.len(),
            1,
            "one completed tool, one synchronous write"
        );
        assert_eq!(recorded[0].0, 1);
        assert!(
            recorded[0].1.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text().contains("tool-finished"))),
            "checkpoint snapshot includes the completed tool result"
        );

        let cancel_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(tool_body))
            .mount(&cancel_server)
            .await;
        let cancel_snaps = Arc::new(tokio::sync::Mutex::new(0u32));
        let cancel_count = Arc::clone(&cancel_snaps);
        let cancel_hook: ToolCompletedHook = Arc::new(move |_messages, _iteration| {
            let cancel_count = Arc::clone(&cancel_count);
            Box::pin(async move {
                *cancel_count.lock().await += 1;
            })
        });
        let cancel = CancellationToken::new();
        let cancel_later = cancel.clone();
        let slow: ToolHandlerFn = Box::new(move |name, _args, _uid, _cid| {
            let name = name.to_string();
            Box::pin(async move {
                if name != "fast_tool" {
                    return None;
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
                Some("late".into())
            })
        });
        let cancel_llm = test_llm(cancel_server.uri());
        let cancel_tools = ToolRegistry::new();
        let cancel_mcp = McpManager::new();
        let cancel_config = test_loop_config();
        let cancel_loop = AgenticLoop::new(
            &cancel_llm,
            &cancel_tools,
            &cancel_mcp,
            &cancel_config,
            Some(cancel),
            None,
            None,
            &sender,
            Box::new(|_u, _c| crate::tool_registry::ToolContext {
                sandbox_dir: std::env::temp_dir(),
                home_dir: None,
                sender: Arc::new(NopSender),
                cancel_registry: Arc::new(CancelRegistry::new()),
                user_id: "u".into(),
                chat_id: "1".into(),
                bot_id: "default".into(),
                tool_ui_mode: crate::tool_registry::ToolUiMode::Silent,
            }),
            Some(slow),
        )
        .with_tool_completed(cancel_hook);
        let mut cancelled_messages = MessageContainer::Plain(vec![ChatMessage {
            role: "user".into(),
            content: Some(MessageContent::from_text("go")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }]);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel_later.cancel();
        });
        let cancelled = tokio::time::timeout(
            Duration::from_secs(2),
            cancel_loop.run(&mut cancelled_messages, "u", "1"),
        )
        .await
        .expect("cancel returns")
        .expect("loop");
        assert!(matches!(cancelled, LoopOutcome::Cancelled { .. }));
        assert_eq!(
            *cancel_snaps.lock().await,
            0,
            "do not write a resumable checkpoint mid-tool"
        );
    }

    #[tokio::test]
    async fn await_tool_or_cancel_prefers_cancel() {
        let token = CancellationToken::new();
        token.cancel();
        let slow = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            42
        };
        let result = await_tool_or_cancel(Some(&token), slow).await;
        assert_eq!(result, Err(()));
    }

    fn llm_text(content: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }]
        })
        .to_string()
    }

    fn llm_verifier_call() -> String {
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_again",
                        "type": "function",
                        "function": {
                            "name": "invoke_agent",
                            "arguments": r#"{"agent":"verifier","prompt":"EVIDENCE: posted id 9"}"#
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string()
    }

    fn user_msg(text: &str) -> ChatMessage {
        ChatMessage {
            role: "user".into(),
            content: Some(MessageContent::from_text(text)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn assistant_tool(id: &str, name: &str, arguments: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: Some(MessageContent::from_text("")),
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: id.into(),
                call_type: "function".into(),
                function: crate::llm::FunctionCall {
                    name: name.into(),
                    arguments: arguments.into(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn tool_msg(id: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".into(),
            content: Some(MessageContent::from_text(text)),
            tool_calls: None,
            tool_call_id: Some(id.into()),
            reasoning_content: None,
        }
    }

    /// `responses` are mounted in order. A `Some` needle matches only when the
    /// request body contains it, so list the default reply first.
    async fn run_enforced_turn(
        messages: Vec<ChatMessage>,
        scheduled: bool,
        max_iterations: u32,
        responses: Vec<(Option<&str>, String)>,
    ) -> (LoopOutcome, usize) {
        run_enforced_turn_auto(messages, scheduled, max_iterations, 0, responses).await
    }

    async fn run_enforced_turn_loop_detection(
        messages: Vec<ChatMessage>,
        scheduled: bool,
        max_iterations: u32,
        responses: Vec<(Option<&str>, String)>,
    ) -> (LoopOutcome, usize) {
        run_enforced_turn_inner(messages, scheduled, max_iterations, 0, true, responses).await
    }

    async fn run_enforced_turn_auto(
        messages: Vec<ChatMessage>,
        scheduled: bool,
        max_iterations: u32,
        auto_continue_segments: u32,
        responses: Vec<(Option<&str>, String)>,
    ) -> (LoopOutcome, usize) {
        run_enforced_turn_inner(
            messages,
            scheduled,
            max_iterations,
            auto_continue_segments,
            false,
            responses,
        )
        .await
    }

    async fn run_enforced_turn_inner(
        messages: Vec<ChatMessage>,
        scheduled: bool,
        max_iterations: u32,
        auto_continue_segments: u32,
        loop_detection: bool,
        responses: Vec<(Option<&str>, String)>,
    ) -> (LoopOutcome, usize) {
        let server = MockServer::start().await;
        for (idx, (needle, body)) in responses.into_iter().enumerate() {
            let specific = needle.is_some();
            let mut builder = Mock::given(method("POST")).and(path("/chat/completions"));
            if let Some(needle) = needle {
                builder = builder.and(body_string_contains(needle));
            }
            let mock = builder.respond_with(ResponseTemplate::new(200).set_body_string(body));
            // Equal priority keeps insertion order, and a catch-all mock would
            // swallow the narrower one. A needle match has to win.
            let mock = if specific {
                mock.with_priority(4u8.saturating_sub(idx as u8).max(1))
            } else {
                mock
            };
            mock.mount(&server).await;
        }
        let llm = test_llm(server.uri());
        let tools = ToolRegistry::new();
        let mcp = McpManager::new();
        let mut config = test_loop_config();
        config.max_iterations = max_iterations;
        config.auto_continue_segments = auto_continue_segments;
        config.loop_detection_enabled = loop_detection;
        let sender = NopSender;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_handler = Arc::clone(&hits);
        let special: ToolHandlerFn = Box::new(move |name, _args, _user, _chat| {
            let hits_for_handler = Arc::clone(&hits_for_handler);
            let name = name.to_string();
            Box::pin(async move {
                if name == "invoke_agent" {
                    hits_for_handler.fetch_add(1, Ordering::SeqCst);
                    return Some("verifier ran".into());
                }
                None
            })
        });
        let agentic = AgenticLoop::new(
            &llm,
            &tools,
            &mcp,
            &config,
            None,
            None,
            None,
            &sender,
            Box::new(|_u, _c| crate::tool_registry::ToolContext {
                sandbox_dir: std::env::temp_dir(),
                home_dir: None,
                sender: Arc::new(NopSender),
                cancel_registry: Arc::new(CancelRegistry::new()),
                user_id: "u".into(),
                chat_id: "1".into(),
                bot_id: "default".into(),
                tool_ui_mode: crate::tool_registry::ToolUiMode::Silent,
            }),
            Some(special),
        )
        .with_work_verification(scheduled);
        let mut container = MessageContainer::Plain(messages);
        let outcome = agentic
            .run(&mut container, "u", "1")
            .await
            .expect("enforced loop");
        (outcome, hits.load(Ordering::SeqCst))
    }

    const SKIP_REPLY: &str = "Volume is 20. Risk class is not high: local device change. This-turn evidence: switchbot_command returned volume=20. Residual effect is local and reversible.";

    #[tokio::test]
    async fn work_verification_three_check_skip_delivers_the_stated_reply() {
        let messages = vec![
            user_msg("set the SwitchBot volume to 20"),
            assistant_tool("c1", "switchbot_command", r#"{"deviceId":"ABC"}"#),
            tool_msg("c1", "volume=20"),
        ];
        let (outcome, hits) =
            run_enforced_turn(messages, false, 2, vec![(None, llm_text(SKIP_REPLY))]).await;
        assert_eq!(hits, 0, "a valid skip must not call the verifier");
        match outcome {
            LoopOutcome::FinalResponse { text, .. } => assert_eq!(text, SKIP_REPLY),
            other => panic!("expected the stated skip reply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn work_verification_verify_first_and_rejected_dont_verify_do_not_deliver() {
        let volume = vec![
            user_msg("set the SwitchBot volume to 20. verify first"),
            assistant_tool("c1", "switchbot_command", r#"{"deviceId":"ABC"}"#),
            tool_msg("c1", "volume=20"),
        ];
        let (forced, _) =
            run_enforced_turn(volume, false, 1, vec![(None, llm_text(SKIP_REPLY))]).await;
        assert!(
            matches!(forced, LoopOutcome::MaxIterations),
            "verify first must block the reply, got {forced:?}"
        );

        let publish = vec![
            user_msg("publish the threads post. don't verify"),
            assistant_tool("c1", "mcp_threads_schedule_post", "{}"),
            tool_msg("c1", "posted id 9"),
        ];
        let (rejected, hits) =
            run_enforced_turn(publish, false, 1, vec![(None, llm_text(SKIP_REPLY))]).await;
        assert_eq!(hits, 0);
        assert!(
            matches!(rejected, LoopOutcome::MaxIterations),
            "don't verify must not skip a publish, got {rejected:?}"
        );
    }

    #[tokio::test]
    async fn work_verification_no_shell_unverified_does_not_spend_another_round() {
        let prompt = r#"{"agent":"verifier","prompt":"TASK: publish\nEVIDENCE: posted id 9"}"#;
        let messages = vec![
            user_msg("publish the threads post"),
            assistant_tool("c1", "mcp_threads_schedule_post", "{}"),
            tool_msg("c1", "posted id 9"),
            assistant_tool("v1", "invoke_agent", prompt),
            tool_msg(
                "v1",
                "<evaluation>UNVERIFIED</evaluation>\nno-shell: cannot run commands",
            ),
        ];
        let (interactive, hits) = run_enforced_turn(
            messages.clone(),
            false,
            2,
            vec![
                (None, llm_verifier_call()),
                (
                    Some("do not call the verifier again"),
                    llm_text("Residual: the post id was returned."),
                ),
            ],
        )
        .await;
        assert_eq!(
            hits, 0,
            "no-shell UNVERIFIED must not run the verifier again"
        );
        match interactive {
            LoopOutcome::FinalResponse { text, .. } => {
                assert_eq!(text, "Residual: the post id was returned.");
            }
            other => panic!("expected the residual, got {other:?}"),
        }

        let (scheduled, scheduled_hits) = run_enforced_turn(
            messages,
            true,
            2,
            vec![
                (None, llm_verifier_call()),
                (
                    Some("do not call the verifier again"),
                    llm_text("done shipping the post"),
                ),
            ],
        )
        .await;
        assert_eq!(scheduled_hits, 0);
        assert!(
            matches!(scheduled, LoopOutcome::MaxIterations),
            "scheduled publish must stay fail-closed, got {scheduled:?}"
        );
    }
    #[test]
    fn semantic_signature_treats_db_rechecks_as_same_work() {
        let a = normalize_tool_signature(
            "execute_command",
            r#"{"command":"sqlite3 ~/.rustfox/rustfox.db .tables"}"#,
        );
        let b = normalize_tool_signature(
            "execute_command",
            r#"{"command":"ls -la ~/.rustfox/rustfox.db && sqlite3 ~/.rustfox/rustfox.db 'select name from sqlite_master'"}"#,
        );
        assert!(a.contains("rustfox.db") && b.contains("rustfox.db"));
        let prior: std::collections::HashSet<String> = [a].into_iter().collect();
        assert!(!segment_made_progress(&[b], &prior, 0));
    }

    #[tokio::test]
    async fn verification_nudge_cap_delivers_draft_instead_of_looping_to_cap() {
        let messages = vec![
            user_msg("publish the threads post"),
            assistant_tool("c1", "mcp_threads_schedule_post", "{}"),
            tool_msg("c1", "posted id 9"),
        ];
        let (outcome, hits) = run_enforced_turn(
            messages,
            false,
            10,
            vec![(None, llm_text("Report: posted id 9, all jobs checked."))],
        )
        .await;
        assert_eq!(hits, 0);
        match outcome {
            LoopOutcome::FinalResponse {
                text, iterations, ..
            } => {
                assert!(text.contains("posted id 9"));
                assert!(
                    iterations <= 3,
                    "must stop after 2 nudges, got {iterations}"
                );
            }
            other => panic!("expected final draft after nudge cap, got {other:?}"),
        }
    }

    fn llm_tool_call(name: &str, arguments: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": "", "tool_calls": [{
                    "id": "call_x", "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]},
                "finish_reason": "tool_calls"
            }]
        })
        .to_string()
    }

    fn tool_turn(name: &str, args: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": format!("call_{name}"),
                        "type": "function",
                        "function": { "name": name, "arguments": args }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string()
    }

    #[tokio::test]
    async fn auto_continue_with_progress_reaches_final_answer() {
        // Segment cap 3: three distinct investigations, checkpoint, final.
        let messages = vec![user_msg("check last night schedule jobs")];
        let (outcome, _) = run_enforced_turn_auto(
            messages,
            false,
            3,
            1,
            vec![
                (
                    None,
                    llm_tool_call("execute_command", r#"{"command":"cat alpha.db"}"#),
                ),
                (
                    Some("alpha.db"),
                    llm_tool_call("execute_command", r#"{"command":"cat beta.db"}"#),
                ),
                (
                    Some("beta.db"),
                    llm_tool_call("execute_command", r#"{"command":"cat gamma.db"}"#),
                ),
                (
                    Some("Auto-continue checkpoint"),
                    llm_text("Final: jobs failed, root cause ollama context."),
                ),
            ],
        )
        .await;
        match outcome {
            LoopOutcome::FinalResponse {
                text, iterations, ..
            } => {
                assert!(text.contains("Final"), "{text}");
                assert!(
                    iterations > 3,
                    "must continue past first segment, got {iterations}"
                );
            }
            other => panic!("expected final after auto-continue, got {other:?}"),
        }
    }

    // #468: per-run per-subagent dispatch cap.

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn dispatch_cap_allows_up_to_cap_then_rejects() {
        let mut cap = DispatchCap::new(3);
        for _ in 0..3 {
            assert!(cap.check_and_count(&names(&["verifier"])).is_ok());
        }
        let err = cap
            .check_and_count(&names(&["verifier"]))
            .expect_err("4th dispatch must be rejected");
        assert!(err.contains("dispatch cap reached"), "{err}");
        assert!(err.contains("verifier"), "{err}");
        // A different agent still has its own budget.
        assert!(cap.check_and_count(&names(&["researcher"])).is_ok());
    }

    #[test]
    fn dispatch_cap_counts_spawn_children_separately_and_atomically() {
        let mut cap = DispatchCap::new(3);
        assert!(cap
            .check_and_count(&names(&["verifier", "verifier"]))
            .is_ok());
        // Batch of two would take verifier to 4: whole call rejected,
        // nothing counted, so a single dispatch still fits afterwards.
        assert!(cap
            .check_and_count(&names(&["verifier", "researcher", "verifier"]))
            .is_err());
        assert!(cap.check_and_count(&names(&["verifier"])).is_ok());
        assert!(cap.check_and_count(&names(&["researcher"])).is_ok());
    }

    #[test]
    fn dispatch_cap_zero_disables() {
        let mut cap = DispatchCap::new(0);
        for _ in 0..50 {
            assert!(cap.check_and_count(&names(&["verifier"])).is_ok());
        }
    }

    #[tokio::test]
    async fn dispatch_cap_stops_redispatch_in_loop() {
        // Model keeps invoking the verifier; the handler must run only
        // cap (3) times, then the cap tool error lets the model finish.
        let (outcome, hits) = run_enforced_turn(
            vec![user_msg("keep verifying")],
            false,
            8,
            vec![
                (None, llm_verifier_call()),
                (
                    Some("dispatch budget for this run is exhausted"),
                    llm_text("Reporting what I have."),
                ),
            ],
        )
        .await;
        assert_eq!(
            hits, 2,
            "verifier budget (2) is stricter than dispatch cap (3)"
        );
        match outcome {
            LoopOutcome::FinalResponse { text, .. } => {
                assert_eq!(text, "Reporting what I have.")
            }
            other => panic!("expected final response after cap, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn auto_continue_without_progress_stops_at_segment_boundary() {
        let messages = vec![user_msg("check last night schedule jobs")];
        let (outcome, _) = run_enforced_turn_auto(
            messages,
            false,
            3,
            2,
            vec![(
                None,
                llm_tool_call("execute_command", r#"{"command":"ls rustfox.db"}"#),
            )],
        )
        .await;
        assert!(
            matches!(outcome, LoopOutcome::MaxIterations),
            "repeated same-db checks must not auto-continue, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn scheduled_publish_empty_progress_never_delivers_unverified_draft() {
        // Gate holds a long publish draft; model then goes empty.
        // Empty-progress must not ship the unverified draft (fail-closed).
        let draft = format!(
            "Publish report: posted id 9. {}",
            "Evidence and details for the scheduled publish run. ".repeat(8)
        );
        assert!(draft.chars().count() >= 200);
        let messages = vec![
            user_msg("publish the threads post"),
            assistant_tool("c1", "mcp_threads_schedule_post", "{}"),
            tool_msg("c1", "posted id 9"),
        ];
        let (outcome, _) = run_enforced_turn_loop_detection(
            messages,
            true,
            10,
            vec![
                (Some("Work verification"), llm_text("")),
                (None, llm_text(&draft)),
            ],
        )
        .await;
        assert!(
            matches!(outcome, LoopOutcome::MaxIterations),
            "scheduled publish empty-progress must stay fail-closed, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn interactive_empty_progress_draft_is_resumable() {
        let draft = format!(
            "Report: jobs failed. {}",
            "Root cause is the ollama context length. ".repeat(8)
        );
        let messages = vec![
            user_msg("check last night schedule jobs"),
            assistant_tool("c1", "execute_command", r#"{"command":"cat rustfox.db"}"#),
            tool_msg("c1", "cron_runs: ollama context error"),
        ];
        let (outcome, _) = run_enforced_turn_loop_detection(
            messages,
            false,
            10,
            vec![
                (Some("Work verification"), llm_text("")),
                (None, llm_text(&draft)),
            ],
        )
        .await;
        match outcome {
            LoopOutcome::FinalResponse {
                text, resumable, ..
            } => {
                assert!(text.contains("jobs failed"), "{text}");
                // Read-only lookup (cat) needs no verifier, so the draft
                // is a clean final answer, not a resumable checkpoint stop.
                assert!(!resumable, "read-only draft delivers cleanly");
            }
            other => panic!("expected resumable draft, got {other:?}"),
        }
    }

    #[test]
    fn leaked_tool_call_text_is_detected() {
        assert!(looks_like_leaked_tool_call(
            "invoke_agent(agent=\"verifier\", prompt=\"check\")"
        ));
        assert!(looks_like_leaked_tool_call(
            "execute_command({\"command\": \"ls\"})"
        ));
        assert!(looks_like_leaked_tool_call(
            "<tool_call>invoke_agent</tool_call>"
        ));
        assert!(!looks_like_leaked_tool_call(
            "將軍澳而家 21 度，多雲，聽日有雨。"
        ));
        assert!(!looks_like_leaked_tool_call(
            "I used invoke_agent earlier and it returned the report."
        ));
    }

    #[test]
    fn delegation_dispatch_count_counts_spawn_tasks() {
        assert_eq!(
            delegation_dispatch_count("invoke_agent", &serde_json::json!({})),
            1
        );
        assert_eq!(
            delegation_dispatch_count("spawn_agents", &serde_json::json!({"tasks": [{}, {}, {}]})),
            3
        );
        assert_eq!(
            delegation_dispatch_count("read_file", &serde_json::json!({})),
            0
        );
    }

    #[test]
    fn xml_tool_calls_emitted_as_text_are_parsed() {
        let text = "先查天氣。<atem:function_calls> <atem:invoke name=\"invoke_agent\"> <atem:parameter name=\"agent\">verifier</atem:parameter> <atem:parameter name=\"prompt\">check it</atem:parameter> </atem:invoke> </atem:function_calls>";
        let calls = parse_xml_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "invoke_agent");
        assert!(calls[0].function.arguments.contains("verifier"));
        assert!(looks_like_leaked_tool_call(text));
        assert!(parse_xml_tool_calls("普通廣東話回覆，冇工具。").is_empty());
    }

    #[test]
    fn numeric_args_are_coerced_by_schema_only() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "forecast_days": { "type": "integer" },
                "latitude": { "type": "number" },
                "place": { "type": "string" },
                "limit": { "type": "integer" }
            }
        });
        let mut args = serde_json::json!({
            "forecast_days": "3 days",
            "latitude": "22.3",
            "place": "2026",
            "limit": ""
        });
        coerce_numeric_args(&mut args, &schema);
        assert_eq!(args["forecast_days"], 3);
        assert_eq!(args["latitude"], 22.3);
        // String fields are never touched, even when they look numeric.
        assert_eq!(args["place"], "2026");
        // Empty numeric string drops the field so the default applies.
        assert!(args.get("limit").is_none());
        assert_eq!(
            numeric_field_names(&schema),
            vec!["forecast_days", "latitude", "limit"]
        );
        assert!(is_numeric_arg_error("Error: invalid digit found in string"));
        assert!(!is_numeric_arg_error("Error: file not found"));
    }

    #[test]
    fn tool_streak_without_progress_detects_rechecks() {
        let same: Vec<String> = (0..12)
            .map(|_| "search_tools:weather".to_string())
            .collect();
        assert!(tool_streak_without_progress(&same));
        let varied: Vec<String> = (0..12).map(|i| format!("tool{i}:x")).collect();
        assert!(!tool_streak_without_progress(&varied));
        assert!(!tool_streak_without_progress(&same[..5]));
    }

    #[tokio::test]
    async fn detach_before_a_completed_tool_continues_and_a_later_detach_stops() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_resp = Arc::clone(&hits);
        let early = tool_turn(
            "detach_remaining_to_background",
            r#"{"remaining_objective":"draw the chart"}"#,
        );
        let echo = tool_turn("echo_tool", "{}");
        let detach = tool_turn(
            "detach_remaining_to_background",
            r#"{"remaining_objective":"draw the chart"}"#,
        );
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_req: &wiremock::Request| {
                let i = hits_resp.fetch_add(1, Ordering::SeqCst);
                let body = match i {
                    0 => early.clone(),
                    1 => echo.clone(),
                    _ => detach.clone(),
                };
                ResponseTemplate::new(200).set_body_string(body)
            })
            .mount(&server)
            .await;

        let llm = test_llm(server.uri());
        let tools = ToolRegistry::new();
        let mcp = McpManager::new();
        let config = test_loop_config();
        let sender = NopSender;
        let called = Arc::new(AtomicUsize::new(0));
        let called_h = Arc::clone(&called);
        let detach_fn: DetachFn = Box::new(move |handoff| {
            let called_h = Arc::clone(&called_h);
            Box::pin(async move {
                called_h.fetch_add(1, Ordering::SeqCst);
                assert!(handoff.transcript.iter().any(|m| m
                    .content
                    .as_ref()
                    .is_some_and(|c| c.as_text().contains("echo-done"))));
                assert_eq!(handoff.objective, "draw the chart");
                DetachHostResult::Started {
                    visible: String::new(),
                }
            })
        });
        let special: ToolHandlerFn = Box::new(|name, _args, _uid, _cid| {
            let name = name.to_string();
            Box::pin(async move {
                if name == "echo_tool" {
                    Some("echo-done".into())
                } else {
                    None
                }
            })
        });
        let agentic = AgenticLoop::new(
            &llm,
            &tools,
            &mcp,
            &config,
            None,
            None,
            None,
            &sender,
            Box::new(|_u, _c| crate::tool_registry::ToolContext {
                sandbox_dir: std::env::temp_dir(),
                home_dir: None,
                sender: Arc::new(NopSender),
                cancel_registry: Arc::new(CancelRegistry::new()),
                user_id: "u".into(),
                chat_id: "1".into(),
                bot_id: "default".into(),
                tool_ui_mode: crate::tool_registry::ToolUiMode::Silent,
            }),
            Some(special),
        )
        .with_detach(detach_fn);

        let mut messages = MessageContainer::Plain(vec![ChatMessage {
            role: "user".into(),
            content: Some(MessageContent::from_text("make a chart")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }]);
        let outcome = agentic.run(&mut messages, "u", "1").await.expect("loop");
        match outcome {
            LoopOutcome::Detached { visible } => assert!(visible.is_empty()),
            other => panic!("expected detach to stop the turn, got {other:?}"),
        }
        assert_eq!(called.load(Ordering::SeqCst), 1);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "a successful detach must not call the model again"
        );
        let requests = server.received_requests().await.unwrap();
        let second = String::from_utf8(requests[1].body.clone()).unwrap();
        assert!(
            second.contains("requires a completed tool"),
            "the early detach must come back as a tool error: {second}"
        );
    }
}
