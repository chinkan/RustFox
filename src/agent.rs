use anyhow::{Context, Result};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use serde_json::Value;
use teloxide::types::ChatId;
use teloxide::Bot;

use crate::agent_prompt::PreparedPrompt;
use crate::cancel_registry::{CancelRegistry, CANCEL_SCOPE};
use crate::config::Config;
use crate::langsmith::LangSmithClient;
use crate::llm::{ChatMessage, ContentPart, LlmClient, MessageContent, ToolCall, ToolDefinition};
use crate::mcp::McpManager;
use crate::memory::MemoryStore;
use crate::platform::sender::PlatformSender;
use crate::platform::IncomingMessage;
use crate::scheduler::reminders::{ScheduledTask, ScheduledTaskStore};
use crate::scheduler::Scheduler;
use crate::skills::{format_listed_section, SkillRegistry};
use crate::tool_registry::{ToolContext, ToolRegistry};
use std::collections::HashMap;

/// Mid-run mode determines how a user's message is handled when the agent
/// is already processing a previous turn. `Steer` injects the message into
/// the active run (interrupt the current trajectory). `Queue` stores it for
/// the next run instead.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MidRunMode {
    Steer,
    Queue,
}

impl MidRunMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            MidRunMode::Steer => "steer",
            MidRunMode::Queue => "queue",
        }
    }

    pub fn from_mode_str(s: &str) -> Option<Self> {
        match s {
            "steer" => Some(MidRunMode::Steer),
            "queue" => Some(MidRunMode::Queue),
            _ => None,
        }
    }
}

/// User's choice when a loop is detected and an inline keyboard is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoopCallbackChoice {
    Continue,
    Stop,
    AddInstruction,
}

/// Composite key for cancel / injection / loop / mid-run maps so the same
/// human on two bots does not cross-cancel. Format: `{bot_id}:{user_id}`.
pub fn session_key(bot_id: &str, user_id: &str) -> String {
    let bot_id = crate::platform::normalize_bot_id(bot_id);
    format!("{bot_id}:{user_id}")
}

/// Which agent loop a cancel token belongs to (ADR-0052 / #338).
///
/// Interactive chat and a scheduled run on the same session key do not share
/// a token: one lane finishing or timing out must not cancel the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelLane {
    Interactive,
    Scheduled,
}

/// Cancel-registry key for one lane. Interactive keeps [`session_key`].
/// Scheduled appends `:sched`.
pub fn cancel_key(bot_id: &str, user_id: &str, lane: CancelLane) -> String {
    let base = session_key(bot_id, user_id);
    match lane {
        CancelLane::Interactive => base,
        CancelLane::Scheduled => format!("{base}:sched"),
    }
}

pub(crate) fn cancel_lane_for_schedule(schedule_id: Option<&str>) -> CancelLane {
    if schedule_id.is_some() {
        CancelLane::Scheduled
    } else {
        CancelLane::Interactive
    }
}

/// Steer injection is only for an interactive turn in Steer mode.
/// A scheduled run (`schedule_id` set) never receives inbound chat as steer
/// (ADR-0020 / ADR-0052). `/mode queue` leaves messages for `finish_user`.
pub(crate) fn attach_steer(schedule_id: Option<&str>, mode: MidRunMode) -> bool {
    schedule_id.is_none() && mode == MidRunMode::Steer
}

/// A request dispatched from a fire closure to the background job runner.
pub struct ScheduledJobRequest {
    pub incoming: IncomingMessage,
    pub task_id: String,
    pub is_recurring: bool,
    pub task_store: ScheduledTaskStore,
    /// Some(id) when this dispatch is a dead-letter re-fire (ADR-0013):
    /// `id` is the `pending_reruns` row driving it. The runner must not
    /// re-queue a rerun (two-strike rule); it resolves the row instead.
    pub rerun_id: Option<String>,
    /// Telegram bot that owns this run. `None` means do not send an approval
    /// or result on some other bot.
    pub owning_telegram_bot: Option<Arc<Bot>>,
    /// ADR-0039: when Retry found a timeout transcript checkpoint, continue
    /// from it instead of full-replaying the scheduled prompt.
    pub continue_from: Option<crate::scheduler::checkpoint::TranscriptCheckpoint>,
    /// Tick the scheduler armed for this cron fire (#335). `None` on a
    /// dead-letter re-run, which is not itself a cron boundary.
    pub scheduled_for: Option<chrono::DateTime<chrono::Utc>>,
    /// ADR-0068: webhook event, not a cron or one-shot fire.
    pub event_fired: bool,
    /// When set, the runner updates this `scheduled_task_runs` row instead of
    /// inserting another. The webhook inserts it before dispatch so the
    /// concurrency cap can see it.
    pub existing_run_id: Option<String>,
}

pub use crate::loop_runner::GuardKind;

/// Why an agent run stopped short of a clean final answer.
///
/// A *typed* stop reason (rather than an error string) is what lets the job
/// runner decide policy: `MaxIterations` means the loop ran out of budget
/// mid-task — possibly after side effects — so it is notified, never
/// auto-replayed. `Llm` is a hard failure (see `provider::LlmHttpError` for
/// transient classification).
///
/// Guard rewrites are not a stop variant. They stay `FinalResponse` so
/// interactive chat is unchanged, and [`RunOutcome::rewritten_by_guard`]
/// tells the scheduler the text was substituted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStop {
    FinalResponse,
    Cancelled,
    MaxIterations,
    Llm,
}

/// Outcome of one agent run: the text to deliver *and* how the run ended.
///
/// `process_message` collapses this to the text for ordinary callers (chat,
/// portal, subagents); the scheduled-task runner inspects `stop` so a
/// budget-exhausted run is surfaced to the human instead of vanishing.
/// `rewritten_by_guard` stays on this struct (not [`RunStop`]) so `RunStop`
/// remains a `Copy` unit the turn gate can compare.
#[derive(Debug)]
pub struct RunOutcome {
    pub text: String,
    pub stop: RunStop,
    /// ADR-0039 / ADR-0054: present on a scheduled cancel, max-iterations stop,
    /// or guard rewrite so the human-gate can persist a transcript checkpoint.
    /// Unused for chat /stop and for a clean final reply.
    pub transcript: Option<crate::scheduler::checkpoint::TranscriptCheckpoint>,
    /// Set when a guard replaced `text`. Interactive delivery still shows
    /// that text. The scheduler refuses `completed` when this is `Some`
    /// unless a fresh artifact proves the work (#330).
    pub rewritten_by_guard: Option<crate::loop_runner::GuardKind>,
    /// ADR-0077. The host detached this interactive turn. `text` is the
    /// portal ACK, or empty when Telegram already delivered that ACK.
    pub detached: bool,
}

impl RunOutcome {
    /// True when the run stopped because the agent loop exhausted its tool-call
    /// budget. Such a run may have performed side effects already (files
    /// written, posts published), so it must never be silently replayed.
    pub fn is_max_iterations(&self) -> bool {
        self.stop == RunStop::MaxIterations
    }
}

/// Snapshot the in-flight loop when this scheduled stop should be continuable.
fn transcript_from_loop(
    is_scheduled: bool,
    stop: crate::scheduler::checkpoint::ScheduledLoopStop,
    container: &crate::loop_runner::MessageContainer,
) -> Option<crate::scheduler::checkpoint::TranscriptCheckpoint> {
    crate::scheduler::checkpoint::scheduled_transcript_iteration(is_scheduled, stop).map(
        |iteration| {
            crate::scheduler::checkpoint::TranscriptCheckpoint::from_messages(
                container.messages_snapshot(),
                iteration,
                crate::scheduler::checkpoint::stop_kind_from_scheduled(stop),
            )
        },
    )
}

/// Outcome of [`Agent::set_model`] (ADR-0035 Telegram copy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetModelOutcome {
    /// Disk write succeeded; live Active updated.
    Saved,
    /// Live Active updated; disk write failed (surface `{persist_error}` to user).
    LiveOnly { persist_error: String },
}

/// Outcome of fallback chain add/remove (ADR-0037).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackEditOutcome {
    /// Disk write succeeded; live chain updated.
    Saved { chain: Vec<String> },
    /// Live chain updated; disk write failed.
    LiveOnly {
        chain: Vec<String>,
        persist_error: String,
    },
}

/// True for a bare resume/continue instruction.
pub fn is_resume_phrase(text: &str) -> bool {
    let t = text
        .trim()
        .trim_end_matches(['.', '!', '。', '！'])
        .to_lowercase();
    matches!(
        t.as_str(),
        "resume" | "continue" | "keep going" | "go on" | "繼續" | "继续" | "再嚟" | "接住做"
    )
}

/// If the user says resume after a max-iterations stop, build an explicit
/// continuation instruction naming the previous task, so a small model does
/// not ask for clarification or restart discovery.
pub fn resume_instruction(history: &[ChatMessage], incoming_text: &str) -> Option<String> {
    if !is_resume_phrase(incoming_text) {
        return None;
    }
    // Anchor on the latest resumable stop: a persisted [CHECKPOINT]
    // (written for cap / no-progress / time-limit draft stops) or the
    // legacy cap-failure assistant text. A draft surfaced at the cap
    // contains neither cap phrase, so checkpoint recognition is what
    // reconnects bare "resume" when findings exist.
    let anchor_idx = history.iter().rposition(|m| {
        m.content
            .as_ref()
            .map(|c| {
                let t = c.as_text();
                t.contains("[CHECKPOINT]")
                    || (m.role == "assistant"
                        && (t.contains("maximum number of tool call iterations")
                            || t.contains("Reached max iterations")))
            })
            .unwrap_or(false)
    })?;
    // A newer user task after the checkpoint supersedes it: do not
    // resurrect stale work on a later bare "resume".
    if history[anchor_idx + 1..].iter().any(|m| {
        m.role == "user"
            && !is_resume_phrase(&m.content.as_ref().map(|c| c.as_text()).unwrap_or_default())
            && !m
                .content
                .as_ref()
                .map(|c| c.as_text().starts_with("[System]"))
                .unwrap_or(false)
    }) {
        return None;
    }
    let task = history[..=anchor_idx]
        .iter()
        .rev()
        .find(|m| {
            m.role == "user"
                && !is_resume_phrase(&m.content.as_ref().map(|c| c.as_text()).unwrap_or_default())
                && !m
                    .content
                    .as_ref()
                    .map(|c| c.as_text().starts_with("[System]"))
                    .unwrap_or(false)
        })
        .and_then(|m| m.content.as_ref().map(|c| c.as_text()))?;
    let checkpoint = history
        .iter()
        .rev()
        .find(|m| {
            m.content
                .as_ref()
                .map(|c| c.as_text().contains("[CHECKPOINT]"))
                .unwrap_or(false)
        })
        .and_then(|m| m.content.as_ref().map(|c| c.as_text()))
        .unwrap_or_default();
    Some(format!(
        "[System] The user said resume after the previous run stopped before a clean final answer. Continue this task: {task}\n{checkpoint}\nUse the checkpoint draft/evidence above. Do not ask for clarification and do not restart discovery from scratch; re-check only what is missing, then give the final answer."
    ))
}

/// The core agent that processes messages through LLM + tools.
/// Platform-agnostic — receives IncomingMessage, returns response text.
pub struct Agent {
    pub llm: LlmClient,
    pub registry: Arc<crate::provider::ProviderRegistry>,
    pub config: Config,
    pub mcp: McpManager,
    pub memory: MemoryStore,
    pub skills: tokio::sync::RwLock<SkillRegistry>,
    pub agents: tokio::sync::RwLock<SkillRegistry>,
    // Fields used by scheduling / job closures
    pub task_store: ScheduledTaskStore,
    pub scheduler: Arc<Scheduler>,
    pub self_weak: Weak<Agent>,
    /// Sender for dispatching scheduled job work to the background runner.
    pub job_tx: tokio::sync::mpsc::UnboundedSender<ScheduledJobRequest>,
    pub langsmith: Arc<LangSmithClient>,
    pub restart_pending: Arc<AtomicBool>,
    pub soul_updated: Arc<AtomicBool>,
    pub current_model: tokio::sync::RwLock<String>,
    pub config_path: PathBuf,
    pub cancel_registry: Arc<CancelRegistry>,
    pub tool_registry: ToolRegistry,
    pub sender: Arc<dyn PlatformSender>,
    /// Per-`[[bots]]` outbound senders. Tool-call UI must use the bot that
    /// owns the turn, not always the shim (`sender` remains the fallback).
    pub bot_senders: Arc<tokio::sync::RwLock<HashMap<String, Arc<dyn PlatformSender>>>>,
    /// Shim Telegram bot. Scheduled replies do not use this when the run
    /// belongs to a different `[[bots]]` id.
    pub bot: Arc<Bot>,
    /// One teloxide bot per `[[bots]]` id. Schedule delivery looks up the owner.
    pub telegram_bots: Arc<std::sync::RwLock<std::collections::HashMap<String, Arc<Bot>>>>,
    /// Per-user CancellationTokens for /stop — created at process_message entry,
    /// removed on exit. Checked at each iteration boundary.
    pub cancel_token_registry: Arc<tokio::sync::Mutex<HashMap<String, CancellationToken>>>,
    /// ADR-0020 mid-run queue (replaces pending_injections).
    pub turn_gate: Arc<crate::turn_gate::TurnGate>,
    /// One-shot senders for loop detection callbacks, keyed by user_id.
    /// The agent loop creates a oneshot channel, stores the sender here,
    /// then awaits the receiver. The Telegram callback handler resolves
    /// the sender with the user's choice.
    pub pending_loop_callbacks: Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<String, tokio::sync::oneshot::Sender<LoopCallbackChoice>>,
        >,
    >,
    /// Optional supervisor for session-scoped cancel of in-flight CLI jobs.
    /// Attached after construction (ReasoningBackend needs the Agent Arc first).
    pub supervisor: Arc<tokio::sync::RwLock<Option<Arc<crate::supervisor::Supervisor>>>>,
    /// Effective default schedule timezone (ADR-0022).
    pub schedule_tz: crate::scheduler::timezone::ScheduleTimezone,
    /// ADR-0050 / #309: in-flight invoke_agent / spawn_agents names for seat←run.
    pub seat_run: crate::seat_run::SeatRunSignal,
    /// Live `[voice]` settings. Portal Settings updates this; Telegram reads
    /// it on the next note (ADR-0063). Not a process restart.
    pub voice_runtime: crate::asr::VoiceRuntime,
    /// Task ids inside `run_one_scheduled_job` (ADR-0067). A human Retry
    /// while this set contains the task must not start a second copy.
    pub live_scheduled: crate::scheduler::auto_resume::LiveScheduledRuns,
    /// ADR-0069 interactive background jobs. Not a TurnGate lane.
    pub background: std::sync::Arc<crate::background::Hub>,
}

/// Follow-up under `# Available Agents`. A name passed to `spawn_agents` loads
/// the pack (ADR-0062); it is not a seat label.
const AVAILABLE_AGENTS_FOLLOWUP: &str = "\
Delegate these tasks with `invoke_agent(agent=\"<name>\", prompt=\"<task>\")`. \
A `spawn_agents` task may pass the same `agent` (or `name`): that loads the pack and its tool whitelist, the same as `invoke_agent`. The name is not a seat label. An unknown name is an error. Omit `agent` only for an ad-hoc subagent, which requires its own `system_prompt`.";

/// Build the unified `# Available Agents` section from line sources
/// (subagent-style skills, agents directory, and `[[bots]]` ids). Returns
/// `None` when all inputs are empty so the caller can skip the section.
/// The returned string includes the leading `\n\n` separator so it can be
/// appended directly to a prompt that already ends with content.
fn format_available_agents_section(
    subagent_lines: &str,
    agent_lines: &str,
    bot_lines: &str,
) -> Option<String> {
    if subagent_lines.is_empty() && agent_lines.is_empty() && bot_lines.is_empty() {
        return None;
    }

    let mut section = String::from("\n\n# Available Agents\n\n");
    section.push_str(&format_listed_section("agent", AVAILABLE_AGENTS_FOLLOWUP));

    let mut parts: Vec<&str> = Vec::new();
    if !subagent_lines.is_empty() {
        parts.push(subagent_lines);
    }
    if !agent_lines.is_empty() {
        parts.push(agent_lines);
    }
    if !bot_lines.is_empty() {
        parts.push(bot_lines);
    }
    section.push_str(&parts.join("\n"));
    section.push('\n');
    Some(section)
}

/// Personas whose `agents/<name>` registry line should be omitted because a
/// `[[bots]]` entry with `id == persona` already lists that id (§7.6: bots id
/// always listed; agents/ description wins for copy — no duplicate line).
fn bot_ids_covering_persona(
    bots: &[crate::config::BotConfig],
) -> std::collections::HashSet<String> {
    bots.iter()
        .filter(|b| b.id.trim() == b.persona.trim())
        .map(|b| b.id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

/// Format `# Available Agents` lines for every `[[bots]]` entry.
///
/// Primary invoke name is `bots[].id`. Description is copied from
/// `agents/<persona>` when present. When `id != persona`, the persona is shown
/// as an alias.
///
/// `exclude_bot_id` omits the calling bot so the model cannot self-invoke via
/// its own Telegram bot id (peer-cycle / stuck Working).
fn format_bots_available_lines(
    bots: &[crate::config::BotConfig],
    agents: &crate::skills::SkillRegistry,
    exclude_bot_id: Option<&str>,
) -> String {
    let exclude = exclude_bot_id.map(str::trim).filter(|s| !s.is_empty());
    let mut lines = Vec::new();
    for bot in bots {
        let id = bot.id.trim();
        let persona = bot.persona.trim();
        if id.is_empty() {
            continue;
        }
        if exclude.is_some_and(|ex| ex == id) {
            continue;
        }
        let desc = agents
            .get(persona)
            .map(|s| crate::skills::catalog_description(&s.description))
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "Telegram bot persona".to_string());
        if id == persona {
            lines.push(format!(
                "- **{id}**: {desc}\n  Invoke via: `invoke_agent(agent=\"{id}\", prompt=\"<task>\")`"
            ));
        } else {
            lines.push(format!(
                "- **{id}** (persona: {persona}) — {desc}\n  Invoke via: `invoke_agent(agent=\"{id}\", prompt=\"<task>\")` (persona alias: `{persona}`)"
            ));
        }
    }
    lines.join("\n")
}

/// Agent-dir lines excluding personas already covered by a bots id (== persona).
fn format_agent_lines_excluding(
    agents: &crate::skills::SkillRegistry,
    exclude: &std::collections::HashSet<String>,
) -> String {
    let mut lines = Vec::new();
    for agent in agents.list() {
        if exclude.contains(&agent.name) {
            continue;
        }
        lines.push(format!(
            "- **{}**: {}\n  Invoke via: `invoke_agent(agent=\"{}\", prompt=\"<task>\")`",
            agent.name,
            crate::skills::catalog_description(&agent.description),
            agent.name
        ));
    }
    lines.join("\n")
}

/// Inject one soul file through the ADR-0055 visible window.
///
/// A file that fits in the budget is copied whole. Over budget, the block is
/// the preamble plus the most recent `##` sections, not a head slice.
fn push_soul_prompt_block(
    ctx: &mut String,
    heading: &str,
    tag: &str,
    file_name: &str,
    content: &str,
) {
    if content.is_empty() {
        return;
    }
    let window = crate::learning::soul_visible_window(content);
    ctx.push_str("\n\n");
    ctx.push_str(heading);
    ctx.push('\n');
    ctx.push('<');
    ctx.push_str(tag);
    ctx.push_str(">\n");
    ctx.push_str(&window.text);
    ctx.push_str("\n</");
    ctx.push_str(tag);
    ctx.push('>');
    if window.omitted {
        ctx.push_str(
            "\n[Visible window: preamble plus the most recent sections — use read_soul_file(\"",
        );
        ctx.push_str(file_name);
        ctx.push_str("\") for the full file]");
    }
}

impl Agent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        registry: Arc<crate::provider::ProviderRegistry>,
        mcp: McpManager,
        memory: MemoryStore,
        skills: SkillRegistry,
        agents: SkillRegistry,
        task_store: ScheduledTaskStore,
        scheduler: Arc<Scheduler>,
        self_weak: Weak<Agent>,
        job_tx: tokio::sync::mpsc::UnboundedSender<ScheduledJobRequest>,
        langsmith: Arc<LangSmithClient>,
        config_path: PathBuf,
        cancel_registry: Arc<CancelRegistry>,
        tool_registry: ToolRegistry,
        sender: Arc<dyn PlatformSender>,
        bot: Arc<Bot>,
        telegram_bots: Arc<std::sync::RwLock<std::collections::HashMap<String, Arc<Bot>>>>,
        restart_pending: Arc<AtomicBool>,
        soul_updated: Arc<AtomicBool>,
    ) -> Self {
        let llm = LlmClient::with_request_timeout_secs(
            registry.clone(),
            config.llm_request_timeout_secs(),
        )
        .with_fallback_chain(config.fallback_chain())
        .with_fallback_cooldown_secs(config.fallback.cooldown_secs);
        let initial_model = registry.default_qualified_model();
        let voice_runtime = crate::asr::VoiceRuntime::from_config(config.voice.clone());
        let background = std::sync::Arc::new(crate::background::Hub::new(memory.clone()));
        let schedule_tz = crate::scheduler::timezone::resolve_schedule_timezone(
            config.schedule_timezone_config(),
        )
        .unwrap_or(crate::scheduler::timezone::ScheduleTimezone {
            tz: chrono_tz::UTC,
            source: crate::scheduler::timezone::TimezoneSource::Fallback,
        });
        Self {
            llm,
            registry,
            config,
            mcp,
            memory,
            skills: tokio::sync::RwLock::new(skills),
            agents: tokio::sync::RwLock::new(agents),
            task_store,
            scheduler,
            self_weak,
            job_tx,
            langsmith,
            restart_pending,
            soul_updated,
            current_model: tokio::sync::RwLock::new(initial_model),
            config_path,
            cancel_registry,
            tool_registry,
            sender,
            bot_senders: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            bot,
            telegram_bots,
            cancel_token_registry: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            turn_gate: Arc::new(crate::turn_gate::TurnGate::new()),
            pending_loop_callbacks: Arc::new(tokio::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            supervisor: Arc::new(tokio::sync::RwLock::new(None)),
            schedule_tz,
            seat_run: crate::seat_run::SeatRunSignal::new(),
            voice_runtime,
            live_scheduled: crate::scheduler::auto_resume::LiveScheduledRuns::new(),
            background,
        }
    }

    /// Attach the process-wide [`Supervisor`] so `/stop`, `cancel_cmd:`, and
    /// portal cancel can reach [`Supervisor::cancel_for_session`].
    pub async fn attach_supervisor(&self, supervisor: Arc<crate::supervisor::Supervisor>) {
        *self.supervisor.write().await = Some(supervisor);
    }

    /// Register one [`PlatformSender`] per bot id (Telegram token).
    pub async fn set_bot_senders(&self, map: HashMap<String, Arc<dyn PlatformSender>>) {
        *self.bot_senders.write().await = map;
    }

    /// Sender for `bot_id`, or the shim sender when that bot was not registered
    /// (single-bot installs and unit tests).
    pub async fn sender_for_bot(&self, bot_id: &str) -> Arc<dyn PlatformSender> {
        let id = crate::platform::normalize_bot_id(bot_id);
        let guard = self.bot_senders.read().await;
        if let Some(sender) = guard.get(id) {
            return Arc::clone(sender);
        }
        Arc::clone(&self.sender)
    }

    /// Append a peer-invoke turn (user prompt, tool calls, tool results, reply)
    /// onto the invoked bot's conversation so it is not only in the caller's loop.
    async fn record_invoked_bot_turn(
        &self,
        delivery: &crate::peer_invoke::ToolDelivery,
        messages: &[ChatMessage],
    ) {
        if !delivery.record_on_bot || delivery.user_id.is_empty() {
            return;
        }
        let bot_id = crate::platform::normalize_bot_id(&delivery.bot_id);
        let claim = Config::bot_claims_legacy_default(&self.config.bots, bot_id);
        let conversation_id = match self
            .memory
            .get_or_create_conversation_with_claim("telegram", bot_id, &delivery.user_id, claim)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                warn!(bot_id = %bot_id, error = %e, "peer tool-call record: conversation open failed");
                return;
            }
        };
        for msg in messages.iter().filter(|m| m.role != "system") {
            if let Err(e) = self.memory.save_message(&conversation_id, msg).await {
                warn!(bot_id = %bot_id, error = %e, "peer tool-call record: save failed");
            }
        }
    }

    /// Build the system prompt for a bot identity, incorporating loaded skills
    /// and agents. Base prompt + SOUL overlay are persona-scoped (§7.4);
    /// USER.md stays install-wide.
    async fn build_system_prompt(&self, bot_id: &str) -> String {
        let bot = crate::persona_prompt::bot_for_prompt(&self.config, bot_id);
        let persona = bot.persona.clone();
        // §7.4: bot.system_prompt_file > agents/<persona>/AGENT.md > global
        // openrouter resolve (ADR 0011 R7). Re-read every turn so portal edits
        // and persona file changes apply without restart.
        let mut prompt = crate::persona_prompt::resolve_bot_base_prompt(&self.config, bot).0;
        // Budget telemetry (v1.0.12): measured composition of the initial
        // prompt, so "skills ate the window" is a number, not a guess.
        let base_prompt_tokens = crate::agent_prompt::estimate_text_tokens(&prompt);

        let skills = self.skills.read().await;
        let skills_loaded = skills.len();
        let skill_section = skills.available_skills_section();
        let skills_section_tokens = crate::agent_prompt::estimate_text_tokens(&skill_section);
        if !skill_section.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&skill_section);
        }

        // Build unified "Available Agents" section: subagent skills + agents/
        // + [[bots]] ids (§7.6). When bots id == persona, agents/ line for that
        // name is dropped (bots id listed; agents description used for copy).
        let subagent_skills = skills.build_subagent_lines();
        drop(skills);
        let agents = self.agents.read().await;
        let covered = bot_ids_covering_persona(&self.config.bots);
        let agent_lines = format_agent_lines_excluding(&agents, &covered);
        let bot_lines = format_bots_available_lines(&self.config.bots, &agents, Some(bot_id));
        drop(agents);

        let agents_section =
            format_available_agents_section(&subagent_skills, &agent_lines, &bot_lines);
        let agents_section_tokens = agents_section
            .as_deref()
            .map(crate::agent_prompt::estimate_text_tokens)
            .unwrap_or(0);
        if let Some(section) = agents_section {
            prompt.push_str(&section);
        }

        // Work Verification Protocol (ADR-0011a R7, amended by #418).
        // Hard-coded. Not a config, skill, or per-bot off switch.
        prompt.push_str(&crate::work_verification::protocol_section());

        // Soul file protocol — instruct the AI to maintain its own identity files
        prompt.push_str(
            "\n\n# Soul Files\n\n\
             You maintain three soul files in your home directory:\n\
             - SOUL.md — your identity, values, and boundaries\n\
             - AGENTS.md — what you've learned across sessions\n\
             - USER.md — the user's preferences and context\n\n\
             When you discover something worth remembering:\n\
             1. Call `update_soul_file()` during the conversation\n\
             2. Use 'append' mode for new observations\n\
             3. Use 'replace' mode only when consolidating\n\n\
             If you reach your final answer and haven't updated any soul file\n\
             but learned something significant, call `update_soul_file()` before\n\
             giving your final response.",
        );

        // Append ambient system context (persona SOUL overlay, shared USER.md,
        // timestamp, location). `build_system_context` already includes the
        // leading `\n\n` separators.
        prompt.push_str(&self.build_system_context(Some(&persona)).await);

        let system_prompt_tokens = crate::agent_prompt::estimate_text_tokens(&prompt);
        tracing::info!(
            system_prompt_tokens,
            base_prompt_tokens,
            skills_loaded,
            skills_section_tokens,
            agents_section_tokens,
            protocol_soul_context_tokens = system_prompt_tokens
                .saturating_sub(base_prompt_tokens)
                .saturating_sub(skills_section_tokens)
                .saturating_sub(agents_section_tokens),
            "prompt budget breakdown: system prompt"
        );

        // Warn if system prompt is very large (tight on context window)
        if prompt.len() > 50_000 {
            warn!(
                "System prompt is large: {} bytes — consider reducing skill/agent descriptions",
                prompt.len()
            );
        }

        prompt
    }

    /// Raw persona SOUL.md and install-wide USER.md for voice-mode language.
    /// Missing files are empty, which keeps the Cantonese product sentence.
    async fn soul_and_user_text(&self, bot_id: &str) -> (String, String) {
        let Some(home) = &self.config.resolved_home else {
            return (String::new(), String::new());
        };
        let bot = crate::persona_prompt::bot_for_prompt(&self.config, bot_id);
        let files = crate::persona_prompt::resolve_persona_soul_files(
            home,
            &self.config.agents.directory,
            &bot.persona,
        );
        let soul = crate::learning::read_soul_file(&files.soul).await;
        // The install template is English prose, not a request for English speech.
        let soul = if crate::home::is_stock_soul(&soul) {
            String::new()
        } else {
            soul
        };
        let user_model = crate::learning::read_soul_file(&files.user).await;
        (soul, user_model)
    }

    /// Build ambient system context (soul files, timestamp, location).
    ///
    /// When `persona` is `Some`, SOUL prefers `agents/<persona>/SOUL.md`
    /// (§7.4; persona bind = AGENT.md + SOUL). AGENTS.md and USER.md are
    /// always the shared home copies (PO/TL lock). Subagents pass `None` to
    /// keep home-only soul files. Unlike build_system_prompt, this does NOT
    /// include skills/agents listings.
    ///
    /// Each non-empty soul file goes through
    /// [`crate::learning::soul_visible_window`] (ADR-0055). Path selection is
    /// unchanged: persona SOUL, home AGENTS.md, home USER.md.
    async fn build_system_context(&self, persona: Option<&str>) -> String {
        let mut ctx = String::new();

        if let Some(home) = &self.config.resolved_home {
            let files = match persona {
                Some(p) => crate::persona_prompt::resolve_persona_soul_files(
                    home,
                    &self.config.agents.directory,
                    p,
                ),
                None => crate::persona_prompt::PersonaSoulFiles::home_only(home),
            };

            // ADR-0055 window only. Persona SOUL vs home AGENTS.md / USER.md
            // is still `files` from `resolve_persona_soul_files` above.
            let soul_content = crate::learning::read_soul_file(&files.soul).await;
            push_soul_prompt_block(
                &mut ctx,
                "# My Identity",
                "identity",
                "SOUL.md",
                &soul_content,
            );
            let agents_content = crate::learning::read_soul_file(&files.agents_md).await;
            push_soul_prompt_block(
                &mut ctx,
                "# What I've Learned",
                "agent_memory",
                "AGENTS.md",
                &agents_content,
            );
            let user_content = crate::learning::read_soul_file(&files.user).await;
            push_soul_prompt_block(
                &mut ctx,
                "# User Model",
                "user_model",
                "USER.md",
                &user_content,
            );
        }

        {
            let tz = self.schedule_tz.tz;
            let now = chrono::Utc::now().with_timezone(&tz);
            let offset = self.schedule_tz.utc_offset_label(chrono::Utc::now());
            // Abbreviation: use zone name when no short form — show "HKT" style via offset label.
            let abbrev = now.format("%Z").to_string();
            let abbrev = if abbrev.is_empty() || abbrev.starts_with('+') || abbrev.starts_with('-')
            {
                tz.name()
                    .rsplit('/')
                    .next()
                    .unwrap_or(tz.name())
                    .replace('_', " ")
            } else {
                abbrev
            };
            ctx.push_str(&format!(
                "\n\nCurrent date and time: {} {} ({}, UTC{})",
                now.format("%Y-%m-%d %H:%M:%S"),
                abbrev,
                tz,
                offset
            ));
        }
        if let Some(loc) = self.config.user_location() {
            ctx.push_str(&format!("\nUser location: {}", loc));
        }

        ctx
    }

    /// Build the system prompt for an ad-hoc subagent by prepending system context
    /// (timestamp, user model, location) to the agent's specific instructions.
    #[allow(dead_code)]
    async fn build_subagent_system_prompt(&self, agent_instructions: &str) -> String {
        let mut prompt = self.build_system_context(None).await;
        prompt.push_str("\n\n");
        prompt.push_str(agent_instructions);
        prompt
    }

    /// Reload both skill and agent registries from their directories.
    /// Returns `(skills_count, agents_count)`.
    pub async fn reload_skills_and_agents(&self) -> (usize, usize) {
        use crate::skills::loader::load_skills_from_dir;

        let skills_dir = self.config.skills.directory.clone();
        let agents_dir = self.config.agents.directory.clone();

        if let Ok(reg) = load_skills_from_dir(&skills_dir, skills_dir.clone()).await {
            let count = reg.len();
            let mut s = self.skills.write().await;
            *s = reg;
            let a = if let Ok(reg) = load_skills_from_dir(&agents_dir, agents_dir.clone()).await {
                let count = reg.len();
                let mut a = self.agents.write().await;
                *a = reg;
                count
            } else {
                self.agents.read().await.len()
            };
            (count, a)
        } else {
            (
                self.skills.read().await.len(),
                self.agents.read().await.len(),
            )
        }
    }

    /// Change the active model: always apply **live**; persist to config.toml
    /// via [`crate::config_edit::persist_model_edit`] (ADR-0035 / #233).
    ///
    /// Disk success → [`SetModelOutcome::Saved`]. Disk failure → still live,
    /// [`SetModelOutcome::LiveOnly`] with the error (Telegram must say not saved).
    /// Validation failure → `Err` (no live change).
    pub async fn set_model(&self, model_id: &str) -> anyhow::Result<SetModelOutcome> {
        let (provider_name, actual_model) = self.validate_model_id(model_id)?;

        // Disk write on blocking thread — same sync bak helpers as `/config set`.
        let path = self.config_path.clone();
        let provider_name_owned = provider_name.clone();
        let actual_owned = actual_model.to_string();
        let persist_result = tokio::task::spawn_blocking(move || {
            crate::config_edit::persist_model_edit(&path, &provider_name_owned, &actual_owned)
        })
        .await
        .map_err(|e| anyhow::anyhow!("set_model persist task join error: {e}"))?;

        // Live Active always follows a validated choice (ADR-0035 disk-fail path).
        self.apply_model_in_memory(model_id).await;

        match persist_result {
            Ok(_) => {
                tracing::info!(
                    model = %model_id,
                    provider = %provider_name,
                    "Model changed and persisted"
                );
                Ok(SetModelOutcome::Saved)
            }
            Err(e) => {
                tracing::warn!(
                    model = %model_id,
                    provider = %provider_name,
                    error = %e,
                    "Model changed live but disk persist failed"
                );
                Ok(SetModelOutcome::LiveOnly {
                    persist_error: format!("{e:#}"),
                })
            }
        }
    }

    /// Apply a model id live in memory only (no disk write).
    ///
    /// Used after `/config set openrouter.model` already wrote `config.toml`
    /// through the bak path, so we do not perform a second (redundant) write.
    pub async fn set_model_live(&self, model_id: &str) -> anyhow::Result<()> {
        let (provider_name, _) = self.validate_model_id(model_id)?;
        self.apply_model_in_memory(model_id).await;
        tracing::info!(
            model = %model_id,
            provider = %provider_name,
            "Model changed live (memory only; disk already updated)"
        );
        Ok(())
    }

    /// ADR-0023 §7 / ADR-0042: enable Exa from Telegram stub offer (consent via tap).
    /// Persists the same `[[mcp_servers]]` row as Settings, then hot-connects.
    pub async fn enable_exa_web_search(&self, privacy_accepted: bool) -> anyhow::Result<()> {
        let path = self.config_path.clone();
        let cfg = tokio::task::spawn_blocking(move || {
            crate::mcp_presets::persist_exa_enabled(&path, privacy_accepted)
        })
        .await
        .map_err(|e| anyhow::anyhow!("exa persist task join error: {e}"))??;
        // Hot-enable like Settings (effect from next turn).
        let _ = self.mcp.disconnect(crate::mcp_presets::EXA_NAME).await;
        self.mcp
            .connect(&cfg)
            .await
            .map_err(|e| anyhow::anyhow!("Can't reach Exa for now: {e}"))?;
        Ok(())
    }

    /// Current live fallback chain snapshot (ADR-0037 list).
    pub fn fallback_chain_list(&self) -> Vec<String> {
        self.llm.fallback_chain_snapshot()
    }

    /// Add a fully-qualified `provider/model` to the fallback chain: validate →
    /// persist disk → update live (ADR-0037). Rejects duplicate / at-cap / bad
    /// model before any disk write.
    pub async fn fallback_chain_add(&self, entry: &str) -> anyhow::Result<FallbackEditOutcome> {
        let validated = crate::fallback_edit::validate_fallback_entry(&self.registry, entry)
            .map_err(anyhow::Error::msg)?;
        let mut chain = self.llm.fallback_chain_snapshot();
        crate::fallback_edit::try_add(&mut chain, validated).map_err(anyhow::Error::msg)?;
        self.persist_and_apply_fallback(chain).await
    }

    /// Remove by 1-based index or exact `provider/model` (ADR-0037).
    pub async fn fallback_chain_remove(&self, arg: &str) -> anyhow::Result<FallbackEditOutcome> {
        let mut chain = self.llm.fallback_chain_snapshot();
        let removed =
            crate::fallback_edit::try_remove(&mut chain, arg).map_err(anyhow::Error::msg)?;
        let outcome = self.persist_and_apply_fallback(chain).await?;
        tracing::info!(removed = %removed, "Fallback chain entry removed");
        Ok(outcome)
    }

    async fn persist_and_apply_fallback(
        &self,
        chain: Vec<String>,
    ) -> anyhow::Result<FallbackEditOutcome> {
        let path = self.config_path.clone();
        let chain_for_disk = chain.clone();
        let persist_result = tokio::task::spawn_blocking(move || {
            crate::config_edit::persist_fallback_chain(&path, &chain_for_disk)
        })
        .await
        .map_err(|e| anyhow::anyhow!("fallback persist task join error: {e}"))?;

        self.llm.set_fallback_chain_live(chain.clone());

        match persist_result {
            Ok(_) => {
                tracing::info!(entries = chain.len(), "Fallback chain persisted and live");
                Ok(FallbackEditOutcome::Saved { chain })
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    entries = chain.len(),
                    "Fallback chain updated live but disk persist failed"
                );
                Ok(FallbackEditOutcome::LiveOnly {
                    chain,
                    persist_error: format!("{e:#}"),
                })
            }
        }
    }

    fn validate_model_id<'a>(&'a self, model_id: &'a str) -> anyhow::Result<(String, &'a str)> {
        if model_id.is_empty() {
            anyhow::bail!("Model ID cannot be empty");
        }

        // Validate: resolve succeeds for any string
        let (provider, actual_model) = self.registry.resolve_model(model_id);
        // ADR-0043 / #267: OpenCode Active only when Go peer path is configured.
        if provider.config().provider_type == crate::config::ProviderType::OpenCode
            && !crate::opencode::peer_configured(
                &provider.config().base_url,
                provider.config().api_key.as_deref(),
            )
        {
            return Err(anyhow::Error::from(
                crate::opencode::OpenCodeDetectOnlyError::active(),
            ));
        }
        // ADR-0044: xAI Active only when peer path is configured.
        if provider.config().provider_type == crate::config::ProviderType::Xai
            && !crate::xai::peer_configured(
                &provider.config().base_url,
                provider.config().api_key.as_deref(),
            )
        {
            return Err(anyhow::Error::from(
                crate::xai::XaiMisconfiguredError::active(),
            ));
        }
        if let Some((prefix, _)) = model_id.split_once('/') {
            if self.registry.get_provider(prefix).is_none() {
                tracing::warn!(
                    "Model '{}': prefix '{}' does not match any known provider (falling through to default '{}')",
                    model_id,
                    prefix,
                    self.registry.default_provider_name()
                );
            }
        }

        Ok((provider.name().to_string(), actual_model))
    }

    async fn apply_model_in_memory(&self, model_id: &str) {
        let mut current = self.current_model.write().await;
        *current = model_id.to_string();
    }

    /// Register a CancellationToken for one lane before processing starts.
    /// Called at the start of process_message. Returns the token for cancellation checks.
    pub async fn register_cancel_token(
        &self,
        bot_id: &str,
        user_id: &str,
        lane: CancelLane,
    ) -> CancellationToken {
        let key = cancel_key(bot_id, user_id, lane);
        let token = CancellationToken::new();
        self.cancel_token_registry
            .lock()
            .await
            .insert(key, token.clone());
        token
    }

    /// Cancel in-flight supervisor tasks for `{bot_id}:{user_id}`.
    /// Returns how many tasks were cancelled (0 if no supervisor attached).
    pub async fn cancel_supervisor_session(&self, bot_id: &str, user_id: &str) -> usize {
        let key = session_key(bot_id, user_id);
        let guard = self.supervisor.read().await;
        let Some(sup) = guard.as_ref() else {
            return 0;
        };
        match sup.cancel_for_session(&key).await {
            Ok(n) => n,
            Err(e) => {
                warn!(error = %e, session = %key, "supervisor cancel_for_session failed");
                0
            }
        }
    }

    /// Cancel the interactive turn, or the newest running background job when
    /// that turn is idle (ADR-0069). Does not call [`CancelRegistry::cancel_all`]
    /// and does not cancel the scheduled lane.
    pub async fn cancel_processing(&self, bot_id: &str, user_id: &str) -> bool {
        self.stop_session(bot_id, user_id).await.cancelled
    }

    /// Wall-clock timeout for a scheduled run (ADR-0024, amended by ADR-0052).
    ///
    /// Cancels the scheduled loop token and tools registered in that lane's
    /// scope. Does not cancel the interactive token or interactive tools.
    pub async fn cancel_scheduled_run(&self, bot_id: &str, user_id: &str) -> bool {
        let scope = cancel_key(bot_id, user_id, CancelLane::Scheduled);
        let tools_n = self.cancel_registry.cancel_scope(&scope).await;
        let loop_cancelled = self
            .cancel_lanes(bot_id, user_id, &[CancelLane::Scheduled])
            .await;
        // Supervisor tasks are still keyed by the shared session, so a hung
        // scheduled supervisor job can observe cancel. Interactive supervisor
        // work on that same key is cancelled too — same as before lane split.
        let sup_n = self.cancel_supervisor_session(bot_id, user_id).await;
        loop_cancelled || tools_n > 0 || sup_n > 0
    }

    pub(crate) async fn cancel_lanes(
        &self,
        bot_id: &str,
        user_id: &str,
        lanes: &[CancelLane],
    ) -> bool {
        let mut map = self.cancel_token_registry.lock().await;
        let mut any = false;
        for lane in lanes {
            if let Some(token) = map.remove(&cancel_key(bot_id, user_id, *lane)) {
                token.cancel();
                any = true;
            }
        }
        any
    }

    /// Check if a bot+user session has active processing.
    ///
    /// True when either lane holds the TurnGate or still has a cancel token.
    pub async fn is_processing(&self, bot_id: &str, user_id: &str) -> bool {
        let key = session_key(bot_id, user_id);
        if self.turn_gate.is_active(&key).await {
            return true;
        }
        let map = self.cancel_token_registry.lock().await;
        map.contains_key(&cancel_key(bot_id, user_id, CancelLane::Interactive))
            || map.contains_key(&cancel_key(bot_id, user_id, CancelLane::Scheduled))
    }

    /// ADR-0020: drain the gate into `[Steer]` user messages (attachments,
    /// persist, temp cleanup). Called from the AgenticLoop steer closure.
    pub async fn drain_steer_messages(
        &self,
        key: &str,
        conversation_id: &str,
        supports_vision: bool,
        bot_id: &str,
    ) -> Vec<ChatMessage> {
        let items = self.turn_gate.drain(key).await;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let prefixed = if item.text.is_empty() {
                "[Steer]".to_string()
            } else {
                format!("[Steer] {}", item.text)
            };
            let defer_statement_pdfs =
                crate::file_processor::defer_statement_pdfs_for_bot(&self.config, bot_id);
            let (attachment_text, image_parts) = crate::file_processor::process_attachments(
                &item.attachments,
                &prefixed,
                &self.config,
                &self.memory,
                supports_vision,
                defer_statement_pdfs,
            )
            .await;
            let combined =
                crate::conversation::ConversationManager::combine_user_and_attachment_text(
                    &prefixed,
                    &attachment_text,
                );
            let content = if image_parts.is_empty() {
                MessageContent::from_text(combined.clone())
            } else {
                let mut parts: Vec<ContentPart> = Vec::new();
                if !combined.is_empty() {
                    parts.push(ContentPart::Text {
                        text: combined.clone(),
                    });
                }
                parts.extend(image_parts);
                MessageContent::Parts(parts)
            };
            let msg = ChatMessage {
                role: "user".to_string(),
                content: Some(content),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            };
            if let Err(e) = self.memory.save_message(conversation_id, &msg).await {
                warn!("Failed to persist steer message: {}", e);
            }
            out.push(msg);
            item.cleanup().await;
        }
        out
    }

    /// Register a oneshot sender for a user's loop detection callback.
    /// Returns the old sender if one was already registered (should not happen
    /// in practice since one user has one active process_message).
    pub async fn register_loop_callback(
        &self,
        bot_id: &str,
        user_id: &str,
        sender: tokio::sync::oneshot::Sender<LoopCallbackChoice>,
    ) -> Option<tokio::sync::oneshot::Sender<LoopCallbackChoice>> {
        let key = session_key(bot_id, user_id);
        let mut map = self.pending_loop_callbacks.lock().await;
        map.insert(key, sender)
    }

    /// Take the loop callback sender for a bot+user session, if any.
    pub async fn take_loop_callback(
        &self,
        bot_id: &str,
        user_id: &str,
    ) -> Option<tokio::sync::oneshot::Sender<LoopCallbackChoice>> {
        let key = session_key(bot_id, user_id);
        let mut map = self.pending_loop_callbacks.lock().await;
        map.remove(&key)
    }

    /// Get the current MidRunMode for a bot+user session. Defaults to Steer.
    pub async fn get_mid_run_mode(&self, bot_id: &str, user_id: &str) -> MidRunMode {
        let key = format!("mid_run_mode_{}", session_key(bot_id, user_id));
        self.memory
            .recall("settings", &key)
            .await
            .ok()
            .flatten()
            .and_then(|v| MidRunMode::from_mode_str(&v))
            .unwrap_or(MidRunMode::Steer)
    }

    /// Set the MidRunMode for a bot+user session.
    pub async fn set_mid_run_mode(&self, bot_id: &str, user_id: &str, mode: MidRunMode) {
        let key = format!("mid_run_mode_{}", session_key(bot_id, user_id));
        self.memory
            .remember("settings", &key, mode.as_str(), None)
            .await
            .ok();
    }

    /// Delete the MidRunMode for a user (resets to default).
    pub async fn delete_mid_run_mode(&self, bot_id: &str, user_id: &str) {
        let key = format!("mid_run_mode_{}", session_key(bot_id, user_id));
        self.memory.forget("settings", &key).await.ok();
    }

    /// Remove one lane's cancel token (called on that lane's process_message exit).
    pub async fn clear_cancel_token(&self, bot_id: &str, user_id: &str, lane: CancelLane) {
        let key = cancel_key(bot_id, user_id, lane);
        self.cancel_token_registry.lock().await.remove(&key);
    }

    /// Fetch the context window size for the current model from the
    /// provider API and cache it. Non-fatal — uses static fallback on
    /// failure.
    pub async fn refresh_context_window_cache(&self) {
        let model = self.current_model.read().await.clone();
        let (provider, actual_model) = self.registry.resolve_model(&model);
        let client = reqwest::Client::new();
        if let Some(ctx) = provider.fetch_context_window(&client, actual_model).await {
            let mut cache = provider.config().context_window_cache.write().await;
            *cache = Some(ctx);
            tracing::info!("Context window for {}: {} tokens", actual_model, ctx);
        }
    }

    /// Process an incoming message and return the response text
    pub(crate) fn now_iso8601_static() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    /// Build LangSmith outputs for an LLM run, including completion metadata and prompt stats.
    #[allow(dead_code)]
    fn llm_run_outputs(
        completion: Option<&crate::llm::ChatCompletion>,
        prompt: &PreparedPrompt,
        retry_count: u32,
    ) -> serde_json::Value {
        let finish_reason = completion.and_then(|c| c.finish_reason.clone());
        let model = completion
            .map(|c| c.model.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let message = completion.map(|c| &c.message);

        serde_json::json!({
            "choices": [{
                "finish_reason": finish_reason,
                "message": message.map(|message| serde_json::json!({
                    "role": message.role,
                    "content": message.content,
                    "tool_calls": message.tool_calls,
                }))
            }],
            "metadata": {
                "model": model,
                "message_count": prompt.stats.prepared_message_count,
                "original_message_count": prompt.stats.original_message_count,
                "prompt_chars": prompt.stats.prepared_prompt_chars,
                "original_prompt_chars": prompt.stats.original_prompt_chars,
                "prompt_compaction_applied": prompt.stats.compaction_applied,
                "empty_response_retry_count": retry_count,
            }
        })
    }

    /// Run the agent for one turn, returning only the delivered text.
    ///
    /// Thin wrapper over [`Self::process_message_outcome`] for callers that
    /// don't care *why* a run ended (chat, portal, subagents). The
    /// scheduled-task runner uses the outcome form to distinguish a
    /// budget-exhausted run from a clean one.
    pub async fn process_message(
        &self,
        incoming: &IncomingMessage,
        tool_event_tx: Option<tokio::sync::mpsc::Sender<crate::platform::tool_notifier::ToolEvent>>,
        stream_token_tx: Option<tokio::sync::mpsc::Sender<String>>,
        tool_ui_mode: crate::tool_registry::ToolUiMode,
    ) -> Result<String> {
        Ok(self
            .process_message_outcome(
                incoming,
                tool_event_tx,
                stream_token_tx,
                tool_ui_mode,
                None,
                None,
            )
            .await?
            .text)
    }

    /// Run the agent for one turn, reporting *how* it ended alongside the text.
    ///
    /// Stop reasons matter downstream: a `MaxIterations` finish is a run that
    /// ran out of budget mid-task, which the dead-letter queue records as a
    /// human-gated failure rather than a success (ADR-0013).
    pub async fn process_message_outcome(
        &self,
        incoming: &IncomingMessage,
        tool_event_tx: Option<tokio::sync::mpsc::Sender<crate::platform::tool_notifier::ToolEvent>>,
        stream_token_tx: Option<tokio::sync::mpsc::Sender<String>>,
        tool_ui_mode: crate::tool_registry::ToolUiMode,
        continue_from: Option<crate::scheduler::checkpoint::TranscriptCheckpoint>,
        on_tool_completed: Option<crate::loop_runner::ToolCompletedHook>,
    ) -> Result<RunOutcome> {
        if let Some(cp) = continue_from {
            return self
                .process_continue_from_checkpoint(
                    incoming,
                    cp,
                    tool_event_tx,
                    stream_token_tx,
                    tool_ui_mode,
                    on_tool_completed,
                )
                .await;
        }
        // ADR-0081: a scheduled prompt carrying a `rustfox-subtasks`
        // plan never enters the parent LLM loop. Each step is its own
        // subagent (own context, own iteration budget); the parent is
        // deterministic and only collects capped digests. Legacy
        // prompts (no fence) fall through unchanged. Webhook event
        // payloads are excluded: event text is data, not a plan the
        // operator authored.
        if incoming.schedule_id.is_some() && !incoming.event_fired {
            if let Some(plan) = crate::scheduler::subtasks::parse_plan(&incoming.text) {
                return self.run_scheduled_subtask_plan(incoming, plan).await;
            }
        }
        let platform = &incoming.platform;
        let bot_id = crate::platform::normalize_bot_id(&incoming.bot_id);
        let user_id = &incoming.user_id;
        let _parsed_chat_id: ChatId = incoming
            .chat_id
            .parse::<i64>()
            .map(ChatId)
            .unwrap_or(ChatId(0));

        // Interactive history stays on this bot+user. A scheduled turn loads a
        // fresh row (ADR-0059) and does not read this chat. Cancel and TurnGate
        // still use `bot_id` / `user_id` above — the lanes do not move.
        let hist = crate::scheduler::history::llm_conversation_key(
            platform,
            bot_id,
            user_id,
            incoming.schedule_id.as_deref(),
        );
        let claim_legacy = incoming.schedule_id.is_none()
            && crate::config::Config::bot_claims_legacy_default(&self.config.bots, bot_id);
        let conversation_id = self
            .memory
            .get_or_create_conversation_with_claim(
                &hist.platform,
                &hist.bot_id,
                &hist.user_id,
                claim_legacy,
            )
            .await?;

        // Always build the system prompt from the live registry, scoped to
        // this bot's persona (§7.4). The schedule row does not change persona.
        // A voice-origin turn appends the voice-mode sentence for this call
        // only (#363). It is not written into SQLite, so the next typed turn
        // does not keep it.
        let mut current_system_prompt = self.build_system_prompt(bot_id).await;
        if incoming.voice_origin {
            let (soul, user_model) = self.soul_and_user_text(bot_id).await;
            current_system_prompt
                .push_str(&crate::asr::voice_mode_system_suffix(&soul, &user_model));
        }
        // ADR-0069: a short interactive turn sees goal/state/ack/progress only.
        // task_messages are not loaded into this history. The snapshot is a
        // delimited status block; text inside it is data, not instructions.
        if incoming.schedule_id.is_none() && incoming.background_task_id.is_none() {
            let key = session_key(bot_id, user_id);
            if let Ok(block) = self.background.snapshot_for_prompt(&key).await {
                current_system_prompt.push_str(&block);
            }
        }

        // Use ConversationManager for message construction and management
        let skills = self.skills.read().await;
        let mut cmgr = crate::conversation::ConversationManager::new(
            &self.memory,
            &hist.platform,
            &hist.bot_id,
            &hist.user_id,
            current_system_prompt.clone(),
            &skills,
            &self.config,
        )
        .await?;
        if incoming.background_task_id.is_some() {
            cmgr.set_skip_interactive_persist();
        }
        drop(skills);

        // RAG injects retrieved text into the system prompt. An event payload
        // stays in the user turn only (ADR-0068).
        if !incoming.event_fired && !incoming.text.is_empty() {
            let filtered_msgs: Vec<_> = cmgr
                .messages()
                .iter()
                .filter(|m| m.role == "user" || m.role == "assistant")
                .cloned()
                .collect();
            let rewrite_start = filtered_msgs.len().saturating_sub(6);
            let recent_for_rewrite = filtered_msgs[rewrite_start..].to_vec();

            let per_user_setting = self
                .memory
                .recall(
                    "settings",
                    &format!("query_rewrite_enabled_{}", incoming.user_id),
                )
                .await
                .unwrap_or(None);
            let rewrite_enabled = match per_user_setting.as_deref() {
                Some("true") => true,
                Some("false") => false,
                _ => self.config.memory.query_rewriter_enabled,
            };
            let llm_for_rewrite = if rewrite_enabled {
                Some(&self.llm)
            } else {
                None
            };

            if let Ok(Some(rag_block)) = crate::memory::rag::auto_retrieve_context(
                &self.memory,
                llm_for_rewrite,
                &incoming.text,
                &recent_for_rewrite,
                &conversation_id,
                self.config.memory.rag_limit,
            )
            .await
            {
                cmgr.inject_rag_context(&rag_block);
            }
        }

        // Process attachments
        let supports_vision = {
            let current = self.current_model.read().await;
            let (provider, _) = self.registry.resolve_model(&current);
            provider.supports_vision()
        };

        let (combined_text, image_parts) = cmgr
            .add_incoming(incoming, &self.config, supports_vision)
            .await?;

        // Resume after a cap stop: name the previous task explicitly
        // (in-memory only; persisted row stays the user's bare "resume").
        let combined_text = match resume_instruction(cmgr.messages(), &incoming.text) {
            Some(instruction) => format!("{combined_text}\n\n{instruction}"),
            None => combined_text,
        };

        // Build user message content — same text that add_incoming persisted
        // (user text + attachment/OCR), plus vision image parts when present.
        let user_msg_content = if image_parts.is_empty() {
            MessageContent::from_text(combined_text)
        } else {
            let mut parts: Vec<ContentPart> = Vec::new();
            if !combined_text.is_empty() {
                parts.push(ContentPart::Text {
                    text: combined_text,
                });
            }
            parts.extend(image_parts);
            MessageContent::Parts(parts)
        };

        // Push the user message to in-memory context
        let user_msg = ChatMessage {
            role: "user".to_string(),
            content: Some(user_msg_content),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        cmgr.add_user_turn(user_msg);

        // Per-turn compaction (ADR 0003 Q1 / ADR 0019 ③): runs before the
        // agentic loop at COMPACT_TRIGGER_PCT of the real provider window. compact_messages
        // may apply a second in-turn pass if still over the watermark; it
        // never trims system/soul/skill bodies (summarize history only).
        let current_model = self.current_model.read().await.clone();
        let context_window = self.registry.effective_context_window(&current_model);
        let compaction_model = self.config.learning.compaction_model.clone();
        let user_model_path = self
            .config
            .resolved_home
            .as_ref()
            .map(|h| h.join("USER.md"));
        let compact_ctx = crate::conversation::CompactionContext {
            llm: &self.llm,
            context_window,
            compaction_model: compaction_model.as_deref(),
            user_model_path: user_model_path.as_deref(),
        };
        if let Err(e) = cmgr.compact_messages(&compact_ctx).await {
            warn!(
                user_id = %user_id,
                error = %format!("{e:#}"),
                "Per-turn compaction failed"
            );
        }

        // --- LangSmith: start root chain run ---
        let chain_run_id = uuid::Uuid::new_v4().to_string();
        let ls_project = self
            .config
            .langsmith
            .as_ref()
            .map(|l| l.project.as_str())
            .unwrap_or("default")
            .to_string();

        self.langsmith.start_run(crate::langsmith::RunParams {
            id: chain_run_id.clone(),
            name: "rustfox_request".to_string(),
            run_type: crate::langsmith::RunType::Chain,
            parent_run_id: None,
            inputs: serde_json::json!({ "message": incoming.text }),
            session_name: ls_project.clone(),
            start_time: Self::now_iso8601_static(),
        });

        // Reset soul-update flag for this session
        self.soul_updated
            .store(false, std::sync::atomic::Ordering::Relaxed);

        // Register this lane's cancel token. Interactive and scheduled do not
        // share a slot (ADR-0052), so one finishing does not clear the other.
        // A background job uses `bg:{id}` and must not replace the interactive
        // token (ADR-0069).
        let lane = cancel_lane_for_schedule(incoming.schedule_id.as_deref());
        let background_id = incoming.background_task_id.clone();
        let (cancel_token, scope_key) = if let Some(id) = &background_id {
            let token = match self.background.live_token(id).await {
                Some(token) => token,
                None => self.background.begin_live(id).await,
            };
            (token, crate::background::background_scope(id))
        } else {
            (
                self.register_cancel_token(bot_id, user_id, lane).await,
                cancel_key(bot_id, user_id, lane),
            )
        };

        // Build make_ctx closure for ToolContext construction.
        // Tool UI (execute_command, send_file) goes out on this bot, not the shim.
        let turn_sender = self.sender_for_bot(bot_id).await;
        let make_ctx = {
            let sandbox_dir = self.config.sandbox.allowed_directory.clone();
            let home_dir = self.config.resolved_home.clone();
            let sender = Arc::clone(&turn_sender);
            let cancel_registry = self.cancel_registry.clone();
            let mode = tool_ui_mode;
            let turn_bot = bot_id.to_string();
            move |uid: &str, cid: &str| ToolContext {
                sandbox_dir: sandbox_dir.clone(),
                home_dir: home_dir.clone(),
                sender: sender.clone(),
                cancel_registry: cancel_registry.clone(),
                user_id: uid.to_string(),
                chat_id: cid.to_string(),
                bot_id: turn_bot.clone(),
                tool_ui_mode: mode,
            }
        };

        // §7.6: main loop resolves bots[].tools/model → agents/<persona> → defaults
        let bot_cfg = crate::persona_prompt::bot_for_prompt(&self.config, bot_id);
        let (loop_model, loop_tools) = {
            let agents = self.agents.read().await;
            let persona_skill = agents.get(bot_cfg.persona.trim());
            let persona_model = persona_skill.and_then(|s| s.model.clone());
            let persona_tools = persona_skill.map(|s| s.tools.clone()).unwrap_or_default();
            crate::peer_invoke::resolve_bot_loop_overrides(
                bot_cfg,
                persona_model.as_deref(),
                &persona_tools,
            )
        };

        let parent_tools_for_children = loop_tools.clone();
        // ADR-0036: no sticky bots[]/persona model → live Active (`current_model`),
        // not boot-frozen `registry.default_qualified_model()` via `llm.chat()`.
        // Sticky `Some` unchanged (ADR-0033). `current_model` already read above.
        // ADR-0080 M1: lane default between persona sticky and Active.
        let route_lane = if incoming.schedule_id.is_some() {
            crate::routing::Lane::Scheduled
        } else {
            crate::routing::Lane::Interactive
        };
        let (primary_model, route_reason) = crate::routing::resolve_lane_model(
            &self.config.routing,
            route_lane,
            loop_model.as_deref(),
            &current_model,
        );
        let route_starting_model = primary_model.clone();
        // Budget/compaction/tool-routing must use the loop model's own
        // window, not the Active model's, when a persona pins a model.
        let context_window = self.registry.effective_context_window(&primary_model);
        let ld = self.config.loop_detection_config();
        let loop_config = crate::loop_runner::LoopConfig {
            max_iterations: self.config.max_iterations(),
            empty_response_retry_limit: self.config.empty_response_retry_limit(),
            context_window,
            loop_detection_enabled: ld.enabled,
            loop_detection_threshold: ld.threshold,
            max_dispatches_per_subagent: self.config.max_dispatches_per_subagent(),
            interactive_loop_callback: background_id.is_none(),
            allowed_tools: loop_tools,
            langsmith_project: Some(ls_project.clone()),
            model: Some(primary_model),
            tool_event_tx,
            stream_token_tx,
            session_key: Some(crate::agent::session_key(bot_id, user_id)),
            recovery_nudge: None,
            // Interactive turns auto-continue up to 2 extra segments with
            // progress checks; scheduled runs already auto-resume externally.
            auto_continue_segments: if incoming.schedule_id.is_none() && background_id.is_none() {
                2
            } else {
                0
            },
        };

        // §7.5: main loop can peer-invoke (depth/cycle + via attribution).
        // Seed with bot_id (canonical); persona aliases resolve to this key.
        let root_stack = vec![bot_id.to_string()];
        // Subagent loops hang tool/llm children on this same chain. They do not
        // open a second rustfox_request parent.
        let turn_trace = crate::loop_runner::TurnTrace {
            chain_run_id: chain_run_id.clone(),
            project: ls_project.clone(),
        };
        let special_handler = {
            let self_weak = self.self_weak.clone();
            let parent_stack = root_stack.clone();
            let turn_trace = turn_trace.clone();
            let parent_tools = parent_tools_for_children;
            move |name: &str, args: &Value, user_id: &str, chat_id: &str| {
                let name_owned = name.to_string();
                let args_owned = args.clone();
                let self_weak = self_weak.clone();
                let parent_stack = parent_stack.clone();
                let user_id = user_id.to_string();
                let chat_id = chat_id.to_string();
                let turn_trace = turn_trace.clone();
                let parent_tools = parent_tools.clone();
                Box::pin(async move {
                    match name_owned.as_str() {
                        "invoke_agent" => {
                            let agent = match self_weak.upgrade() {
                                Some(a) => a,
                                None => return Some("Agent is shutting down".to_string()),
                            };
                            Some(
                                agent
                                    .handle_invoke_agent_tool(
                                        &args_owned,
                                        parent_stack,
                                        &user_id,
                                        &chat_id,
                                        Some(turn_trace.clone()),
                                        parent_tools,
                                    )
                                    .await,
                            )
                        }
                        "spawn_agents" => {
                            let agent = match self_weak.upgrade() {
                                Some(a) => a,
                                None => return Some("Agent is shutting down".to_string()),
                            };
                            Some(
                                agent
                                    .execute_spawn_agents(
                                        &args_owned,
                                        parent_stack,
                                        &user_id,
                                        &chat_id,
                                        Some(turn_trace),
                                        parent_tools,
                                    )
                                    .await,
                            )
                        }
                        _ => None,
                    }
                }) as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
            }
        };

        // ADR-0020 / ADR-0052: steer drain only for an interactive turn in Steer
        // mode. Scheduled runs never get a steer source. TurnGate::drain_for
        // (Scheduled) is empty even if called. /mode queue leaves pending for
        // finish_user instead.
        let mut agentic = crate::loop_runner::AgenticLoop::new(
            &self.llm,
            &self.tool_registry,
            &self.mcp,
            &loop_config,
            Some(cancel_token.clone()),
            Some(chain_run_id.clone()),
            Some(&self.langsmith),
            turn_sender.as_ref() as &dyn PlatformSender,
            Box::new(make_ctx),
            Some(Box::new(special_handler)),
        )
        .with_work_verification(incoming.schedule_id.is_some())
        .with_routing(self.config.routing.clone(), route_lane);
        if incoming.schedule_id.is_none() && background_id.is_none() {
            let weak = self.self_weak.clone();
            let platform = incoming.platform.clone();
            let detach_bot = bot_id.to_string();
            let detach_user = user_id.to_string();
            let detach_chat = incoming.chat_id.clone();
            let detach_name = incoming.user_name.clone();
            agentic = agentic.with_detach(Box::new(move |handoff| {
                let weak = weak.clone();
                let platform = platform.clone();
                let detach_bot = detach_bot.clone();
                let detach_user = detach_user.clone();
                let detach_chat = detach_chat.clone();
                let detach_name = detach_name.clone();
                Box::pin(async move {
                    let Some(agent) = weak.upgrade() else {
                        return crate::loop_runner::DetachHostResult::Failed {
                            reason: "agent is shutting down".to_string(),
                        };
                    };
                    match agent
                        .detach_remaining(
                            &platform,
                            &detach_bot,
                            &detach_user,
                            &detach_chat,
                            &detach_name,
                            handoff,
                        )
                        .await
                    {
                        Ok(result) => result,
                        Err(err) => crate::loop_runner::DetachHostResult::Failed {
                            reason: format!("{err:#}"),
                        },
                    }
                })
            }));
        }
        if let Some(id) = background_id.clone() {
            let hub = std::sync::Arc::clone(&self.background);
            agentic = agentic.with_steer(Box::new(move || {
                let hub = std::sync::Arc::clone(&hub);
                let id = id.clone();
                Box::pin(async move {
                    hub.drain_steers(&id)
                        .await
                        .into_iter()
                        .map(|text| ChatMessage {
                            role: "user".to_string(),
                            content: Some(MessageContent::Text(format!("[Steer] {text}"))),
                            tool_calls: None,
                            tool_call_id: None,
                            reasoning_content: None,
                        })
                        .collect()
                })
            }));
        } else if attach_steer(
            incoming.schedule_id.as_deref(),
            self.get_mid_run_mode(bot_id, user_id).await,
        ) {
            let weak = self.self_weak.clone();
            let key = session_key(bot_id, user_id);
            let conv_id = conversation_id.clone();
            let vision = supports_vision;
            let steer_bot_id = bot_id.to_string();
            agentic = agentic.with_steer(Box::new(move || {
                let weak = weak.clone();
                let key = key.clone();
                let conv_id = conv_id.clone();
                let steer_bot_id = steer_bot_id.clone();
                Box::pin(async move {
                    let Some(agent) = weak.upgrade() else {
                        return Vec::new();
                    };
                    agent
                        .drain_steer_messages(&key, &conv_id, vision, &steer_bot_id)
                        .await
                })
            }));
        }
        if let Some(hook) = on_tool_completed {
            agentic = agentic.with_tool_completed(hook);
        }
        let mut container = crate::loop_runner::MessageContainer::Conversation(Box::new(cmgr));
        let outcome = CANCEL_SCOPE
            .scope(
                scope_key,
                agentic.run(&mut container, user_id, &incoming.chat_id),
            )
            .await;

        let mut detached = false;
        let (text, stop, transcript, rewritten_by_guard, resumable) = match outcome {
            Ok(crate::loop_runner::LoopOutcome::FinalResponse {
                text: final_content,
                iterations,
                rewritten_by_guard,
                resumable,
            }) => {
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: Some(serde_json::json!({
                        "response": final_content,
                        "iterations": iterations,
                    })),
                    error: None,
                    end_time: Self::now_iso8601_static(),
                });
                let transcript = transcript_from_loop(
                    incoming.schedule_id.is_some(),
                    crate::scheduler::checkpoint::ScheduledLoopStop::Final {
                        rewritten: rewritten_by_guard.is_some(),
                        iterations,
                    },
                    &container,
                );
                let final_content = if resumable {
                    format!(
                        "{final_content}\n\n[Stopped before final verification. Say resume to continue from here.]"
                    )
                } else {
                    final_content
                };
                (
                    final_content,
                    RunStop::FinalResponse,
                    transcript,
                    rewritten_by_guard,
                    resumable,
                )
            }
            Ok(crate::loop_runner::LoopOutcome::Cancelled { iterations }) => {
                info!(
                    user_id = %user_id,
                    "Processing cancelled by user — returning partial result"
                );
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: None,
                    error: Some("Cancelled by user".to_string()),
                    end_time: Self::now_iso8601_static(),
                });
                // ADR-0039: snapshot transcript on scheduled cancel so the
                // timeout human-gate can persist a continue checkpoint.
                let transcript = transcript_from_loop(
                    incoming.schedule_id.is_some(),
                    crate::scheduler::checkpoint::ScheduledLoopStop::Cancelled { iterations },
                    &container,
                );
                (
                    "Processing was cancelled.".to_string(),
                    RunStop::Cancelled,
                    transcript,
                    None,
                    false,
                )
            }
            Ok(crate::loop_runner::LoopOutcome::MaxIterations) => {
                let cap = self.config.max_iterations();
                // Fresh run (and a missing-checkpoint replay) was granted the
                // full cap, then exhausted it.
                let accounting =
                    crate::scheduler::checkpoint::accounting_after_max_iterations(cap, None);
                warn!(
                    user_id = %user_id,
                    used = accounting.used,
                    remaining = accounting.remaining,
                    cap = accounting.cap,
                    "Reached max iterations without final text response"
                );
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: None,
                    error: Some(crate::scheduler::checkpoint::max_iterations_run_reason(
                        accounting.used,
                        accounting.remaining,
                        accounting.cap,
                    )),
                    end_time: Self::now_iso8601_static(),
                });
                // ADR-0054: max-iterations is a continuable gate, same snapshot
                // shape as the timeout path. Chat stays None. #360 tags the
                // snapshot so Retry grants a fresh full budget.
                let transcript = transcript_from_loop(
                    incoming.schedule_id.is_some(),
                    crate::scheduler::checkpoint::ScheduledLoopStop::MaxIterations {
                        iterations: cap,
                    },
                    &container,
                );
                let cap_text = crate::scheduler::checkpoint::max_iterations_user_text(
                    accounting.used,
                    accounting.remaining,
                    accounting.cap,
                );
                // Interactive: surface the best draft already produced (and
                // persist it via history) instead of only a generic cap
                // message, so "resume" later still has the findings.
                let text = if incoming.schedule_id.is_none() {
                    match crate::loop_runner::best_draft(&container.messages_snapshot()) {
                        Some(draft) => format!(
                            "{draft}\n\n[Stopped at the iteration cap before final verification. Say resume to continue from here.]"
                        ),
                        None => cap_text,
                    }
                } else {
                    cap_text
                };
                (text, RunStop::MaxIterations, transcript, None, true)
            }
            Ok(crate::loop_runner::LoopOutcome::Detached { visible }) => {
                detached = true;
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id.clone(),
                    outputs: Some(serde_json::json!({ "detached": true })),
                    error: None,
                    end_time: Self::now_iso8601_static(),
                });
                (visible, RunStop::FinalResponse, None, None, false)
            }
            Err(e) => {
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: None,
                    error: Some(format!("{:#}", e)),
                    end_time: Self::now_iso8601_static(),
                });
                self.finish_background_loop(&background_id, &mut container)
                    .await;
                if background_id.is_none() {
                    self.clear_cancel_token(bot_id, user_id, lane).await;
                }
                return Err(e);
            }
        };
        crate::routing::record_run(crate::routing::RouteRecord {
            lane: route_lane,
            starting_model: route_starting_model.clone(),
            reason: route_reason,
            escalated: text.contains("☁️ escalated:"),
            final_model: if text.contains("☁️ escalated:") {
                self.config
                    .routing
                    .escalate_to()
                    .unwrap_or(&route_starting_model)
                    .to_string()
            } else {
                route_starting_model.clone()
            },
        });
        self.finish_background_loop(&background_id, &mut container)
            .await;
        if background_id.is_none() {
            self.clear_cancel_token(bot_id, user_id, lane).await;
        }

        // Every Ok reply is sent to the chat, so interactive history keeps it
        // too (final, cancelled, or max iterations). A scheduled run does not
        // persist this turn onto the interactive conversation (ADR-0059).
        // A background job's final row is written by the runner after CAS.
        if incoming.schedule_id.is_none() && background_id.is_none() && !detached {
            if stop == RunStop::MaxIterations || resumable {
                // Persist findings/checkpoint into conversation history:
                // tool traffic is not saved, so without this a later
                // "resume" sees only chat turns + the cap failure and
                // re-derives everything (2026-12-15 resume trace).
                let checkpoint = ChatMessage {
                    role: "system".to_string(),
                    content: Some(MessageContent::from_text(format!(
                        "[CHECKPOINT]\n{}",
                        crate::loop_runner::checkpoint_summary(&container.messages_snapshot(), 0,)
                    ))),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                };
                self.memory
                    .save_message(&conversation_id, &checkpoint)
                    .await?;
            }
            let save_msg = ChatMessage {
                role: "assistant".to_string(),
                content: Some(MessageContent::from_text(text.clone())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            };
            self.memory
                .save_message(&conversation_id, &save_msg)
                .await?;
        }

        Ok(RunOutcome {
            text,
            stop,
            transcript,
            rewritten_by_guard,
            detached,
        })
    }

    /// ADR-0081: run a scheduled subtask plan. Steps dispatch
    /// sequentially as subagents, each with fresh messages and its own
    /// iteration budget (separately counted; the deterministic parent
    /// spends none and only receives capped digests). The scheduled
    /// cancel lane is registered exactly as for a normal scheduled
    /// turn, and its token reaches every step loop, so the runner's
    /// wall-clock timeout cancels the in-flight step and no further
    /// step starts. An invalid plan is a hard `Err` (fail closed, no
    /// silent fallback to one giant parent loop); a plan whose every
    /// step failed is also `Err` so the run row records `failed`
    /// instead of `completed`. Partial failure returns the digest
    /// report with the failed steps marked.
    async fn run_scheduled_subtask_plan(
        &self,
        incoming: &IncomingMessage,
        plan: Result<crate::scheduler::subtasks::SubtaskPlan, String>,
    ) -> Result<RunOutcome> {
        let plan = plan.map_err(|e| anyhow::anyhow!("scheduled subtask plan invalid: {e}"))?;
        let bot_id = crate::platform::normalize_bot_id(&incoming.bot_id).to_string();
        let user_id = incoming.user_id.clone();
        let chat_id = incoming.chat_id.clone();
        let lane = CancelLane::Scheduled;
        let cancel_token = self.register_cancel_token(&bot_id, &user_id, lane).await;

        // Same parent tool cap the scheduled parent loop would have:
        // bots[].tools / persona tools, else unrestricted.
        let bot_cfg = crate::persona_prompt::bot_for_prompt(&self.config, &bot_id);
        let persona = bot_cfg.persona.trim().to_string();
        let parent_tools = {
            let agents = self.agents.read().await;
            let persona_tools = agents
                .get(&persona)
                .map(|s| s.tools.clone())
                .unwrap_or_default();
            crate::peer_invoke::resolve_bot_loop_overrides(bot_cfg, None, &persona_tools).1
        };

        info!(
            schedule_id = incoming.schedule_id.as_deref().unwrap_or(""),
            steps = plan.steps.len(),
            config_cap = self.config.max_iterations(),
            "scheduled subtask plan: dispatching steps as subagents (parent spends 0 iterations)"
        );

        let Some(agent) = self.self_weak.upgrade() else {
            self.clear_cancel_token(&bot_id, &user_id, lane).await;
            anyhow::bail!("agent is shutting down; scheduled subtask plan not started");
        };
        let step_cancel = cancel_token.clone();
        let step_bot_id = bot_id.clone();
        let step_user_id = user_id.clone();
        let cancelled = {
            let token = cancel_token.clone();
            move || token.is_cancelled()
        };
        let run = crate::scheduler::subtasks::run_plan(
            &plan,
            self.config.max_iterations(),
            cancelled,
            move |dispatch| {
                let agent = Arc::clone(&agent);
                let parent_tools = parent_tools.clone();
                let cancel_token = step_cancel.clone();
                let bot_id = step_bot_id.clone();
                let persona = persona.clone();
                let user_id = step_user_id.clone();
                let chat_id = chat_id.clone();
                async move {
                    let step = &dispatch.step;
                    // A step naming the owning bot/persona would be a
                    // self-invoke; the peer guard rejects that in the
                    // tool path, so reject it here too.
                    if let Some(name) = step.agent.as_deref().map(str::trim) {
                        if name == bot_id || name == persona {
                            return format!(
                                "Peer invoke rejected: subtask step names its own bot '{name}'"
                            );
                        }
                    }
                    let delivery = crate::peer_invoke::ToolDelivery {
                        bot_id: bot_id.clone(),
                        user_id: user_id.clone(),
                        chat_id: chat_id.clone(),
                        record_on_bot: false,
                    };
                    let system_prompt = step.system_prompt.as_deref().unwrap_or(
                        "You are a focused subagent completing one step of a scheduled job.",
                    );
                    agent
                        .run_subagent_with_budget(
                            step.agent.as_deref(),
                            system_prompt,
                            &dispatch.prompt,
                            step.model.as_deref(),
                            step.tools.clone(),
                            vec![bot_id],
                            delivery,
                            None,
                            parent_tools,
                            Some(dispatch.budget),
                            Some(cancel_token),
                        )
                        .await
                }
            },
        )
        .await;

        let was_cancelled = cancel_token.is_cancelled();
        self.clear_cancel_token(&bot_id, &user_id, lane).await;
        let text = run.assemble(plan.steps.len());
        if was_cancelled {
            return Ok(RunOutcome {
                text,
                stop: RunStop::Cancelled,
                transcript: None,
                rewritten_by_guard: None,
                detached: false,
            });
        }
        if run.all_failed() {
            anyhow::bail!("all scheduled subtask steps failed:\n{text}");
        }
        Ok(RunOutcome {
            text,
            stop: RunStop::FinalResponse,
            transcript: None,
            rewritten_by_guard: None,
            detached: false,
        })
    }

    /// ADR-0039 / #360: resume a scheduled run from a transcript checkpoint.
    /// Restores messages (with interrupted stubs for dangling tools). An
    /// IterationStall / max-iterations checkpoint gets a fresh full
    /// `max_iterations`. Timeout and guard-rewrite keep
    /// `max(cap − used, 1)`.
    async fn process_continue_from_checkpoint(
        &self,
        incoming: &IncomingMessage,
        checkpoint: crate::scheduler::checkpoint::TranscriptCheckpoint,
        tool_event_tx: Option<tokio::sync::mpsc::Sender<crate::platform::tool_notifier::ToolEvent>>,
        stream_token_tx: Option<tokio::sync::mpsc::Sender<String>>,
        tool_ui_mode: crate::tool_registry::ToolUiMode,
        on_tool_completed: Option<crate::loop_runner::ToolCompletedHook>,
    ) -> Result<RunOutcome> {
        let bot_id = crate::platform::normalize_bot_id(&incoming.bot_id);
        let user_id = &incoming.user_id;
        let used = checkpoint.iteration;
        let messages = checkpoint.messages_for_continue();
        // #360: only an IterationStall / max-iterations checkpoint resets the
        // loop budget to the full configured cap. Timeout and guard-rewrite
        // keep max(cap − used, 1). The transcript (messages + dangling stubs)
        // is unchanged either way.
        let cap = self.config.max_iterations();
        let budget = crate::scheduler::checkpoint::continue_iteration_budget(
            cap,
            used,
            checkpoint.stop_kind,
        );

        let lane = cancel_lane_for_schedule(incoming.schedule_id.as_deref());
        let background_id = incoming.background_task_id.clone();
        let (cancel_token, scope_key) = if let Some(id) = &background_id {
            let token = match self.background.live_token(id).await {
                Some(token) => token,
                None => self.background.begin_live(id).await,
            };
            (token, crate::background::background_scope(id))
        } else {
            (
                self.register_cancel_token(bot_id, user_id, lane).await,
                cancel_key(bot_id, user_id, lane),
            )
        };
        let turn_sender = self.sender_for_bot(bot_id).await;
        let make_ctx = {
            let sandbox_dir = self.config.sandbox.allowed_directory.clone();
            let home_dir = self.config.resolved_home.clone();
            let sender = Arc::clone(&turn_sender);
            let cancel_registry = self.cancel_registry.clone();
            let mode = tool_ui_mode;
            let turn_bot = bot_id.to_string();
            move |uid: &str, cid: &str| ToolContext {
                sandbox_dir: sandbox_dir.clone(),
                home_dir: home_dir.clone(),
                sender: sender.clone(),
                cancel_registry: cancel_registry.clone(),
                user_id: uid.to_string(),
                chat_id: cid.to_string(),
                bot_id: turn_bot.clone(),
                tool_ui_mode: mode,
            }
        };

        let bot_cfg = crate::persona_prompt::bot_for_prompt(&self.config, bot_id);
        let (loop_model, loop_tools) = {
            let agents = self.agents.read().await;
            let persona_skill = agents.get(bot_cfg.persona.trim());
            let persona_model = persona_skill.and_then(|s| s.model.clone());
            let persona_tools = persona_skill.map(|s| s.tools.clone()).unwrap_or_default();
            crate::peer_invoke::resolve_bot_loop_overrides(
                bot_cfg,
                persona_model.as_deref(),
                &persona_tools,
            )
        };
        let current_model = self.current_model.read().await.clone();
        let (primary_model, _route_reason) = crate::routing::resolve_lane_model(
            &self.config.routing,
            crate::routing::Lane::Interactive,
            loop_model.as_deref(),
            &current_model,
        );
        // Budget/compaction/tool-routing must use the loop model's own
        // window, not the Active model's, when a persona pins a model.
        let context_window = self.registry.effective_context_window(&primary_model);
        let ld = self.config.loop_detection_config();
        let ls_project = self
            .config
            .langsmith
            .as_ref()
            .map(|l| l.project.as_str())
            .unwrap_or("default")
            .to_string();
        let chain_run_id = uuid::Uuid::new_v4().to_string();
        self.langsmith.start_run(crate::langsmith::RunParams {
            id: chain_run_id.clone(),
            name: "rustfox_request_continue".to_string(),
            run_type: crate::langsmith::RunType::Chain,
            parent_run_id: None,
            inputs: serde_json::json!({
                "continue": true,
                "prior_iterations": used,
            }),
            session_name: ls_project.clone(),
            start_time: Self::now_iso8601_static(),
        });

        let loop_config = crate::loop_runner::LoopConfig {
            max_iterations: budget,
            empty_response_retry_limit: self.config.empty_response_retry_limit(),
            context_window,
            loop_detection_enabled: ld.enabled,
            loop_detection_threshold: ld.threshold,
            max_dispatches_per_subagent: self.config.max_dispatches_per_subagent(),
            interactive_loop_callback: background_id.is_none(),
            allowed_tools: loop_tools,
            langsmith_project: Some(ls_project),
            model: Some(primary_model),
            tool_event_tx,
            stream_token_tx,
            session_key: Some(crate::agent::session_key(bot_id, user_id)),
            recovery_nudge: None,
            auto_continue_segments: 0,
        };

        // Continue path does not peer-invoke special tools beyond the registry;
        // scheduled continue is the same tool surface as a fresh scheduled turn.
        let parent_tools_for_children = loop_config.allowed_tools.clone();
        let root_stack = vec![bot_id.to_string()];
        let turn_trace = crate::loop_runner::TurnTrace {
            chain_run_id: chain_run_id.clone(),
            project: loop_config
                .langsmith_project
                .clone()
                .unwrap_or_else(|| "default".to_string()),
        };
        let special_handler = {
            let self_weak = self.self_weak.clone();
            let parent_stack = root_stack.clone();
            let turn_trace = turn_trace.clone();
            let parent_tools = parent_tools_for_children;
            move |name: &str, args: &Value, user_id: &str, chat_id: &str| {
                let name_owned = name.to_string();
                let args_owned = args.clone();
                let self_weak = self_weak.clone();
                let parent_stack = parent_stack.clone();
                let user_id = user_id.to_string();
                let chat_id = chat_id.to_string();
                let turn_trace = turn_trace.clone();
                let parent_tools = parent_tools.clone();
                Box::pin(async move {
                    match name_owned.as_str() {
                        "invoke_agent" => {
                            let agent = match self_weak.upgrade() {
                                Some(a) => a,
                                None => return Some("Agent is shutting down".to_string()),
                            };
                            Some(
                                agent
                                    .handle_invoke_agent_tool(
                                        &args_owned,
                                        parent_stack,
                                        &user_id,
                                        &chat_id,
                                        Some(turn_trace.clone()),
                                        parent_tools,
                                    )
                                    .await,
                            )
                        }
                        _ => None,
                    }
                }) as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
            }
        };

        let mut agentic = crate::loop_runner::AgenticLoop::new(
            &self.llm,
            &self.tool_registry,
            &self.mcp,
            &loop_config,
            Some(cancel_token),
            Some(chain_run_id.clone()),
            Some(&self.langsmith),
            turn_sender.as_ref() as &dyn PlatformSender,
            Box::new(make_ctx),
            Some(Box::new(special_handler)),
        )
        .with_work_verification(incoming.schedule_id.is_some());
        if incoming.schedule_id.is_none() && background_id.is_none() {
            let weak = self.self_weak.clone();
            let platform = incoming.platform.clone();
            let detach_bot = bot_id.to_string();
            let detach_user = user_id.to_string();
            let detach_chat = incoming.chat_id.clone();
            let detach_name = incoming.user_name.clone();
            agentic = agentic.with_detach(Box::new(move |handoff| {
                let weak = weak.clone();
                let platform = platform.clone();
                let detach_bot = detach_bot.clone();
                let detach_user = detach_user.clone();
                let detach_chat = detach_chat.clone();
                let detach_name = detach_name.clone();
                Box::pin(async move {
                    let Some(agent) = weak.upgrade() else {
                        return crate::loop_runner::DetachHostResult::Failed {
                            reason: "agent is shutting down".to_string(),
                        };
                    };
                    match agent
                        .detach_remaining(
                            &platform,
                            &detach_bot,
                            &detach_user,
                            &detach_chat,
                            &detach_name,
                            handoff,
                        )
                        .await
                    {
                        Ok(result) => result,
                        Err(err) => crate::loop_runner::DetachHostResult::Failed {
                            reason: format!("{err:#}"),
                        },
                    }
                })
            }));
        }
        if let Some(id) = background_id.clone() {
            let hub = std::sync::Arc::clone(&self.background);
            agentic = agentic.with_steer(Box::new(move || {
                let hub = std::sync::Arc::clone(&hub);
                let id = id.clone();
                Box::pin(async move {
                    hub.drain_steers(&id)
                        .await
                        .into_iter()
                        .map(|text| ChatMessage {
                            role: "user".to_string(),
                            content: Some(MessageContent::Text(format!("[Steer] {text}"))),
                            tool_calls: None,
                            tool_call_id: None,
                            reasoning_content: None,
                        })
                        .collect()
                })
            }));
        }
        if let Some(hook) = on_tool_completed {
            agentic = agentic.with_tool_completed(hook);
        }
        let mut container = crate::loop_runner::MessageContainer::Plain(messages);
        let outcome = CANCEL_SCOPE
            .scope(
                scope_key,
                agentic.run(&mut container, user_id, &incoming.chat_id),
            )
            .await;

        let (text, stop, transcript, rewritten_by_guard) = match outcome {
            Ok(crate::loop_runner::LoopOutcome::FinalResponse {
                text: final_content,
                iterations,
                rewritten_by_guard,
                resumable: _,
            }) => {
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: Some(serde_json::json!({
                        "response": final_content,
                        "iterations": used.saturating_add(iterations),
                    })),
                    error: None,
                    end_time: Self::now_iso8601_static(),
                });
                let transcript = transcript_from_loop(
                    incoming.schedule_id.is_some(),
                    crate::scheduler::checkpoint::ScheduledLoopStop::Final {
                        rewritten: rewritten_by_guard.is_some(),
                        iterations: used.saturating_add(iterations),
                    },
                    &container,
                );
                (
                    final_content,
                    RunStop::FinalResponse,
                    transcript,
                    rewritten_by_guard,
                )
            }
            Ok(crate::loop_runner::LoopOutcome::Cancelled { iterations }) => {
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: None,
                    error: Some("Cancelled during continue".to_string()),
                    end_time: Self::now_iso8601_static(),
                });
                let transcript = transcript_from_loop(
                    incoming.schedule_id.is_some(),
                    crate::scheduler::checkpoint::ScheduledLoopStop::Cancelled {
                        iterations: used.saturating_add(iterations),
                    },
                    &container,
                );
                (
                    "Processing was cancelled.".to_string(),
                    RunStop::Cancelled,
                    transcript,
                    None,
                )
            }
            Ok(crate::loop_runner::LoopOutcome::MaxIterations) => {
                let accounting = crate::scheduler::checkpoint::accounting_after_max_iterations(
                    cap,
                    Some(&checkpoint),
                );
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: None,
                    error: Some(crate::scheduler::checkpoint::max_iterations_run_reason(
                        accounting.used,
                        accounting.remaining,
                        accounting.cap,
                    )),
                    end_time: Self::now_iso8601_static(),
                });
                let transcript = transcript_from_loop(
                    incoming.schedule_id.is_some(),
                    crate::scheduler::checkpoint::ScheduledLoopStop::MaxIterations {
                        iterations: used.saturating_add(budget),
                    },
                    &container,
                );
                (
                    crate::scheduler::checkpoint::max_iterations_user_text(
                        accounting.used,
                        accounting.remaining,
                        accounting.cap,
                    ),
                    RunStop::MaxIterations,
                    transcript,
                    None,
                )
            }
            Ok(crate::loop_runner::LoopOutcome::Detached { visible }) => {
                (visible, RunStop::FinalResponse, None, None)
            }
            Err(e) => {
                self.langsmith.end_run(crate::langsmith::EndRunParams {
                    id: chain_run_id,
                    outputs: None,
                    error: Some(format!("{:#}", e)),
                    end_time: Self::now_iso8601_static(),
                });
                self.finish_background_loop(&background_id, &mut container)
                    .await;
                if background_id.is_none() {
                    self.clear_cancel_token(bot_id, user_id, lane).await;
                }
                return Err(e);
            }
        };
        self.finish_background_loop(&background_id, &mut container)
            .await;
        if background_id.is_none() {
            self.clear_cancel_token(bot_id, user_id, lane).await;
        }
        Ok(RunOutcome {
            text,
            stop,
            transcript,
            rewritten_by_guard,
            detached: false,
        })
    }

    /// Routing identity for a schedule fire: the owning bot and the user stored
    /// on the row. Not another bot, and not a shared cron thread.
    ///
    /// The prompt is tagged with the schedule id. LLM history for this turn is
    /// a fresh schedule conversation ([`crate::scheduler::history::llm_conversation_key`]),
    /// not this chat. Cancel keys stay on this `bot_id` / `user_id` (ADR-0052).
    /// The prompt and the result are not written back into the interactive
    /// conversation. Telegram notify is the runner's reply, not this identity.
    pub fn scheduled_incoming(task: &ScheduledTask) -> crate::platform::IncomingMessage {
        crate::platform::IncomingMessage {
            platform: task.platform.clone(),
            bot_id: crate::platform::normalize_bot_id(&task.bot_id).to_string(),
            user_id: task.user_id.clone(),
            chat_id: task.chat_id.clone(),
            user_name: String::new(),
            text: crate::scheduler::history::with_schedule_id(&task.id, &task.prompt),
            attachments: vec![],
            schedule_id: Some(task.id.clone()),
            device_id: None,
            device_room: None,
            device_fw: None,
            voice_origin: false,
            voice_spoken_lang: None,
            event_fired: false,
            background_task_id: None,
        }
    }

    /// Webhook event as a scheduled job (ADR-0068). Same isolation as
    /// [`Self::scheduled_incoming`]: `schedule_id` is set, so the turn does not
    /// enter the interactive conversation.
    pub fn event_job_request(&self, fire: &crate::event_trigger::EventFire) -> ScheduledJobRequest {
        let bot_id = crate::platform::normalize_bot_id(&fire.trigger.bot_id).to_string();
        let incoming = crate::platform::IncomingMessage {
            platform: fire.trigger.platform.clone(),
            bot_id: bot_id.clone(),
            user_id: fire.trigger.user_id.clone(),
            chat_id: fire.trigger.chat_id.clone(),
            user_name: String::new(),
            text: crate::scheduler::history::with_schedule_id(&fire.trigger.id, &fire.user_text),
            attachments: vec![],
            schedule_id: Some(fire.trigger.id.clone()),
            device_id: None,
            device_room: None,
            device_fw: None,
            voice_origin: false,
            voice_spoken_lang: None,
            event_fired: true,
            background_task_id: None,
        };
        let owning_telegram_bot = {
            let guard = self
                .telegram_bots
                .read()
                .unwrap_or_else(|err| err.into_inner());
            crate::scheduler::reminders::owning_bot(&bot_id, &guard).cloned()
        };
        ScheduledJobRequest {
            incoming,
            task_id: fire.trigger.id.clone(),
            is_recurring: false,
            task_store: self.task_store.clone(),
            rerun_id: None,
            owning_telegram_bot,
            continue_from: None,
            scheduled_for: None,
            event_fired: true,
            existing_run_id: Some(fire.run_id.clone()),
        }
    }

    /// Build the fire closure shared by every scheduled-task arming path
    /// (startup restore, Telegram tool, portal CRUD). Dispatches a synthetic
    /// agent turn to the background job runner; the response delivery is the
    /// runner's `reply_to` choice, so no platform-specific delivery logic
    /// lives here. `bot` is passed in (rather than read from self) because
    /// the closure must own an Arc and callers like `restore_scheduled_tasks`
    /// run against `&self`.
    pub(crate) fn build_fire_closure(
        job_tx: tokio::sync::mpsc::UnboundedSender<ScheduledJobRequest>,
        _bot: Arc<Bot>,
        telegram_bots: Arc<std::sync::RwLock<std::collections::HashMap<String, Arc<Bot>>>>,
        store: ScheduledTaskStore,
        task: &ScheduledTask,
    ) -> impl Fn(chrono::DateTime<chrono::Utc>) -> Pin<Box<dyn Future<Output = ()> + Send>>
           + Send
           + Sync
           + 'static {
        let task_for_fire = task.clone();
        let is_recurring = task.trigger_type == "recurring";
        move |fired_at| {
            let tx = job_tx.clone();
            let bots = Arc::clone(&telegram_bots);
            let store = store.clone();
            let task_for_fire = task_for_fire.clone();
            let recurring = is_recurring;
            Box::pin(async move {
                // #335: do not write `next_run_at` here. This closure runs when
                // the one-shot wakes, often ~1s before the armed tick, and
                // `refresh_next_run_at(now)` would store that tick. The runner
                // advances the column after `update_run`, using `fired_at`.
                let incoming = Self::scheduled_incoming(&task_for_fire);
                let owning_telegram_bot = {
                    let guard = bots.read().unwrap_or_else(|e| e.into_inner());
                    crate::scheduler::reminders::owning_bot(&incoming.bot_id, &guard).cloned()
                };
                let req = ScheduledJobRequest {
                    task_id: task_for_fire.id.clone(),
                    incoming,
                    owning_telegram_bot,
                    is_recurring: recurring,
                    task_store: store,
                    rerun_id: None,
                    continue_from: None,
                    scheduled_for: Some(fired_at),
                    event_fired: false,
                    existing_run_id: None,
                };
                if let Err(e) = tx.send(req) {
                    tracing::error!("Failed to dispatch scheduled job: {}", e);
                }
            }) as Pin<Box<dyn Future<Output = ()> + Send>>
        }
    }

    /// Build the dispatch payload for a dead-letter re-fire (ADR-0013).
    /// Mirrors [`Self::build_fire_closure`] exactly (same synthetic
    /// IncomingMessage shape) so the agent processes a re-run identically to
    /// a cron-fired run — the only difference is `rerun_id`, which tells the
    /// runner to resolve the queue row on outcome. Public so main's watchdog
    /// can dispatch without reaching into internals.
    pub fn build_rerun_request(
        job_tx: &tokio::sync::mpsc::UnboundedSender<ScheduledJobRequest>,
        telegram_bots: &std::collections::HashMap<String, Arc<Bot>>,
        store: ScheduledTaskStore,
        task: &ScheduledTask,
        rerun_id: &str,
        continue_from: Option<crate::scheduler::checkpoint::TranscriptCheckpoint>,
    ) -> Result<()> {
        let incoming = Self::scheduled_incoming(task);
        let owning_telegram_bot =
            crate::scheduler::reminders::owning_bot(&incoming.bot_id, telegram_bots).cloned();
        let req = ScheduledJobRequest {
            incoming,
            owning_telegram_bot,
            is_recurring: task.trigger_type == "recurring",
            task_store: store,
            task_id: task.id.clone(),
            rerun_id: Some(rerun_id.to_string()),
            continue_from,
            scheduled_for: None,
            event_fired: false,
            existing_run_id: None,
        };
        job_tx.send(req).context("Failed to dispatch rerun")?;
        Ok(())
    }

    /// Claim one queued re-run then dispatch (ADR-0013 watchdog path;
    /// ADR-0040 human Retry sync kick). Same order as the hourly sweep:
    /// load task → abandon if missing/inactive → `mark_dispatched` →
    /// [`Self::build_rerun_request`].
    pub async fn claim_and_dispatch_rerun(
        queue: &crate::scheduler::reruns::RerunQueue,
        store: &ScheduledTaskStore,
        job_tx: &tokio::sync::mpsc::UnboundedSender<ScheduledJobRequest>,
        telegram_bots: &std::collections::HashMap<String, Arc<Bot>>,
        row: &crate::scheduler::reruns::PendingRerun,
    ) -> Result<()> {
        let task = match store.get_by_id(&row.task_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                let _ = queue.mark_abandoned(&row.id).await;
                anyhow::bail!("rerun {}: task {} missing — abandoned", row.id, row.task_id);
            }
            Err(e) => {
                return Err(e).context("rerun task lookup failed");
            }
        };
        if task.status != "active" || task.deleted_at.is_some() {
            tracing::info!(
                "Rerun {} skipped: task {} is {} — abandoning",
                row.id,
                row.task_id,
                task.status
            );
            let _ = queue.mark_abandoned(&row.id).await;
            return Ok(());
        }
        // ADR-0039: load checkpoint if present → continue; else full replay.
        // Clear only after successful dispatch so a failed kick can still continue.
        let checkpoints = crate::scheduler::checkpoint::CheckpointStore::new(queue.connection());
        let continue_from = match checkpoints.get(&row.id).await {
            Ok(cp) => cp,
            Err(e) => {
                tracing::warn!(
                    error = %format!("{e:#}"),
                    queue_id = %row.id,
                    "failed to load transcript checkpoint — falling back to full replay"
                );
                None
            }
        };
        // P0 #1 / ADR-0040 Q7: claim *before* send.
        queue
            .mark_dispatched(&row.id)
            .await
            .with_context(|| format!("rerun bump-attempts failed for {}", row.id))?;
        Self::build_rerun_request(
            job_tx,
            telegram_bots,
            store.clone(),
            &task,
            &row.id,
            continue_from,
        )
        .with_context(|| format!("rerun dispatch failed for {}", row.id))?;
        if let Err(e) = checkpoints.clear(&row.id).await {
            tracing::warn!(
                error = %format!("{e:#}"),
                queue_id = %row.id,
                "failed to clear transcript checkpoint after dispatch"
            );
        }
        Ok(())
    }

    /// ADR-0040: after human Retry set eligibility to now, sync-kick this
    /// one row through the same claim+dispatch path as the watchdog.
    pub async fn kick_human_retry(
        queue: &crate::scheduler::reruns::RerunQueue,
        store: &ScheduledTaskStore,
        job_tx: &tokio::sync::mpsc::UnboundedSender<ScheduledJobRequest>,
        telegram_bots: &std::collections::HashMap<String, Arc<Bot>>,
        queue_id: &str,
    ) -> Result<()> {
        let Some(row) = queue.get(queue_id).await? else {
            anyhow::bail!("human retry kick: queue row {queue_id} missing");
        };
        Self::claim_and_dispatch_rerun(queue, store, job_tx, telegram_bots, &row).await
    }

    /// Arm (schedule) a task with the live JobScheduler and persist the job
    /// id back onto the DB row. One-shot triggers that already passed return
    /// Err (caller decides: restore marks them `completed`, portal 400s).
    pub async fn arm_task(&self, task: &ScheduledTask) -> Result<uuid::Uuid> {
        // NOTE (issue #109, Bug 2): rows created through the Telegram
        // `schedule_task` tool historically never persisted their live job id,
        // so a pre-existing job registered by such a row cannot be looked up
        // here (there is no id to remove by). Disarming such orphans must be
        // done by the *creator* persisting the id up-front — see
        // `schedule_task` routing through this method.
        let fire = Self::build_fire_closure(
            self.job_tx.clone(),
            Arc::clone(&self.bot),
            Arc::clone(&self.telegram_bots),
            self.task_store.clone(),
            task,
        );
        let tz = crate::scheduler::timezone::parse_task_tz(&task.timezone).map_err(|e| {
            tracing::error!(
                "Not arming scheduled task {} ({}): invalid timezone '{}': {e}",
                task.id,
                task.description,
                task.timezone
            );
            e
        })?;
        let job_id = if task.trigger_type == "one_shot" {
            let delay = parse_one_shot_delay(&task.trigger_value, tz)?;
            self.scheduler
                .add_one_shot_job(delay, &task.description, move || fire(chrono::Utc::now()))
                .await?
        } else {
            self.scheduler
                .add_cron_job(&task.trigger_value, tz, &task.description, fire)
                .await?
        };
        // Persist the new job id so disable/delete can find it again. This is
        // the single write-back every arm path (restore / portal / tool) must
        // go through — see issue #109, Bug 2.
        self.task_store
            .update_scheduler_job_id(&task.id, &job_id.to_string())
            .await?;
        // Issue #111 (Part A): also refresh `next_run_at` to the *authoritative*
        // next fire time here, so every arm path (restore / portal / tool) agrees
        // on one semantic instead of the per-path mix (raw cron string /
        // NULL / timestamp). Best-effort: bookkeeping must never fail an arm.
        if let Err(e) = self.task_store.refresh_next_run_at(&task.id).await {
            tracing::warn!("Failed to refresh next_run_at for task {}: {e:#}", task.id);
        }
        Ok(job_id)
    }

    /// Remove a task's live job (if any). Idempotent: an unparseable or
    /// missing scheduler_job_id (already-fired one-shot, pre-restart row)
    /// counts as success — there is simply nothing left to disarm.
    pub async fn disarm_task(&self, task: &ScheduledTask) -> bool {
        match task
            .scheduler_job_id
            .as_deref()
            .map(|j| j.parse::<uuid::Uuid>())
        {
            Some(Ok(job_id)) => self.scheduler.remove_job(job_id).await.is_ok(),
            _ => true,
        }
    }

    /// Re-register all active scheduled tasks from the DB into the scheduler.
    /// Called once at startup after the agent is constructed.
    pub async fn restore_scheduled_tasks(&self) {
        // #335: recompute active recurring `next_run_at` before arming so a
        // restart does not keep the write-once values from the previous process.
        if let Err(e) = self
            .task_store
            .backfill_active_recurring_next_run_at(chrono::Utc::now())
            .await
        {
            tracing::warn!("next_run_at backfill failed: {e:#}");
        }
        let tasks = match self.task_store.list_all_active().await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("Failed to load scheduled tasks for restore: {}", e);
                return;
            }
        };

        let count = tasks.len();
        for mut task in tasks {
            // ADR-0021: heal legacy 5-field cron rows; never arm an invalid one.
            if let Err(e) = self.task_store.normalize_stored_cron(&mut task).await {
                tracing::error!(
                    "Not restoring scheduled task {} ({}): {e}",
                    task.id,
                    task.description
                );
                continue;
            }
            match self.arm_task(&task).await {
                Ok(sched_id) => {
                    tracing::info!(
                        "Restored scheduled task: {} ({}, job {})",
                        task.id,
                        task.description,
                        sched_id
                    );
                }
                Err(e) => {
                    if task.trigger_type == "one_shot" {
                        // Trigger time passed while the bot was down — the
                        // fire can never happen; retire it like before.
                        tracing::warn!(
                            "Skipping restore of one-shot task {} (trigger has passed or invalid: {})",
                            task.id,
                            e
                        );
                        let _ = self.task_store.set_status(&task.id, "completed").await;
                    } else {
                        tracing::error!(
                            "Failed to restore scheduled task {} ({}): {}",
                            task.id,
                            task.description,
                            e
                        );
                    }
                }
            }
        }

        if count > 0 {
            tracing::info!("Restored {} scheduled task(s) from DB", count);
        }
    }

    /// Clear conversation history for a bot+user session
    pub async fn clear_conversation(
        &self,
        platform: &str,
        bot_id: &str,
        user_id: &str,
    ) -> Result<()> {
        self.memory
            .clear_conversation(platform, bot_id, user_id)
            .await?;
        // Reset mid-run mode to default (Steer)
        self.delete_mid_run_mode(bot_id, user_id).await;
        Ok(())
    }

    /// Get all tool definitions (builtin → MCP), deduped by exact `function.name`
    /// keep-first (ADR-0019 slice ②) before any provider/LLM call or display.
    pub fn all_tool_definitions(&self) -> Vec<ToolDefinition> {
        let mut all = self.tool_registry.all_definitions();
        all.extend(self.mcp.tool_definitions());
        // ADR-0023 §7 / ADR-0041: stub `web_search` while Exa is not connected.
        if !self.mcp.is_connected(crate::mcp_presets::EXA_NAME) {
            all.push(crate::mcp_presets::web_search_stub_definition());
        }
        crate::llm::dedupe_tool_definitions_keep_first(all)
    }

    /// Run `spawn_agents`. A resolvable `agent` / `name` loads that pack
    /// (ADR-0062). An unknown name errors. No name stays ad-hoc.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_spawn_agents(
        self: &Arc<Self>,
        args: &Value,
        parent_stack: Vec<String>,
        user_id: &str,
        chat_id: &str,
        trace: Option<crate::loop_runner::TurnTrace>,
        parent_tools: Option<Vec<String>>,
    ) -> String {
        let agents = self.agents.read().await.clone();
        let skills = self.skills.read().await.clone();
        let catalog = crate::spawn_plan::SpawnCatalog {
            agents: &agents,
            skills: &skills,
            bots: &self.config.bots,
            adhoc_default_tools: self.config.subagents.default_tools.as_deref(),
        };
        let plans = match crate::spawn_plan::plan_spawn_agents(
            args,
            &parent_stack,
            parent_tools.as_deref(),
            &catalog,
        ) {
            Ok(plans) => plans,
            Err(err) => {
                warn!(stack = ?parent_stack, "spawn_agents rejected: {err}");
                return err;
            }
        };

        let caller = parent_stack
            .first()
            .cloned()
            .unwrap_or_else(|| crate::platform::DEFAULT_BOT_ID.to_string());
        let user_id = user_id.to_string();
        let chat_id = chat_id.to_string();
        let futures = plans.into_iter().map(|plan| {
            let agent = Arc::clone(self);
            let user_id = user_id.clone();
            let chat_id = chat_id.clone();
            let trace = trace.clone();
            let parent_tools = parent_tools.clone();
            let caller = caller.clone();
            async move {
                info!(
                    agent = plan.skill_name().unwrap_or("_ad_hoc_"),
                    tools = ?plan.allowed_tools,
                    "planned spawn_agents child"
                );
                let skill_name = plan.skill_name().map(str::to_string);
                let source = plan.invoke_source().cloned();
                let crate::spawn_plan::PlannedSpawn {
                    system_prompt,
                    prompt,
                    model,
                    tools_override,
                    child_stack,
                    ..
                } = plan;
                let delivery = crate::peer_invoke::tool_delivery_for_invoke(
                    &caller,
                    source.as_ref(),
                    &user_id,
                    &chat_id,
                );
                // Named: run_subagent enters the real seat (ADR-0050). Ad-hoc has no name.
                agent
                    .run_subagent(
                        skill_name.as_deref(),
                        &system_prompt,
                        &prompt,
                        model.as_deref(),
                        tools_override,
                        child_stack,
                        delivery,
                        trace,
                        parent_tools,
                    )
                    .await
            }
        });
        let results = futures::future::join_all(futures).await;
        let mut output = String::from("Spawned agents results:\n\n");
        for (i, result) in results.iter().enumerate() {
            output.push_str(&format!("--- Agent {} ---\n{}\n\n", i + 1, result));
        }
        output
    }

    /// Handle `invoke_agent` tool args with §7.5 peer depth/cycle guards and
    /// `via <persona>:` attribution. Shared by the main loop and nested subagent loops.
    pub(crate) async fn handle_invoke_agent_tool(
        &self,
        args: &Value,
        invoke_stack: Vec<String>,
        user_id: &str,
        chat_id: &str,
        trace: Option<crate::loop_runner::TurnTrace>,
        parent_tools: Option<Vec<String>>,
    ) -> String {
        let agent_name = match args["bot"]
            .as_str()
            .or_else(|| args["agent"].as_str())
            .or_else(|| args["skill"].as_str())
        {
            Some(a) if !a.trim().is_empty() => a.trim().to_string(),
            _ => return "Missing agent (or bot) name".to_string(),
        };
        let prompt = match args["prompt"].as_str() {
            Some(p) => p.to_string(),
            None => return "Missing prompt".to_string(),
        };
        let model_override = args["model"].as_str().map(str::to_string);
        let tools_override = args["tools"].as_array().map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        });

        // Classify first (agents → skills → bots), then guard/push a *canonical*
        // stack key: BotPersona → bot_id (persona is alias); agent/skill keep name
        // unless that name is the caller's persona/bot_id on the stack (self).
        // bot_id ≠ agent pack without explicit map: a [[bots]].id that differs
        // from its persona must not be looked up as agents/<bot_id> / skills.
        let skip_pack =
            crate::peer_invoke::bot_id_is_unmapped_pack_name(&self.config.bots, &agent_name);
        let in_agents = if skip_pack {
            false
        } else {
            self.agents.read().await.get(&agent_name).is_some()
        };
        let in_skills = if skip_pack || in_agents {
            false
        } else {
            self.skills.read().await.get(&agent_name).is_some()
        };
        let source = crate::peer_invoke::resolve_invoke_source(
            &agent_name,
            in_agents,
            in_skills,
            &self.config.bots,
        );
        let stack_key = crate::peer_invoke::stack_key_for_invoke(&agent_name, &source);
        // AgentRegistry/Skill pack named like the caller's persona (or bot_id)
        // must canonicalize to the stacked bot_id and hard-reject as self.
        let stack_key = crate::peer_invoke::canonicalize_self_stack_key(
            &invoke_stack,
            &agent_name,
            &stack_key,
            &self.config.bots,
        );

        if let Err(e) = crate::peer_invoke::guard_peer_invoke(&invoke_stack, &stack_key) {
            warn!(
                peer_target = %agent_name,
                stack_key = %stack_key,
                stack = ?invoke_stack,
                "{e}"
            );
            return e;
        }

        let via_label = match &source {
            Some(crate::peer_invoke::InvokeSource::BotPersona { persona, .. }) => persona.clone(),
            _ => agent_name.clone(),
        };

        info!(
            "Invoking agent '{}' (source: {:?}, stack_key: {}, model_override: {:?}, stack: {:?})",
            agent_name, source, stack_key, model_override, invoke_stack
        );

        let child_stack = crate::peer_invoke::push_invoke_stack(&invoke_stack, &stack_key);
        let caller = invoke_stack
            .first()
            .map(|s| s.as_str())
            .unwrap_or(crate::platform::DEFAULT_BOT_ID);
        let delivery =
            crate::peer_invoke::tool_delivery_for_invoke(caller, source.as_ref(), user_id, chat_id);
        let result = self
            .run_subagent(
                Some(&agent_name),
                "",
                &prompt,
                model_override.as_deref(),
                tools_override,
                child_stack,
                delivery,
                trace,
                parent_tools,
            )
            .await;
        crate::peer_invoke::format_via_attribution(&via_label, &result)
    }

    /// Run a named skill/agent as an isolated subagent mini-loop.
    /// `kind` controls which registry to look up and which read tool to use in the bootstrap.
    /// Returns the subagent's final text response (or an error string).
    ///
    /// Ad-hoc mode (skill_name = None): use the provided system_prompt + user_prompt
    /// directly with a default sandbox tool whitelist. The system_prompt is augmented
    /// with ambient system context (timestamp, user model, location) via
    /// `build_subagent_system_prompt`.
    #[allow(dead_code)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_subagent(
        &self,
        skill_name: Option<&str>,
        system_prompt: &str,
        user_prompt: &str,
        model_override: Option<&str>,
        tools_override: Option<Vec<String>>,
        invoke_stack: Vec<String>,
        delivery: crate::peer_invoke::ToolDelivery,
        trace: Option<crate::loop_runner::TurnTrace>,
        parent_tools: Option<Vec<String>>,
    ) -> String {
        self.run_subagent_with_budget(
            skill_name,
            system_prompt,
            user_prompt,
            model_override,
            tools_override,
            invoke_stack,
            delivery,
            trace,
            parent_tools,
            None,
            None,
        )
        .await
    }

    /// [`Self::run_subagent`] with an explicit per-child iteration
    /// budget and cancel token (ADR-0081 scheduled subtasks). The
    /// budget is this child's own, counted separately from any parent
    /// loop; it is clamped to the config cap, and a named pack's own
    /// smaller `max_iterations` still wins. `None` keeps today's
    /// behaviour exactly (config cap / pack cap, no cancel token).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_subagent_with_budget(
        &self,
        skill_name: Option<&str>,
        system_prompt: &str,
        user_prompt: &str,
        model_override: Option<&str>,
        tools_override: Option<Vec<String>>,
        invoke_stack: Vec<String>,
        delivery: crate::peer_invoke::ToolDelivery,
        trace: Option<crate::loop_runner::TurnTrace>,
        parent_tools: Option<Vec<String>>,
        max_iterations_override: Option<u32>,
        cancel_token: Option<CancellationToken>,
    ) -> String {
        // ADR-0050 seat←run: named invoke_agent and named spawn_agents
        // light the matching Portal seat until this call returns/cancels.
        let _seat_run = skill_name.map(|n| self.seat_run.enter(n));

        // --- Ad-hoc mode (no predefined skill/agent) ---
        if skill_name.is_none() {
            // ADR-0033: no override → Active (`current_model`), not `[openrouter].model`.
            let active_model = self.current_model.read().await.clone();
            let model = resolve_invoke_model(
                model_override,
                self.config
                    .routing
                    .lane_default(crate::routing::Lane::Subagent),
                &active_model,
            );

            let defaults = self
                .config
                .subagents
                .default_tools
                .clone()
                .unwrap_or_else(crate::spawn_plan::builtin_adhoc_tools);
            // Ad-hoc: no declared list; cap = parent tools. No read_skill_file inject.
            let allowed_tools = match crate::spawn_plan::adhoc_subagent_tools(
                parent_tools.as_deref(),
                tools_override.as_deref(),
                &defaults,
            ) {
                Ok(t) => t,
                Err(msg) => return msg,
            };
            let max_iter = max_iterations_override
                .unwrap_or_else(|| self.config.max_iterations())
                .clamp(1, self.config.max_iterations().max(1));

            info!(
                "Ad-hoc subagent using model: {} (allowed_tools: {} tools)",
                model,
                allowed_tools.len()
            );

            let all_possible_tools: Vec<ToolDefinition> = self.all_tool_definitions();

            let subagent_tools: Vec<ToolDefinition> = all_possible_tools
                .into_iter()
                .filter(|td| allowed_tools.contains(&td.function.name))
                .collect();

            let system_content = self.build_subagent_system_prompt(system_prompt).await;
            let mut messages = vec![
                ChatMessage {
                    role: "system".to_string(),
                    content: Some(MessageContent::from_text(system_content)),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: Some(MessageContent::from_text(user_prompt)),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                },
            ];

            let text = self
                .run_subagent_loop(
                    &mut messages,
                    &subagent_tools,
                    &allowed_tools,
                    &model,
                    max_iter,
                    "_ad_hoc_",
                    cancel_token,
                    invoke_stack,
                    &delivery,
                    trace,
                )
                .await;
            self.record_invoked_bot_turn(&delivery, &messages).await;
            return text;
        }

        // --- Predefined agent path ---
        let skill_name = skill_name.unwrap(); // safe: we handled None above

        // Resolve model and tool list from registry metadata (or overrides).
        // Order (§7.5): agents registry → skills registry → [[bots]] persona.
        let (resolved_model, allowed_tools, max_iter, bot_persona_fallback) = {
            // ADR-0033: no agent-level model → Active (`current_model`), not `[openrouter].model`.
            let active_model = self.current_model.read().await.clone();

            let skill_opt = {
                let agents = self.agents.read().await;
                let from_agents = agents.get(skill_name).cloned();
                drop(agents);
                if from_agents.is_some() {
                    from_agents
                } else {
                    let skills = self.skills.read().await;
                    skills.get(skill_name).cloned()
                }
            };

            let bot_peer = if skill_opt.is_none() {
                crate::peer_invoke::bot_config_for_peer(&self.config.bots, skill_name)
            } else {
                None
            };

            let skill_or_bot_model = skill_opt
                .as_ref()
                .and_then(|s| s.model.as_deref())
                .or_else(|| bot_peer.and_then(|b| b.model.as_deref()));
            let model = resolve_invoke_model(
                model_override,
                skill_or_bot_model.or_else(|| {
                    self.config
                        .routing
                        .lane_default(crate::routing::Lane::Subagent)
                }),
                &active_model,
            );
            if skill_opt.is_none() && bot_peer.is_none() {
                warn!(
                    "Agent/skill/bot persona '{}' not found; using Active model {}.",
                    skill_name, active_model
                );
            }
            let agent_declared = skill_opt
                .as_ref()
                .map(|s| s.tools.clone())
                .or_else(|| bot_peer.and_then(|b| b.tools.clone()))
                .unwrap_or_default();
            let capped = match crate::spawn_plan::named_subagent_tools(
                parent_tools.as_deref(),
                tools_override.as_deref(),
                &agent_declared,
            ) {
                Ok(t) => t,
                Err(msg) => return msg,
            };
            let max_i = skill_opt
                .as_ref()
                .and_then(|s| s.max_iterations)
                .unwrap_or_else(|| self.config.max_iterations())
                .min(self.config.max_iterations())
                .min(max_iterations_override.unwrap_or(u32::MAX))
                .max(1);
            let bot_fallback = bot_peer.map(|b| b.persona.trim().to_string());
            (model, capped, max_i, bot_fallback)
        };

        info!(
            "Agent/subagent '{}' using model: {} (allowed_tools: {} tools)",
            skill_name,
            resolved_model,
            allowed_tools.len()
        );

        // Build the subagent tool definitions (filtered to whitelist only)
        let all_possible_tools: Vec<ToolDefinition> = self.all_tool_definitions();

        // Warn if any declared tool is not available at runtime (e.g. MCP server not configured).
        let available_names: Vec<String> = all_possible_tools
            .iter()
            .map(|td| td.function.name.clone())
            .collect();
        let missing = missing_subagent_tools(&allowed_tools, &available_names);
        if !missing.is_empty() {
            warn!(
                "Agent '{}': declared tools not available at runtime \
                 (MCP server not configured?): {:?}",
                skill_name, missing
            );
        }

        let subagent_tools: Vec<ToolDefinition> = all_possible_tools
            .into_iter()
            .filter(|td| allowed_tools.contains(&td.function.name))
            .collect();

        // Resolve the skill/agent metadata again so we can read its body for the
        // skip_bootstrap path. (Cheap HashMap lookups; the locks are dropped quickly.)
        let skill_opt = {
            let agents = self.agents.read().await;
            let from_agents = agents.get(skill_name).cloned();
            drop(agents);
            if from_agents.is_some() {
                from_agents
            } else {
                let skills = self.skills.read().await;
                skills.get(skill_name).cloned()
            }
        };

        // Check if agent has skip_bootstrap: true — use body as system message directly
        let skip_bootstrap = skill_opt
            .as_ref()
            .map(|s| s.skip_bootstrap)
            .unwrap_or(false);

        // Strip YAML frontmatter from content if present
        let body = skill_opt
            .as_ref()
            .map(|s| crate::persona_prompt::strip_md_frontmatter(&s.content));

        let system_content = if let Some(ref persona) = bot_persona_fallback {
            // §7.5 path (3): bot persona with no agents/skills pack — use resolved
            // base prompt (system_prompt_file / AGENT.md / global) as the body.
            let bot = crate::peer_invoke::bot_config_for_peer(&self.config.bots, skill_name)
                .expect("bot_persona_fallback implies bot exists");
            let (base, _) = crate::persona_prompt::resolve_bot_base_prompt(&self.config, bot);
            format!(
                "You are the '{persona}' bot persona (peer invoke).

{base}"
            )
        } else if skip_bootstrap {
            let agent_body = body.as_deref().unwrap_or("");
            format!(
                "You are the '{skill_name}' agent.

{agent_body}"
            )
        } else {
            format!(
                "You are the '{skill_name}' agent. Your first action MUST be to call                  read_agent_file with agent_name='{skill_name}' and relative_path='AGENT.md' to load your instructions."
            )
        };

        let mut messages = vec![
            ChatMessage {
                role: "system".to_string(),
                content: Some(MessageContent::from_text(system_content)),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::from_text(user_prompt)),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
        ];

        let text = self
            .run_subagent_loop(
                &mut messages,
                &subagent_tools,
                &allowed_tools,
                &resolved_model,
                max_iter,
                skill_name,
                cancel_token,
                invoke_stack,
                &delivery,
                trace,
            )
            .await;
        self.record_invoked_bot_turn(&delivery, &messages).await;
        text
    }

    /// Per-chat `/verbose` Silent (`tool_ui_mode_{user_id}`). A missing key or a
    /// failed recall stays non-silent, the same Minimal fallback as the Telegram
    /// turn. `fully_silent` is applied by the caller and still wins over a stored
    /// Minimal or Verbose mode.
    async fn stored_tool_ui_is_silent(&self, user_id: &str) -> bool {
        let key = format!("tool_ui_mode_{user_id}");
        match self.memory.recall("settings", &key).await {
            Ok(val) => {
                crate::tool_registry::ToolUiMode::from_memory(val.as_deref())
                    == crate::tool_registry::ToolUiMode::Silent
            }
            Err(e) => {
                tracing::warn!(error = %e, "Failed to recall tool UI mode");
                false
            }
        }
    }

    /// Shared mini-agentic loop used by both ad-hoc and predefined subagents.
    /// Runs LLM calls, executes whitelisted tools, and returns the final text response.
    /// Returns a boxed future to break type-level cycles with the special_tool_handler.
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)]
    fn run_subagent_loop<'a>(
        &'a self,
        messages: &'a mut Vec<ChatMessage>,
        _subagent_tools: &'a [ToolDefinition],
        allowed_tools: &'a [String],
        model: &'a str,
        max_iter: u32,
        label: &'a str,
        cancel_token: Option<CancellationToken>,
        invoke_stack: Vec<String>,
        delivery: &'a crate::peer_invoke::ToolDelivery,
        trace: Option<crate::loop_runner::TurnTrace>,
    ) -> Pin<Box<dyn Future<Output = String> + Send + 'a>> {
        Box::pin(async move {
            // Build special_tool_handler for invoke_agent/spawn_agents (circular
            // dependency with run_subagent). Depth/cycle + via attribution: §7.5.
            let special_handler = {
                let self_weak = self.self_weak.clone();
                let parent_stack = invoke_stack.clone();
                let turn_trace = trace.clone();
                let parent_tools = Some(allowed_tools.to_vec());
                move |name: &str, args: &Value, user_id: &str, chat_id: &str| {
                    let name_owned = name.to_string();
                    let args_owned = args.clone();
                    let self_weak = self_weak.clone();
                    let parent_stack = parent_stack.clone();
                    let user_id = user_id.to_string();
                    let chat_id = chat_id.to_string();
                    let turn_trace = turn_trace.clone();
                    let parent_tools = parent_tools.clone();
                    Box::pin(async move {
                        match name_owned.as_str() {
                            "invoke_agent" => {
                                let agent = match self_weak.upgrade() {
                                    Some(a) => a,
                                    None => return Some("Agent is shutting down".to_string()),
                                };
                                Some(
                                    agent
                                        .handle_invoke_agent_tool(
                                            &args_owned,
                                            parent_stack,
                                            &user_id,
                                            &chat_id,
                                            turn_trace.clone(),
                                            parent_tools,
                                        )
                                        .await,
                                )
                            }
                            "spawn_agents" => {
                                let agent = match self_weak.upgrade() {
                                    Some(a) => a,
                                    None => return Some("Agent is shutting down".to_string()),
                                };
                                Some(
                                    agent
                                        .execute_spawn_agents(
                                            &args_owned,
                                            parent_stack,
                                            &user_id,
                                            &chat_id,
                                            turn_trace,
                                            parent_tools,
                                        )
                                        .await,
                                )
                            }
                            _ => None,
                        }
                    })
                        as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
                }
            };

            let turn_sender = self.sender_for_bot(&delivery.bot_id).await;
            // Speaking bot (stack root), not the peer. `fully_silent` forces
            // Silent even when the stored per-chat mode is Minimal or Verbose.
            // Per-chat `/verbose` Silent does the same. A Minimal or Verbose
            // speaker keeps today's subagent Minimal hardcode.
            let speaking_fully_silent = invoke_stack
                .first()
                .is_some_and(|id| self.config.bot_fully_silent(id));
            let per_chat_silent = self.stored_tool_ui_is_silent(&delivery.user_id).await;
            let subagent_silent = speaking_fully_silent || per_chat_silent;
            let make_ctx = {
                let sandbox_dir = self.config.sandbox.allowed_directory.clone();
                let home_dir = self.config.resolved_home.clone();
                let sender = Arc::clone(&turn_sender);
                let cancel_registry = self.cancel_registry.clone();
                let user_id = delivery.user_id.clone();
                let chat_id = delivery.chat_id.clone();
                let turn_bot = delivery.bot_id.clone();
                move |_user_id: &str, _chat_id: &str| ToolContext {
                    sandbox_dir: sandbox_dir.clone(),
                    home_dir: home_dir.clone(),
                    sender: sender.clone(),
                    cancel_registry: cancel_registry.clone(),
                    user_id: user_id.clone(),
                    chat_id: chat_id.clone(),
                    bot_id: turn_bot.clone(),
                    tool_ui_mode: if subagent_silent {
                        crate::tool_registry::ToolUiMode::Silent
                    } else {
                        crate::tool_registry::ToolUiMode::Minimal
                    },
                }
            };

            let allowed_tools_vec: Vec<String> = allowed_tools.to_vec();
            let subagent_window = self.registry.effective_context_window(model);
            let ld = self.config.loop_detection_config();
            let loop_config = crate::loop_runner::LoopConfig {
                max_iterations: max_iter,
                empty_response_retry_limit: self.config.empty_response_retry_limit(),
                context_window: subagent_window,
                loop_detection_enabled: ld.enabled,
                loop_detection_threshold: ld.threshold,
                max_dispatches_per_subagent: self.config.max_dispatches_per_subagent(),
                interactive_loop_callback: false,
                allowed_tools: Some(allowed_tools_vec),
                langsmith_project: trace.as_ref().map(|t| t.project.clone()),
                model: Some(model.to_string()),
                tool_event_tx: None,
                stream_token_tx: None,
                session_key: Some(crate::agent::session_key(
                    &delivery.bot_id,
                    &delivery.user_id,
                )),
                recovery_nudge: None,
                auto_continue_segments: 0,
            };

            let loop_runner = crate::loop_runner::AgenticLoop::new(
                &self.llm,
                &self.tool_registry,
                &self.mcp,
                &loop_config,
                cancel_token,
                trace.as_ref().map(|t| t.chain_run_id.clone()),
                trace.as_ref().map(|_| self.langsmith.as_ref()),
                turn_sender.as_ref() as &dyn PlatformSender,
                Box::new(make_ctx),
                Some(Box::new(special_handler)),
            )
            .with_routing(self.config.routing.clone(), crate::routing::Lane::Subagent);
            let mut container =
                crate::loop_runner::MessageContainer::Plain(std::mem::take(messages));
            let outcome = loop_runner
                .run(&mut container, &delivery.user_id, &delivery.chat_id)
                .await;

            if let crate::loop_runner::MessageContainer::Plain(restored) = container {
                *messages = restored;
            }

            match outcome {
                Ok(crate::loop_runner::LoopOutcome::FinalResponse { text, .. }) => text,
                Ok(crate::loop_runner::LoopOutcome::Cancelled { .. }) => {
                    format!("Subagent '{}' cancelled by user.", label)
                }
                Ok(crate::loop_runner::LoopOutcome::MaxIterations) => {
                    format!(
                        "Subagent '{}' reached the maximum number of iterations ({}).",
                        label, max_iter
                    )
                }
                Ok(crate::loop_runner::LoopOutcome::Detached { visible }) => visible,
                Err(e) => format!("Subagent '{}' error: {}", label, e),
            }
        })
    }
}

/// Build a context-forked message list for a /btw side question.
///
/// Follows Claude Code's pattern: fork the current conversation messages,
/// strip orphaned tool_use blocks (no matching tool_result), and append a
/// strict system-reminder that constrains the model to answer from context
/// only, with no tools and no follow-up turns.
///
/// The returned messages are ephemeral — they are NOT saved to conversation
/// history and the /btw response is sent asynchronously.
///
/// This is a free function (not a method) because it only uses its arguments.
pub fn build_btw_context(messages: &[ChatMessage], question: &str) -> Vec<ChatMessage> {
    // ADR-0059: a side question forks the interactive window, not schedule
    // segments that happen to sit on the same SQLite row.
    let messages: Vec<ChatMessage> = messages
        .iter()
        .filter(|message| !crate::scheduler::history::is_schedule_segment_message(message))
        .cloned()
        .collect();
    let messages = messages.as_slice();
    // 1. Collect all tool_call_ids that have a matching tool_result.
    let mut resolved_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for msg in messages.iter().rev() {
        if msg.role == "tool" {
            if let Some(ref id) = msg.tool_call_id {
                resolved_ids.insert(id.as_str());
            }
        }
    }

    // 2. Walk messages and strip orphaned tool_use blocks from assistant messages.
    let forked: Vec<ChatMessage> = messages
        .iter()
        .map(|msg| {
            if msg.role == "assistant" {
                if let Some(ref calls) = msg.tool_calls {
                    let kept: Vec<ToolCall> = calls
                        .iter()
                        .filter(|tc| resolved_ids.contains(tc.id.as_str()))
                        .cloned()
                        .collect();
                    if kept.len() != calls.len() {
                        let mut stripped = msg.clone();
                        if kept.is_empty() {
                            stripped.tool_calls = None;
                        } else {
                            stripped.tool_calls = Some(kept);
                        }
                        return stripped;
                    }
                }
            }
            msg.clone()
        })
        .collect();

    // 3. Append strict system-reminder with the question.
    let reminder = format!(
        r#"<system-reminder>
This is a side question from the user. You must answer this question directly in a single response.

CRITICAL CONSTRAINTS:
- You have NO tools available — you cannot read files, run commands, search, or take any actions
- This is a one-off response — there will be no follow-up turns
- You can ONLY provide information based on what you already know from the conversation context
- NEVER say things like "Let me try...", "I'll now...", "Let me check...", or promise to take any action
- If you don't know the answer, say so — do not offer to look it up or investigate

Simply answer the question with the information you have.
</system-reminder>

{}"#,
        question
    );

    let mut result = forked;
    result.push(ChatMessage {
        role: "user".to_string(),
        content: Some(MessageContent::from_text(reminder)),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    });
    result
}

/// Parse a one-shot trigger into its absolute UTC instant. Accepts a naive
/// datetime (`%Y-%m-%dT%H:%M:%S`, interpreted in `tz`) or an RFC 3339 string
/// (offset respected; `tz` is display-only). Does **not** check whether the
/// time has passed — callers decide. ADR-0022: no `chrono::Local` here.
pub(crate) fn parse_one_shot_target(
    trigger_value: &str,
    tz: chrono_tz::Tz,
) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    use chrono::{NaiveDateTime, TimeZone};

    NaiveDateTime::parse_from_str(trigger_value, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .and_then(|naive| match tz.from_local_datetime(&naive) {
            chrono::LocalResult::Single(dt) => Some(dt),
            chrono::LocalResult::Ambiguous(earlier, _) => Some(earlier),
            chrono::LocalResult::None => {
                // DST gap: fire at the first real instant after the gap.
                let mut t = naive;
                for _ in 0..(4 * 3600) {
                    t += chrono::Duration::seconds(1);
                    match tz.from_local_datetime(&t) {
                        chrono::LocalResult::Single(dt) => return Some(dt),
                        chrono::LocalResult::Ambiguous(earlier, _) => return Some(earlier),
                        chrono::LocalResult::None => {}
                    }
                }
                None
            }
        })
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(trigger_value)
                .ok()
                .map(|dt| dt.with_timezone(&chrono::Utc))
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid datetime '{}'. Use ISO 8601 format e.g. '2026-03-05T12:00:00'",
                trigger_value
            )
        })
}

pub(crate) fn parse_one_shot_delay(
    trigger_value: &str,
    tz: chrono_tz::Tz,
) -> anyhow::Result<std::time::Duration> {
    let dt = parse_one_shot_target(trigger_value, tz)?;

    let now = chrono::Utc::now();
    if dt <= now {
        anyhow::bail!(
            "That time has already passed ({}). Please provide a future datetime.",
            trigger_value
        );
    }

    let duration = (dt - now)
        .to_std()
        .map_err(|e| anyhow::anyhow!("Duration conversion failed: {}", e))?;
    Ok(duration)
}

/// Parse a cron expression with the SAME configuration tokio-cron-scheduler
/// uses internally (`Seconds::Required` + `dom_and_dow(true)`).
///
/// `sloppy_ranges(true)` restores croner 2.x/3.x (and tcs) acceptance of
/// shortcut step forms like `1/10`, which croner 4 rejects by default.
pub(crate) fn parse_scheduler_cron(expr: &str) -> Result<croner::Cron, croner::errors::CronError> {
    croner::parser::CronParser::builder()
        .seconds(croner::parser::Seconds::Required)
        .dom_and_dow(true)
        .sloppy_ranges(true)
        .build()
        .parse(expr)
}

/// Normalise a recurring cron (ADR-0021): 5 fields get seconds `0`
/// prepended, 6 fields pass through trimmed. The result is checked with
/// [`parse_scheduler_cron`], so it is safe to store and arm.
pub(crate) fn normalize_cron_expr(expr: &str) -> anyhow::Result<String> {
    let trimmed = expr.trim();
    if trimmed.starts_with('@') {
        anyhow::bail!(
            "Cron macros like '@daily' are not supported; use 5 or 6 fields, e.g. '0 9 * * *'"
        );
    }
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    let normalised = match fields.len() {
        5 => format!("0 {}", fields.join(" ")),
        6 => trimmed.to_string(),
        n => anyhow::bail!(
            "Cron expression must have 5 fields (min hour day month weekday) or 6 fields (sec min hour day month weekday), got {n}: '{expr}'"
        ),
    };
    parse_scheduler_cron(&normalised).map_err(|e| {
        anyhow::anyhow!("Invalid cron expression '{expr}' (normalised to '{normalised}'): {e}")
    })?;
    Ok(normalised)
}

/// Split a long response string into chunks of at most `max_len` characters.
pub fn split_response_chunks(text: &str, max_len: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let chars: Vec<char> = text.chars().collect();
    while start < chars.len() {
        let end = (start + max_len).min(chars.len());
        chunks.push(chars[start..end].iter().collect());
        start = end;
    }
    chunks
}

/// Resolve the model string for agent/subagent invoke (ADR-0033).
///
/// Precedence: explicit `model_override` → skill/bot frontmatter `model` →
/// **Active** (`current_model` / banner). Never uses `[openrouter].model` alone
/// when Active differs. Explicit override / agent `model` stays sticky (cloud
/// OK while Active is local Ollama).
///
/// Primary/fallback shaping for the resolved model is unchanged: `run_subagent_loop`
/// sets `LoopConfig.model = Some(...)` so calls go through
/// [`crate::llm::LlmClient::chat_completion_with_model`] (ADR-0032 primary
/// keep-tools; ADR-0029 fallback rewrite+omit).
pub(crate) fn resolve_invoke_model(
    model_override: Option<&str>,
    skill_or_bot_model: Option<&str>,
    active_model: &str,
) -> String {
    model_override
        .map(str::to_string)
        .or_else(|| skill_or_bot_model.map(str::to_string))
        .unwrap_or_else(|| active_model.to_string())
}

/// ADR-0025 canonical copy when tools_override ∩ parent ∩ declared is empty.
pub(crate) const EMPTY_SUBAGENT_TOOLS_MSG: &str =
    "No tools are available for this agent with the tools you asked for, so it was not started.";

/// Build the effective tool whitelist for a subagent/agent.
/// Always includes `read_skill_file` and `read_agent_file`; deduplicates.
pub(crate) fn effective_subagent_tools(declared: &[String]) -> Vec<String> {
    let mut tools = vec!["read_skill_file".to_string(), "read_agent_file".to_string()];
    for t in declared {
        if t != "read_skill_file" && t != "read_agent_file" {
            tools.push(t.clone());
        }
    }
    tools
}

/// Cap subagent tools per ADR-0025 §5:
/// `effective = requested ∩ parent_tools ∩ declared_tools` (declared only if non-empty).
///
/// - `requested`: caller `tools` argument, if any.
/// - `resolved_today`: today's resolution when `tools` is omitted (ad-hoc defaults /
///   named agent declared list).
/// - `declared`: named agent's declared tools when non-empty; `None` for ad-hoc.
/// - `parent_tools`: parent's whitelist; `None` means unrestricted parent.
/// - `inject_read_tools`: named agents still get `read_skill_file` / `read_agent_file`.
///
/// Empty intersection returns [`EMPTY_SUBAGENT_TOOLS_MSG`] (child must not start).
/// Partial overlap drops tools the parent lacks and keeps the rest (not an error).
pub(crate) fn resolve_capped_subagent_tools(
    parent_tools: Option<&[String]>,
    requested: Option<&[String]>,
    resolved_today: &[String],
    declared: Option<&[String]>,
    inject_read_tools: bool,
) -> Result<Vec<String>, String> {
    let mut base: Vec<String> = match requested {
        Some(req) => req.to_vec(),
        None => resolved_today.to_vec(),
    };

    if let Some(parent) = parent_tools {
        base.retain(|t| parent.iter().any(|p| p == t));
    }

    // When the caller supplied `tools` and the agent declares a non-empty list,
    // also intersect with declared (ADR-0025 formula).
    if requested.is_some() {
        if let Some(decl) = declared {
            if !decl.is_empty() {
                base.retain(|t| decl.iter().any(|d| d == t));
            }
        }
    }

    if base.is_empty() {
        // Legacy named agents with an empty tools list and no override still
        // receive the auto-injected read tools.
        if requested.is_none() && resolved_today.is_empty() && inject_read_tools {
            return Ok(effective_subagent_tools(&[]));
        }
        return Err(EMPTY_SUBAGENT_TOOLS_MSG.to_string());
    }

    if inject_read_tools {
        Ok(effective_subagent_tools(&base))
    } else {
        Ok(base)
    }
}

/// Return declared tools that are not present in the set of all available tool names.
/// Used to warn at subagent launch when the whitelist references unavailable tools.
#[allow(dead_code)]
fn missing_subagent_tools(declared: &[String], available_names: &[String]) -> Vec<String> {
    declared
        .iter()
        .filter(|t| !available_names.contains(t))
        .cloned()
        .collect()
}

/// Error message returned when the main agent or a subagent produces a tool call
/// whose arguments are a regurgitated compaction marker rather than real JSON.
#[allow(dead_code)]
const REGURGITATION_ERROR_MSG: &str = "Error: Your tool call arguments are in compacted format \
    (reproduced from a compressed history entry). \
    Please regenerate the complete call with all required fields.";

/// Detect when the LLM directly reproduces a compaction-marker string as its own
/// tool call arguments.  This happens when the model learns the marker from a
/// compacted history entry and outputs it verbatim instead of real JSON.
///
/// Handles two formats:
/// - Old (backward compat): JSON object with `_rustfox_compacted_arguments: true`
/// - New: plain-text that starts with `COMPACTION_MARKER_PREFIX`
#[allow(dead_code)]
fn is_compacted_regurgitation(raw: &str, parsed: &serde_json::Value) -> bool {
    // Old JSON format — lookup the marker key in the parsed object.
    if parsed
        .get("_rustfox_compacted_arguments")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return true;
    }
    // New plain-text format — the raw string itself starts with the marker.
    if raw.starts_with(crate::agent_prompt::COMPACTION_MARKER_PREFIX) {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- ADR-0033: agent invoke model vs Active ---

    #[test]
    fn test_resolve_invoke_model_no_override_uses_active() {
        // Kan weather gap: Active = ollama while [openrouter].model = deepseek.
        let active = "ollama/qwen3.8:27b";
        let resolved = resolve_invoke_model(None, None, active);
        assert_eq!(resolved, active);
        assert_ne!(resolved, "deepseek/deepseek-v4.1-flash");
    }

    #[test]
    fn test_resolve_invoke_model_explicit_override_is_sticky() {
        let active = "ollama/qwen3.8:27b";
        let cloud = "openrouter/deepseek/deepseek-v4.1-flash";
        let resolved = resolve_invoke_model(Some(cloud), None, active);
        assert_eq!(
            resolved, cloud,
            "explicit override stays sticky while Active is Ollama"
        );
    }

    #[test]
    fn test_resolve_invoke_model_skill_model_beats_active() {
        let active = "ollama/qwen3.8:27b";
        let skill = "openrouter/anthropic/claude-sonnet-4";
        let resolved = resolve_invoke_model(None, Some(skill), active);
        assert_eq!(resolved, skill);
    }

    #[test]
    fn test_resolve_invoke_model_override_beats_skill_and_active() {
        let resolved =
            resolve_invoke_model(Some("override/model"), Some("skill/model"), "ollama/active");
        assert_eq!(resolved, "override/model");
    }

    /// Agent invoke with Active=Ollama uses shared ADR-0032 primary keep-tools
    /// shaping (`chat_completion_with_model` → `shape_primary_ollama_payload`).
    #[test]
    fn test_agent_active_ollama_primary_keeps_tools_adr0032() {
        let model = resolve_invoke_model(None, None, "ollama/qwen3.8:27b");
        assert!(model.starts_with("ollama/"));
        let messages = vec![
            ChatMessage {
                role: "system".to_string(),
                content: Some(MessageContent::from_text("sys")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::from_text("HK weather please")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
        ];
        let tools = vec![ToolDefinition {
            tool_type: "function".into(),
            function: crate::llm::FunctionDefinition {
                name: "get_weather".into(),
                description: "weather".into(),
                parameters: serde_json::json!({"type":"object","properties":{}}),
            },
        }];
        let (shaped, kept) =
            crate::llm::shape_primary_ollama_payload(&messages, &tools).expect("shape");
        assert_eq!(kept.len(), 1, "ADR-0032 primary keeps tools on agent path");
        assert!(crate::llm::has_plain_user_turn(&shaped));
    }

    /// Agent-invoke fallback → tool-weak uses shared ADR-0029 rewrite+omit
    /// (same helper as main chat; `LoopConfig.model=Some` → `chat_completion_with_model`).
    #[test]
    fn test_agent_fallback_tool_weak_rewrites_adr0029() {
        let messages = vec![
            ChatMessage {
                role: "system".to_string(),
                content: Some(MessageContent::from_text("sys")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::from_text("HK weather please")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![crate::llm::ToolCall {
                    id: "c1".into(),
                    call_type: "function".into(),
                    function: crate::llm::FunctionCall {
                        name: "get_weather".into(),
                        arguments: "{}".into(),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::from_text("sunny")),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                reasoning_content: None,
            },
        ];
        assert!(crate::llm::is_mid_tool_loop(&messages));
        let rewritten = crate::llm::rewrite_messages_for_tool_weak(&messages);
        assert!(
            crate::llm::has_plain_user_turn(&rewritten),
            "ADR-0029 rewrite must leave a plain user turn for agent fallback"
        );
        assert!(
            !rewritten
                .iter()
                .any(|m| m.role == "tool" || m.has_tool_calls()),
            "rewrite folds tool roles away"
        );
    }

    #[test]
    fn test_effective_subagent_tools_includes_read_tools() {
        let tools = effective_subagent_tools(&[]);
        assert!(tools.contains(&"read_skill_file".to_string()));
        assert!(tools.contains(&"read_agent_file".to_string()));
    }

    #[test]
    fn test_effective_subagent_tools_dedup() {
        let tools = effective_subagent_tools(&["execute_command".to_string()]);
        assert!(tools.contains(&"execute_command".to_string()));
        assert!(tools.contains(&"read_skill_file".to_string()));
        assert!(tools.contains(&"read_agent_file".to_string()));
        // Ensure no duplicates of the auto-injected tools
        let count_rsf = tools.iter().filter(|t| *t == "read_skill_file").count();
        let count_raf = tools.iter().filter(|t| *t == "read_agent_file").count();
        assert_eq!(count_rsf, 1, "read_skill_file should appear only once");
        assert_eq!(count_raf, 1, "read_agent_file should appear only once");
    }

    #[test]
    fn test_effective_subagent_tools_skips_declared_read_tools() {
        let tools = effective_subagent_tools(&[
            "read_skill_file".to_string(),
            "read_agent_file".to_string(),
            "read_file".to_string(),
        ]);
        assert!(tools.contains(&"read_skill_file".to_string()));
        assert!(tools.contains(&"read_agent_file".to_string()));
        assert!(tools.contains(&"read_file".to_string()));
        // Should not have duplicates
        assert_eq!(tools.iter().filter(|t| *t == "read_skill_file").count(), 1);
    }

    // --- ADR-0025 tool-cap tests 19–23 ---

    fn s(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn adr0025_19_parent_partial_overlap_keeps_shared_tools() {
        // Parent [read_file], request [read_file, execute_command] ⇒ child gets read_file only.
        let parent = s(&["read_file"]);
        let requested = s(&["read_file", "execute_command"]);
        let got =
            resolve_capped_subagent_tools(Some(&parent), Some(&requested), &requested, None, false)
                .unwrap();
        assert_eq!(got, s(&["read_file"]));
    }

    #[test]
    fn adr0025_20_named_agent_intersects_declared() {
        // Declares [read_file, write_file], request [write_file, execute_command],
        // parent has all ⇒ write_file (+ injected read tools).
        let parent = s(&["read_file", "write_file", "execute_command"]);
        let requested = s(&["write_file", "execute_command"]);
        let declared = s(&["read_file", "write_file"]);
        let got = resolve_capped_subagent_tools(
            Some(&parent),
            Some(&requested),
            &requested,
            Some(&declared),
            true,
        )
        .unwrap();
        assert!(got.contains(&"write_file".to_string()));
        // execute_command dropped by declared ∩; read_file not in request.
        assert!(!got.iter().any(|t| t == "execute_command"));
        assert!(got.contains(&"read_skill_file".to_string()));
        assert!(got.contains(&"read_agent_file".to_string()));
        let non_injected: Vec<_> = got
            .iter()
            .filter(|t| *t != "read_skill_file" && *t != "read_agent_file")
            .cloned()
            .collect();
        assert_eq!(non_injected, s(&["write_file"]));
    }

    #[test]
    fn adr0025_21_adhoc_capped_to_parent() {
        let parent = s(&["read_file", "list_files"]);
        let defaults = s(&["read_file", "write_file", "list_files", "execute_command"]);
        let got =
            resolve_capped_subagent_tools(Some(&parent), None, &defaults, None, false).unwrap();
        assert_eq!(got, s(&["read_file", "list_files"]));
    }

    #[test]
    fn adr0025_22_empty_intersection_canonical_error() {
        let parent = s(&["read_file"]);
        let requested = s(&["execute_command"]);
        let err =
            resolve_capped_subagent_tools(Some(&parent), Some(&requested), &requested, None, false)
                .unwrap_err();
        assert_eq!(err, EMPTY_SUBAGENT_TOOLS_MSG);
    }

    #[test]
    fn adr0025_23_nested_spawn_cannot_regain_tool() {
        // Middle agent lacks execute_command; nested request cannot regain it.
        let middle = s(&["read_file", "write_file"]);
        let nested_request = s(&["read_file", "execute_command"]);
        let got = resolve_capped_subagent_tools(
            Some(&middle),
            Some(&nested_request),
            &nested_request,
            None,
            false,
        )
        .unwrap();
        assert_eq!(got, s(&["read_file"]));
        assert!(!got.contains(&"execute_command".to_string()));
    }

    #[test]
    fn test_tool_status_is_not_streamed_to_answer_channel() {
        let source = include_str!("agent.rs");
        let status_line_call = ["format_tool_status", "_line("].concat();
        let stream_status_var = ["stream", "_status_tx"].concat();

        assert!(
            !source.contains(&status_line_call),
            "agent.rs must not format tool-status lines for the assistant answer stream"
        );
        assert!(
            !source.contains(&stream_status_var),
            "agent.rs must not clone a separate stream-status sender for tool progress"
        );
    }

    #[test]
    fn test_reloads_replace_registry_not_just_instance_skills() {
        // Ensure reload paths use `*registry = new_reg` (full replacement)
        // rather than only updating instance_skills while leaving stale bundled entries.
        let source = include_str!("agent.rs");
        // Each reload/write handler should do `*skills = new_reg` or `*agents = new_reg`
        let skills_replace = source.matches("*skills = new_reg").count();
        let agents_replace = source.matches("*agents = new_reg").count();
        assert!(
            skills_replace >= 2,
            "all skill reload paths must replace the entire registry: found {skills_replace}"
        );
        assert!(
            agents_replace >= 2,
            "all agent reload paths must replace the entire registry: found {agents_replace}"
        );
    }

    #[test]
    fn test_now_iso8601_is_valid_rfc3339() {
        let ts = Agent::now_iso8601_static();
        chrono::DateTime::parse_from_rfc3339(&ts).unwrap();
        assert!(ts.ends_with('Z'), "timestamp must be UTC: {}", ts);
    }

    #[test]
    fn parse_one_shot_target_naive_uses_row_tz() {
        use chrono::TimeZone;
        let hkt = chrono_tz::Asia::Hong_Kong;
        let dt = parse_one_shot_target("2099-01-01T09:00:00", hkt).unwrap();
        assert_eq!(
            dt,
            chrono::Utc.with_ymd_and_hms(2099, 1, 1, 1, 0, 0).unwrap()
        );
        let utc = parse_one_shot_target("2099-01-01T09:00:00", chrono_tz::UTC).unwrap();
        assert_eq!(
            utc,
            chrono::Utc.with_ymd_and_hms(2099, 1, 1, 9, 0, 0).unwrap()
        );
    }

    #[test]
    fn parse_one_shot_target_rfc3339_ignores_row_tz() {
        use chrono::TimeZone;
        let dt = parse_one_shot_target("2099-01-01T09:00:00Z", chrono_tz::Asia::Hong_Kong).unwrap();
        assert_eq!(
            dt,
            chrono::Utc.with_ymd_and_hms(2099, 1, 1, 9, 0, 0).unwrap()
        );
    }

    #[test]
    fn test_parse_one_shot_delay_valid() {
        let result = parse_one_shot_delay("2099-12-31T23:59:59", chrono_tz::UTC);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_one_shot_delay_past_returns_err() {
        let result = parse_one_shot_delay("2000-01-01T00:00:00", chrono_tz::UTC);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("already passed"));
    }

    #[test]
    fn test_parse_one_shot_delay_invalid_format() {
        let result = parse_one_shot_delay("next tuesday", chrono_tz::UTC);
        assert!(result.is_err());
    }

    #[test]
    fn test_normalize_cron_expr_pads_five_fields() {
        for (inp, out) in [
            ("0 9 * * *", "0 0 9 * * *"),
            ("*/15 * * * 1-5", "0 */15 * * * 1-5"),
            ("  0 9 * * *  ", "0 0 9 * * *"),
        ] {
            assert_eq!(normalize_cron_expr(inp).unwrap(), out);
        }
    }

    #[test]
    fn test_normalize_cron_expr_six_fields_pass_through() {
        for ok in [
            "0 30 7 * * *",      // every day 07:30:00 (weather-report shape)
            "0 0 9 * * MON-FRI", // weekday mornings
            "0 0 9 * * MON",
            "15 30 12 1,15 * *", // 12:30:15 on the 1st and 15th
            "0 1/10 * * * *",    // sloppy step (croner 4 needs sloppy_ranges)
        ] {
            assert_eq!(normalize_cron_expr(ok).unwrap(), ok);
        }
    }

    #[test]
    fn test_normalize_cron_expr_rejects() {
        for (bad, says) in [
            ("9 * * *", "got 4"),
            ("0 0 9 * * * 2027", "got 7"),
            ("", "got 0"),
            ("@daily", "macros"),
            ("x 9 * * *", "normalised to"),
            // Regression: six words that only *count* as a cron.
            ("not a cron at all here", "Invalid cron"),
            ("0 30 9 * * BADDAY", "Invalid cron"),
            ("99 99 99 99 99 99", "Invalid cron"),
        ] {
            let e = normalize_cron_expr(bad).unwrap_err().to_string();
            assert!(e.contains(says), "{bad:?} -> {e}");
        }
    }

    #[test]
    fn test_subagent_tool_whitelist_always_includes_read_skill_file() {
        // read_skill_file is always available to subagents regardless of whitelist
        let declared: Vec<String> = vec!["mcp_threads_post".to_string()];
        let effective = effective_subagent_tools(&declared);
        assert!(effective.contains(&"read_skill_file".to_string()));
        assert!(effective.contains(&"mcp_threads_post".to_string()));
    }

    #[test]
    fn test_subagent_tool_whitelist_empty_gets_read_tools() {
        let declared: Vec<String> = vec![];
        let effective = effective_subagent_tools(&declared);
        assert!(effective.contains(&"read_skill_file".to_string()));
        assert!(effective.contains(&"read_agent_file".to_string()));
    }

    #[test]
    fn test_subagent_tool_whitelist_deduplicates_read_skill_file() {
        // If the skill already lists read_skill_file, it shouldn't appear twice
        let declared = vec!["read_skill_file".to_string(), "mcp_something".to_string()];
        let effective = effective_subagent_tools(&declared);
        let count = effective.iter().filter(|t| *t == "read_skill_file").count();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_missing_subagent_tools_detected() {
        // If a declared tool is not in all_possible, it should be detectable.
        let declared = vec![
            "read_skill_file".to_string(),
            "mcp_nonexistent_tool".to_string(),
        ];
        let available: Vec<String> = vec!["read_skill_file".to_string()]; // mcp_nonexistent_tool missing
        let missing = missing_subagent_tools(&declared, &available);
        assert_eq!(missing, vec!["mcp_nonexistent_tool".to_string()]);
    }

    #[test]
    fn test_missing_subagent_tools_empty_when_all_present() {
        let declared = vec!["read_skill_file".to_string()];
        let available = vec!["read_skill_file".to_string(), "write_file".to_string()];
        let missing = missing_subagent_tools(&declared, &available);
        assert!(missing.is_empty());
    }

    #[test]
    fn test_assemble_tokens_joins_correctly() {
        let tokens = ["Hello", " ", "world", "!"];
        let assembled: String = tokens.concat();
        assert_eq!(assembled, "Hello world!");
    }

    #[tokio::test]
    async fn test_load_skills_from_single_instance_dir() {
        let dir = tempfile::tempdir().unwrap();
        let instance_dir = dir.path().join("instance-skills");

        tokio::fs::create_dir_all(instance_dir.join("my-skill"))
            .await
            .unwrap();
        tokio::fs::write(instance_dir.join("my-skill/SKILL.md"), "instance content")
            .await
            .unwrap();

        let registry =
            crate::skills::loader::load_skills_from_dir(&instance_dir, instance_dir.clone())
                .await
                .unwrap();

        assert_eq!(registry.len(), 1);
        let skill = registry.get("my-skill").unwrap();
        assert_eq!(skill.name, "my-skill");
        assert_eq!(skill.description, "instance content");
    }

    #[test]
    fn test_is_compacted_regurgitation_new_plain_text_format_detected() {
        let raw = "[RustFox compacted: previous invoke_subagent call with 1200 bytes of arguments]";
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
        assert!(is_compacted_regurgitation(raw, &parsed));
    }

    #[test]
    fn test_is_compacted_regurgitation_old_json_format_detected() {
        let raw = r#"{"_rustfox_compacted_arguments": true, "tool_name": "invoke_subagent", "original_char_count": 1200, "preview": "{\"skill\": \"test\"}"}"#;
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(is_compacted_regurgitation(raw, &parsed));
    }

    #[test]
    fn test_is_compacted_regurgitation_old_json_false_not_detected() {
        let raw = r#"{"_rustfox_compacted_arguments": false, "tool_name": "invoke_subagent"}"#;
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(!is_compacted_regurgitation(raw, &parsed));
    }

    #[test]
    fn test_is_compacted_regurgitation_old_json_missing_field_not_detected() {
        let raw = r#"{"tool_name": "invoke_subagent", "original_char_count": 1200}"#;
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(!is_compacted_regurgitation(raw, &parsed));
    }

    #[test]
    fn test_is_compacted_regurgitation_normal_json_not_detected() {
        let raw = r#"{"skill": "novel-writer", "prompt": "write a chapter"}"#;
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(!is_compacted_regurgitation(raw, &parsed));
    }

    #[test]
    fn test_is_compacted_regurgitation_empty_string_not_detected() {
        let raw = "";
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
        assert!(!is_compacted_regurgitation(raw, &parsed));
    }

    // ---- Available Agents section builder ----

    #[test]
    fn test_format_available_agents_section_both_empty_returns_none() {
        let section = format_available_agents_section("", "", "");
        assert!(
            section.is_none(),
            "expected None when both inputs are empty"
        );
    }

    #[test]
    fn test_format_available_agents_section_only_subagent_nonempty() {
        let section = format_available_agents_section("- sub line", "", "").expect("expected Some");
        assert!(section.contains("# Available Agents"));
        assert!(section.contains("- sub line"));
        assert!(section.contains("All available agents are listed below"));
        assert!(section.contains("invoke_agent"));
        // No separator needed when only one source is present
        assert!(!section.contains("- sub line\n\n"));
    }

    #[test]
    fn test_format_available_agents_section_only_agents_nonempty() {
        let section =
            format_available_agents_section("", "- agent line", "").expect("expected Some");
        assert!(section.contains("# Available Agents"));
        assert!(section.contains("- agent line"));
        assert!(section.contains("All available agents are listed below"));
    }

    #[test]
    fn test_format_available_agents_section_both_nonempty_merged() {
        let section = format_available_agents_section("- sub line", "- agent line", "")
            .expect("expected Some");

        // Header and preamble are present
        assert!(section.contains("# Available Agents"));
        assert!(section.contains("All available agents are listed below"));
        assert!(section.contains("DO NOT try to list agent directories"));

        // Both line sources appear
        assert!(section.contains("- sub line"));
        assert!(section.contains("- agent line"));

        // Subagent block appears before agent block, separated by at least one newline
        let sub_idx = section.find("- sub line").expect("subagent line present");
        let agent_idx = section.find("- agent line").expect("agent line present");
        assert!(
            sub_idx < agent_idx,
            "subagent lines must precede agent lines"
        );
        let between = &section[sub_idx..agent_idx];
        assert!(
            between.contains('\n'),
            "expected a newline separator between subagent and agent lines, got {between:?}"
        );
    }

    #[test]
    fn test_format_available_agents_section_uses_shared_preamble() {
        // The preamble should come from `format_listed_section("agent", ...)`.
        let section = format_available_agents_section("- sub", "- ag", "").expect("expected Some");
        let shared = format_listed_section("agent", AVAILABLE_AGENTS_FOLLOWUP);
        assert!(
            section.contains(&shared),
            "section should embed the shared preamble exactly"
        );
    }

    #[test]
    fn available_agents_spawn_name_loads_pack_not_a_label() {
        assert!(
            AVAILABLE_AGENTS_FOLLOWUP.contains("spawn_agents"),
            "catalog must name spawn_agents"
        );
        assert!(
            AVAILABLE_AGENTS_FOLLOWUP.contains("whitelist"),
            "catalog must say a spawn name applies the tool whitelist"
        );
        assert!(
            AVAILABLE_AGENTS_FOLLOWUP.contains("not a seat label"),
            "catalog must not leave the spawn name as a decorative seat tag"
        );
        let lower = AVAILABLE_AGENTS_FOLLOWUP.to_lowercase();
        assert!(!lower.contains("decorative"));
        assert!(!lower.contains("only lights"));
        let section =
            format_available_agents_section("- **verifier**: Zero-trust", "", "").expect("section");
        assert!(
            section.contains(AVAILABLE_AGENTS_FOLLOWUP),
            "section must use the spawn-name follow-up: {section}"
        );
    }

    #[test]
    fn both_spawn_handlers_delegate_to_execute_spawn_agents() {
        let src = include_str!("agent.rs");
        // Split so this assertion does not count itself.
        let needle = [".execute_spawn", "_agents("].concat();
        assert_eq!(
            src.matches(&needle).count(),
            2,
            "the main loop and the nested subagent loop must both delegate"
        );
    }

    #[test]
    fn test_format_available_agents_section_includes_bot_lines() {
        let section = format_available_agents_section(
            "",
            "- agent line",
            "- **r1** (persona: researcher) — Research specialist",
        )
        .expect("expected Some");
        assert!(section.contains("- **r1** (persona: researcher)"));
        assert!(section.contains("- agent line"));
        let agent_idx = section.find("- agent line").unwrap();
        let bot_idx = section.find("- **r1**").unwrap();
        assert!(agent_idx < bot_idx, "bot lines follow agent-dir lines");
    }

    fn test_bot_cfg(id: &str, persona: &str) -> crate::config::BotConfig {
        crate::config::BotConfig {
            id: id.to_string(),
            bot_token: format!("tok-{id}"),
            allowed_user_ids: vec![1],
            persona: persona.to_string(),
            system_prompt_file: None,
            model: None,
            tools: None,
            fully_silent: false,
        }
    }

    fn test_agent_skill(name: &str, description: &str, tools: Vec<&str>) -> crate::skills::Skill {
        use crate::skills::Skill;

        Skill {
            name: name.to_string(),
            description: description.to_string(),
            trigger: None,
            content: String::new(),
            tags: vec![],
            model: None,
            tools: tools.into_iter().map(str::to_string).collect(),
            max_iterations: None,
            skip_bootstrap: true,
            supervisor_workflow: None,
            supervisor_required_caps: vec![],
        }
    }

    #[test]
    fn test_format_bots_available_lines_excludes_caller_bot_id() {
        let agents = SkillRegistry::new();
        let bots = vec![
            test_bot_cfg("qa", "main"),
            test_bot_cfg("qa2", "researcher"),
        ];
        let lines = format_bots_available_lines(&bots, &agents, Some("qa2"));
        assert!(
            !lines.contains("**qa2**"),
            "caller bot_id must be omitted: {lines}"
        );
        assert!(
            lines.contains("**qa**"),
            "peer bots must remain listed: {lines}"
        );
    }

    #[test]
    fn test_format_bots_available_lines_lists_id_and_copies_description() {
        let mut agents = SkillRegistry::new();
        agents.register(
            test_agent_skill(
                "researcher",
                "Research specialist. Web/docs digests with citations.",
                vec!["read_file"],
            ),
            std::path::PathBuf::from("/tmp/researcher"),
        );
        let bots = vec![
            test_bot_cfg("main", "main"),
            test_bot_cfg("r1", "researcher"),
        ];
        let lines = format_bots_available_lines(&bots, &agents, None);
        assert!(lines.contains("- **main**:"));
        assert!(lines.contains("- **r1** (persona: researcher) — Research specialist"));
        assert!(lines.contains("invoke_agent(agent=\"r1\""));
        assert!(lines.contains("persona alias: `researcher`"));
    }

    #[test]
    fn test_bot_id_equals_persona_skips_duplicate_agent_line() {
        let mut agents = SkillRegistry::new();
        agents.register(
            test_agent_skill("researcher", "Research specialist from agents/", vec![]),
            std::path::PathBuf::from("/tmp/researcher"),
        );
        agents.register(
            test_agent_skill("verifier", "Zero-trust verifier", vec![]),
            std::path::PathBuf::from("/tmp/verifier"),
        );
        let bots = vec![test_bot_cfg("researcher", "researcher")];
        let covered = bot_ids_covering_persona(&bots);
        assert!(covered.contains("researcher"));
        let agent_lines = format_agent_lines_excluding(&agents, &covered);
        assert!(
            !agent_lines.contains("**researcher**"),
            "agents/ line for id==persona must be dropped: {agent_lines}"
        );
        assert!(agent_lines.contains("**verifier**"));
        let bot_lines = format_bots_available_lines(&bots, &agents, None);
        assert!(bot_lines.contains("- **researcher**: Research specialist from agents/"));
        let section = format_available_agents_section("", &agent_lines, &bot_lines).expect("Some");
        assert_eq!(
            section.matches("**researcher**").count(),
            1,
            "researcher must appear exactly once"
        );
    }

    #[test]
    fn test_build_btw_context_removes_orphaned_tool_use() {
        use crate::llm::{FunctionCall, ToolCall};
        let assistant = ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "orphaned_call".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"path":"x"}"#.into(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        };
        let msgs = vec![assistant];
        let result = build_btw_context(&msgs, "test question");
        let forked = &result[..result.len() - 1];
        for msg in forked {
            assert!(
                msg.tool_calls.as_ref().is_none_or(|c| c.is_empty()),
                "orphaned tool_use should be stripped"
            );
        }
    }

    #[test]
    fn test_build_btw_context_preserves_matched_tool_calls() {
        use crate::llm::{FunctionCall, ToolCall};
        let tool_msg = ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::from_text("result")),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            reasoning_content: None,
        };
        let assistant = ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"path":"x"}"#.into(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        };
        let msgs = vec![tool_msg, assistant];
        let result = build_btw_context(&msgs, "test question");
        let forked = &result[..result.len() - 1];
        let has_tool_calls = forked
            .iter()
            .any(|m| m.tool_calls.as_ref().is_some_and(|c| !c.is_empty()));
        assert!(has_tool_calls, "matched tool_use should be preserved");
    }

    #[test]
    fn test_build_btw_context_text_only_messages_unchanged() {
        let msgs = vec![ChatMessage {
            role: "user".to_string(),
            content: Some(MessageContent::from_text("hello")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }];
        let result = build_btw_context(&msgs, "question");
        assert!(result.len() > msgs.len(), "should append question");
        assert_eq!(
            result[0].content.as_ref().map(|c| c.as_text()),
            Some("hello".to_string())
        );
    }

    #[test]
    fn test_build_btw_context_empty_list() {
        let result = build_btw_context(&[], "question");
        assert_eq!(result.len(), 1, "only the question message");
        assert!(result[0]
            .content
            .as_ref()
            .map(|c| c.as_text())
            .unwrap_or_default()
            .contains("question"));
    }

    #[test]
    fn test_build_btw_context_drops_schedule_segment() {
        let msgs = vec![
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::from_text("earlier chat")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "assistant".to_string(),
                content: Some(MessageContent::from_text(
                    "[schedule:sched-1]\ninbox is quiet",
                )),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
        ];
        let result = build_btw_context(&msgs, "question");
        let blob = result
            .iter()
            .map(|m| m.content.as_ref().map(|c| c.as_text()).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(blob.contains("earlier chat"), "{blob}");
        assert!(blob.contains("question"), "{blob}");
        assert!(
            !blob.contains("[schedule:sched-1]") && !blob.contains("inbox is quiet"),
            "btw fork must not carry the schedule segment: {blob}"
        );
    }

    // ---------------------------------------------------------------
    // ADR-0013: run-stop classification (max-iterations notify policy)
    // ---------------------------------------------------------------

    #[test]
    fn run_outcome_flags_max_iterations_for_the_runner() {
        let stalled = RunOutcome {
            text: "I've reached the maximum number of tool call iterations.".to_string(),
            stop: RunStop::MaxIterations,
            transcript: None,
            rewritten_by_guard: None,
            detached: false,
        };
        assert!(
            stalled.is_max_iterations(),
            "the runner must be able to tell a budget-exhausted run from a clean one"
        );
    }

    #[test]
    fn clean_runs_are_never_treated_as_stalled() {
        for stop in [RunStop::FinalResponse, RunStop::Cancelled, RunStop::Llm] {
            let o = RunOutcome {
                text: "x".to_string(),
                stop,
                transcript: None,
                rewritten_by_guard: None,
                detached: false,
            };
            assert!(
                !o.is_max_iterations(),
                "stop reason {stop:?} must not trigger the human gate"
            );
        }
    }

    /// The two-strike policy hinges on this: a max-iterations run is recorded
    /// as a human-gated row, never an auto-fire one. Guard the distinction at
    /// the type level so a future refactor can't quietly swap them.
    /// ADR-0040: human Retry kick claims (mark_dispatched) then sends on
    /// job_tx — same path as the watchdog, no Telegram network.
    #[tokio::test]
    async fn human_retry_kick_claims_and_enqueues_job() {
        use crate::scheduler::reminders::ScheduledTaskStore;
        use crate::scheduler::reruns::RerunQueue;
        use rusqlite::Connection;
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let conn: Arc<Mutex<Connection>> =
            Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
        {
            let c = conn.lock().await;
            c.execute_batch(
                "CREATE TABLE pending_reruns (
                    id TEXT PRIMARY KEY, task_id TEXT NOT NULL, original_run_id TEXT NOT NULL,
                    fail_reason TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                    state TEXT NOT NULL, next_eligible_at TEXT NOT NULL,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')),
                    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
                );
                CREATE TABLE scheduled_tasks (
                    id TEXT PRIMARY KEY, scheduler_job_id TEXT, user_id TEXT NOT NULL,
                    chat_id TEXT NOT NULL, platform TEXT NOT NULL, trigger_type TEXT NOT NULL,
                    trigger_value TEXT NOT NULL, prompt TEXT NOT NULL, description TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'active',
                    created_at TEXT NOT NULL DEFAULT (datetime('now')), next_run_at TEXT,
                    deleted_at TEXT, bot_id TEXT NOT NULL, timezone TEXT NOT NULL DEFAULT 'UTC',
                    expected_artifact TEXT, artifact_grace_secs INTEGER NOT NULL DEFAULT 900
                );",
            )
            .unwrap();
            c.execute(
                "INSERT INTO scheduled_tasks
                 (id, user_id, chat_id, platform, trigger_type, trigger_value, prompt, description, bot_id)
                 VALUES ('t1', '42', '100', 'telegram', 'one_shot', '2026-01-01T00:00:00Z', 'do it', 'desc', 'bot-a')",
                [],
            )
            .unwrap();
        }
        let queue = RerunQueue::new(Arc::clone(&conn));
        let store = ScheduledTaskStore::new(Arc::clone(&conn));
        let id = queue
            .enqueue_manual("t1", "run-1", "run timeout")
            .await
            .unwrap();
        assert!(queue.retry(&id).await.unwrap());
        assert_eq!(queue.due().await.unwrap().len(), 1);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let bots: HashMap<String, Arc<teloxide::Bot>> = HashMap::new();
        Agent::kick_human_retry(&queue, &store, &tx, &bots, &id)
            .await
            .unwrap();

        let row = queue.get(&id).await.unwrap().unwrap();
        assert_eq!(row.attempts, 1, "claim bumps attempts before send");
        assert!(
            queue.due().await.unwrap().is_empty(),
            "claimed row must leave due()"
        );
        let req = rx.try_recv().expect("job dispatched on channel");
        assert_eq!(req.rerun_id.as_deref(), Some(id.as_str()));
        assert_eq!(req.task_id, "t1");
        assert!(
            req.continue_from.is_none(),
            "no checkpoint → ADR-0013 full replay"
        );
    }

    /// ADR-0039: when a timeout checkpoint exists, kick takes it and attaches
    /// continue_from (sync kick still claims + dispatches).
    #[tokio::test]
    async fn human_retry_kick_continues_when_checkpoint_present() {
        use crate::llm::{ChatMessage, MessageContent};
        use crate::scheduler::checkpoint::{
            continue_iteration_budget, CheckpointStopKind, CheckpointStore, TranscriptCheckpoint,
        };
        use crate::scheduler::reminders::ScheduledTaskStore;
        use crate::scheduler::reruns::RerunQueue;
        use rusqlite::Connection;
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let conn: Arc<Mutex<Connection>> =
            Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
        {
            let c = conn.lock().await;
            c.execute_batch(
                "CREATE TABLE pending_reruns (
                    id TEXT PRIMARY KEY, task_id TEXT NOT NULL, original_run_id TEXT NOT NULL,
                    fail_reason TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                    state TEXT NOT NULL, next_eligible_at TEXT NOT NULL,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')),
                    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
                );
                CREATE TABLE scheduled_tasks (
                    id TEXT PRIMARY KEY, scheduler_job_id TEXT, user_id TEXT NOT NULL,
                    chat_id TEXT NOT NULL, platform TEXT NOT NULL, trigger_type TEXT NOT NULL,
                    trigger_value TEXT NOT NULL, prompt TEXT NOT NULL, description TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'active',
                    created_at TEXT NOT NULL DEFAULT (datetime('now')), next_run_at TEXT,
                    deleted_at TEXT, bot_id TEXT NOT NULL, timezone TEXT NOT NULL DEFAULT 'UTC',
                    expected_artifact TEXT, artifact_grace_secs INTEGER NOT NULL DEFAULT 900
                );",
            )
            .unwrap();
            c.execute(
                "INSERT INTO scheduled_tasks
                 (id, user_id, chat_id, platform, trigger_type, trigger_value, prompt, description, bot_id)
                 VALUES ('t1', '42', '100', 'telegram', 'one_shot', '2026-01-01T00:00:00Z', 'do it', 'desc', 'bot-a')",
                [],
            )
            .unwrap();
        }
        let queue = RerunQueue::new(Arc::clone(&conn));
        let store = ScheduledTaskStore::new(Arc::clone(&conn));
        let id = queue
            .enqueue_manual("t1", "run-1", "run timeout")
            .await
            .unwrap();
        let cps = CheckpointStore::new(Arc::clone(&conn));
        let snap = TranscriptCheckpoint {
            messages: vec![ChatMessage {
                role: "user".into(),
                content: Some(MessageContent::Text("partial".into())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }],
            iteration: 100,
            dangling_tool_ids: vec![],
            stop_kind: CheckpointStopKind::MaxIterations,
        };
        cps.save(&id, Some("run-1"), &snap).await.unwrap();
        assert!(queue.retry(&id).await.unwrap());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let bots: HashMap<String, Arc<teloxide::Bot>> = HashMap::new();
        Agent::kick_human_retry(&queue, &store, &tx, &bots, &id)
            .await
            .unwrap();

        let req = rx.try_recv().expect("job dispatched");
        let cp = req
            .continue_from
            .expect("checkpoint must attach for continue");
        assert_eq!(cp.iteration, 100);
        assert_eq!(cp.stop_kind, CheckpointStopKind::MaxIterations);
        assert_eq!(cp.messages.len(), 1);
        assert_eq!(
            continue_iteration_budget(100, cp.iteration, cp.stop_kind),
            100,
            "IterationStall retry dispatches a checkpoint whose loop budget is the full cap"
        );
        assert!(
            cps.get(&id).await.unwrap().is_none(),
            "kick must clear checkpoint after successful dispatch"
        );
    }

    #[tokio::test]
    async fn manual_enqueue_is_awaiting_user_and_never_due() {
        use crate::scheduler::reruns::{RerunQueue, RerunState};
        use rusqlite::Connection;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let conn: Arc<Mutex<Connection>> =
            Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
        {
            let c = conn.lock().await;
            c.execute_batch(
                "CREATE TABLE pending_reruns (
                    id TEXT PRIMARY KEY, task_id TEXT NOT NULL, original_run_id TEXT NOT NULL,
                    fail_reason TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                    state TEXT NOT NULL DEFAULT 'queued', next_eligible_at TEXT NOT NULL,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')),
                    updated_at TEXT NOT NULL DEFAULT (datetime('now')));",
            )
            .unwrap();
        }
        let q = RerunQueue::new(conn.clone());
        let id = q
            .enqueue_manual("t1", "run-1", "Reached max iterations (25)")
            .await
            .unwrap();
        let row = q.get(&id).await.unwrap().unwrap();
        assert_eq!(row.state, RerunState::AwaitingUser);
        assert_eq!(
            row.attempts, 1,
            "pre-burned attempt: no auto re-fire budget"
        );
        {
            let c = conn.lock().await;
            c.execute(
                "UPDATE pending_reruns SET next_eligible_at = datetime('now','-1 hour') WHERE id=?1",
                rusqlite::params![id],
            )
            .unwrap();
        }
        assert!(
            q.due().await.unwrap().is_empty(),
            "a stalled run must never be auto-dispatched, even when overdue"
        );
    }

    #[test]
    fn steer_attaches_only_for_interactive_steer_mode() {
        assert!(attach_steer(None, MidRunMode::Steer));
        assert!(!attach_steer(None, MidRunMode::Queue));
        assert!(
            !attach_steer(Some("sched-1"), MidRunMode::Steer),
            "scheduled runs must not receive inbound steer"
        );
        assert!(!attach_steer(Some("sched-1"), MidRunMode::Queue));
    }

    #[test]
    fn cancel_key_splits_interactive_and_scheduled_lanes() {
        let interactive = cancel_key("main", "42", CancelLane::Interactive);
        let scheduled = cancel_key("main", "42", CancelLane::Scheduled);
        assert_eq!(interactive, session_key("main", "42"));
        assert_ne!(interactive, scheduled);
        assert!(scheduled.ends_with(":sched"));
        assert_ne!(
            cancel_key("bot_a", "42", CancelLane::Scheduled),
            cancel_key("bot_b", "42", CancelLane::Scheduled)
        );
        assert_eq!(cancel_lane_for_schedule(None), CancelLane::Interactive);
        assert_eq!(cancel_lane_for_schedule(Some("job")), CancelLane::Scheduled);
    }

    #[test]
    fn test_session_key_isolates_bots_for_same_user() {
        assert_eq!(session_key("main", "42"), "main:42");
        assert_eq!(
            session_key("", "42"),
            format!("{}:42", crate::platform::DEFAULT_BOT_ID)
        );
        assert_ne!(
            session_key("bot_a", "user1"),
            session_key("bot_b", "user1"),
            "/stop on bot A must not share a key with bot B"
        );
    }

    /// Cancel-registry keying: cancelling bot_a must not cancel bot_b for the
    /// same Telegram user. Mirrors Agent::{register_cancel_token,cancel_processing}.
    #[tokio::test]
    async fn test_cancel_token_for_bot_a_does_not_cancel_bot_b() {
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::Mutex;
        use tokio_util::sync::CancellationToken;

        let registry: Arc<Mutex<HashMap<String, CancellationToken>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let register =
            |bot_id: &'static str,
             user_id: &'static str,
             reg: Arc<Mutex<HashMap<String, CancellationToken>>>| async move {
                let token = CancellationToken::new();
                let key = session_key(bot_id, user_id);
                reg.lock().await.insert(key, token.clone());
                token
            };
        let cancel = |bot_id: &'static str,
                      user_id: &'static str,
                      reg: Arc<Mutex<HashMap<String, CancellationToken>>>| async move {
            let key = session_key(bot_id, user_id);
            let mut map = reg.lock().await;
            if let Some(token) = map.remove(&key) {
                token.cancel();
                true
            } else {
                false
            }
        };

        let token_a = register("bot_a", "user1", registry.clone()).await;
        let token_b = register("bot_b", "user1", registry.clone()).await;

        assert!(cancel("bot_a", "user1", registry.clone()).await);
        assert!(token_a.is_cancelled());
        assert!(
            !token_b.is_cancelled(),
            "cancelling bot_a must leave bot_b's token intact"
        );
        assert!(
            registry
                .lock()
                .await
                .contains_key(&session_key("bot_b", "user1")),
            "bot_b session must still be registered"
        );
    }
    #[test]
    fn resume_after_cap_names_previous_task_and_checkpoint() {
        let msg = |role: &str, text: &str| ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::from_text(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        let history = vec![
            msg("user", "can you help me to check last night schedule jobs?"),
            msg("system", "[CHECKPOINT]\nTools already used: execute_command×20. Best draft: jobs failed ollama context."),
            msg("assistant", "I've reached the maximum number of tool call iterations (used 30 / remaining 0 / cap 30)."),
        ];
        let instruction = resume_instruction(&history, "resume").expect("resume instruction");
        assert!(instruction.contains("check last night schedule jobs"));
        assert!(instruction.contains("jobs failed ollama context"));
        assert!(instruction.contains("Do not ask for clarification"));
        assert!(resume_instruction(&history, "what is the weather").is_none());
    }

    #[test]
    fn resume_after_draft_checkpoint_without_cap_phrase_reconnects() {
        let msg = |role: &str, text: &str| ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::from_text(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        // Cap stop that surfaced a draft: no cap phrase anywhere.
        let history = vec![
            msg("user", "can you help me to check last night schedule jobs?"),
            msg(
                "system",
                "[CHECKPOINT]\nOriginal task: check last night schedule jobs. Best draft: jobs failed ollama context.",
            ),
            msg(
                "assistant",
                "Report: jobs failed, root cause ollama context.\n\n[Stopped before final verification. Say resume to continue from here.]",
            ),
        ];
        let instruction = resume_instruction(&history, "resume").expect("resume instruction");
        assert!(instruction.contains("check last night schedule jobs"));
        assert!(instruction.contains("jobs failed ollama context"));
        assert!(instruction.contains("Do not ask for clarification"));
        // A newer task supersedes the checkpoint.
        let mut stale = history.clone();
        stale.push(msg("user", "what is the weather tomorrow?"));
        stale.push(msg("assistant", "Sunny."));
        assert!(resume_instruction(&stale, "resume").is_none());
        // Normal final answer with no checkpoint: no spurious resume.
        let normal = vec![msg("user", "hi"), msg("assistant", "Hello, all done.")];
        assert!(resume_instruction(&normal, "resume").is_none());
    }
}
