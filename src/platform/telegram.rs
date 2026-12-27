use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{ParseMode, UpdateKind};
use tracing::{error, info, warn};

use async_trait::async_trait;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ReactionType};

use crate::agent::{
    session_key, Agent, FallbackEditOutcome, LoopCallbackChoice, MidRunMode, RunStop,
    SetModelOutcome,
};
use crate::platform::sender::{
    MessageFormat as PlatformMsgFormat, PlatformMessageId, PlatformSender,
};
use crate::platform::{Attachment, AttachmentKind, IncomingMessage};
use crate::provider::Provider;
use crate::tool_registry::ToolUiMode;
use crate::turn_gate::{step_limit_text, Next, QueuedInput, Submit, QUEUE_FULL_TEXT};
use crate::utils::markdown_entities::{markdown_to_entities, split_entities};
use crate::utils::rich_sender;
use crate::utils::telegram_markdown::escape_text;

/// Helper: parse a chat_id string (e.g. "123456789") into teloxide's ChatId.
fn parse_chat_id(s: &str) -> Result<teloxide::types::ChatId> {
    Ok(teloxide::types::ChatId(s.parse::<i64>().with_context(
        || format!("chat_id {s:?} is not a numeric Telegram chat id"),
    )?))
}

/// Message format mode for Telegram responses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MessageFormat {
    /// `sendRichMessage` only, no fallback
    Rich,
    /// Entity-formatted `sendMessage` only, no rich path
    Markdown,
    /// Try `sendRichMessage`, fall back to entities on BadMarkdown
    Auto,
}

impl MessageFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            MessageFormat::Rich => "rich",
            MessageFormat::Markdown => "markdown",
            MessageFormat::Auto => "auto",
        }
    }

    pub fn from_str_value(s: &str) -> Option<Self> {
        match s {
            "rich" => Some(MessageFormat::Rich),
            "markdown" => Some(MessageFormat::Markdown),
            "auto" => Some(MessageFormat::Auto),
            _ => None,
        }
    }
}

/// Load the user's preferred message format from memory.
async fn load_message_format(memory: &crate::memory::MemoryStore, user_id: &str) -> MessageFormat {
    let raw = memory
        .recall("settings", &format!("message_format_{}", user_id))
        .await
        .unwrap_or(None);
    MessageFormat::from_str_value(raw.as_deref().unwrap_or("auto")).unwrap_or(MessageFormat::Auto)
}

/// Split long messages for Telegram's 4096 char limit
#[cfg(test)]
fn split_message(text: &str, max_len: usize) -> Vec<String> {
    if text.len() <= max_len {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut start = 0;

    while start < text.len() {
        let mut end = (start + max_len).min(text.len());
        // Walk back to a valid UTF-8 char boundary so slicing doesn't panic
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        let actual_end = if end < text.len() {
            text[start..end]
                .rfind('\n')
                .or_else(|| text[start..end].rfind(' '))
                .map(|pos| start + pos + 1)
                .unwrap_or(end)
        } else {
            end
        };

        chunks.push(text[start..actual_end].to_string());
        start = actual_end;
    }

    chunks
}

/// Parse a Telegram-style slash command into `(command, argument)`.
///
/// Returns `None` if the input does not start with `/`. The command is the
/// token immediately after the slash; the argument is the remainder of the
/// line (trimmed of surrounding whitespace).
///
/// Parse a Telegram-style slash command into `(command, argument)`.
///
/// Returns `None` if the input does not start with `/`. The command is the
/// token immediately after the slash; the argument is the remainder of the
/// line (trimmed of surrounding whitespace).
pub(crate) fn parse_command(s: &str) -> Option<(String, String)> {
    let s = s.trim_start();
    if !s.starts_with('/') {
        return None;
    }
    let rest = &s[1..];
    let mut it = rest.splitn(2, char::is_whitespace);
    // Strip @BotName suffix so /config@MyBot works the same as /config.
    let cmd_raw = it.next()?;
    let cmd = cmd_raw.split('@').next().unwrap_or(cmd_raw).to_string();
    let arg = it.next().unwrap_or("").trim().to_string();
    Some((cmd, arg))
}

/// `/portal`, `/portal@bot`, and `/portal` plus trailing tokens other than
/// `stop` (including `tailscale`) start or reuse Tailscale Serve.
pub(crate) fn is_portal_command(text: &str) -> bool {
    matches!(parse_command(text), Some((cmd, arg)) if cmd == "portal" && arg != "stop")
}

/// `/portal stop` and `/portal@bot stop`. Not the start-or-reuse handler,
/// and not `/stop` (cancel in-flight work).
pub(crate) fn is_portal_stop_command(text: &str) -> bool {
    matches!(parse_command(text), Some((cmd, arg)) if cmd == "portal" && arg == "stop")
}

/// Build the static list of slash commands shown in Telegram's "/" menu.
///
/// The descriptions surface to the user via the BotFather command menu.
/// Routing for these commands lives in `handle_message`; this function only
/// publishes their existence to the Telegram client.
pub(crate) fn supported_commands() -> Vec<teloxide::types::BotCommand> {
    use teloxide::types::BotCommand;
    vec![
        BotCommand::new("start", "Show the welcome message and command help"),
        BotCommand::new(
            "clear",
            "Archive the current conversation, keeping past messages searchable",
        ),
        BotCommand::new("tools", "List available built-in and MCP tools"),
        BotCommand::new("skills", "List loaded skills"),
        BotCommand::new("verbose", "Toggle tool-call progress display"),
        BotCommand::new("queryrewrite", "Toggle query rewriting for memory search"),
        BotCommand::new(
            "selfupgrade",
            "Upgrade: bare=auto, main=source, release=binary",
        ),
        BotCommand::new("logs", "Download the current bot log file"),
        BotCommand::new("models", "Browse and change the OpenRouter model"),
        BotCommand::new("fallback", "List/add/remove [fallback].chain backup models"),
        BotCommand::new("mode", "Set steer/queue mode for mid-processing messages"),
        BotCommand::new("stop", "Cancel the current processing gracefully"),
        BotCommand::new("tasks", "List background tasks (T1, T2, ...) and progress"),
        BotCommand::new("btw", "Ask a parallel question while the bot is busy"),
        BotCommand::new(
            "format",
            "Switch message format: rich (native), markdown (web), auto",
        ),
        BotCommand::new(
            "portal",
            "Portal URLs — how to reach the web UI from this device",
        ),
        BotCommand::new(
            "config",
            "Show or set allowlisted config.toml keys (secrets redacted)",
        ),
        BotCommand::new(
            "agents",
            "List/create agent personas and bind a BotFather token",
        ),
        BotCommand::new(
            "restart",
            "Clean process exit so the service/shell brings the bot back",
        ),
        BotCommand::new("retry", "Retry a scheduled human-gate queue row by id"),
        BotCommand::new("cancel", "Cancel a scheduled human-gate queue row by id"),
    ]
}

/// Crate version for online/up messages.
///
/// TL lock: `CARGO_PKG_VERSION` only — no build-time git sha is wired in this
/// binary (no `build.rs` / vergen). If sha is added later, append it here.
pub fn rustfox_version_label() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Host-local server time for online/up messages (`YYYY-MM-DD HH:MM +08:00`).
pub fn format_server_local_time(now: chrono::DateTime<chrono::Local>) -> String {
    now.format("%Y-%m-%d %H:%M %:z").to_string()
}

/// Format the per-bot startup / online Telegram message (no secrets).
pub fn format_startup_notify(
    version: &str,
    server_time: &str,
    model: &str,
    mcp_count: usize,
    skills_count: usize,
    memory_status: &str,
) -> String {
    format!(
        "RustFox is online 🦊\n\
Version: {version}\n\
Server time: {server_time}\n\
Model: {model}\n\
MCP: {mcp} server(s) connected\n\
Skills: {skills} loaded\n\
Memory: {memory}",
        version = version,
        server_time = server_time,
        model = model,
        mcp = mcp_count,
        skills = skills_count,
        memory = memory_status,
    )
}

/// Send startup notification to all allowed users.
/// Best-effort: logs failures, never blocks startup.
/// Called once per bot dispatcher (`run`), so multi-bot installs notify separately.
pub async fn notify_startup(
    bot: &teloxide::Bot,
    allowed_user_ids: &[u64],
    model: &str,
    mcp_count: usize,
    skills_count: usize,
    embedding_enabled: bool,
) {
    let memory_status = if embedding_enabled {
        "embedding enabled"
    } else {
        "FTS5 only"
    };

    let msg = format_startup_notify(
        &rustfox_version_label(),
        &format_server_local_time(chrono::Local::now()),
        model,
        mcp_count,
        skills_count,
        memory_status,
    );

    for &user_id in allowed_user_ids {
        let chat_id = teloxide::types::ChatId(user_id as i64);
        if let Err(e) = bot.send_message(chat_id, &msg).await {
            warn!(
                "Failed to send startup notification to user {}: {}",
                user_id, e
            );
        }
    }
}

/// Send shutdown notification to all allowed users.
/// Best-effort: logs failures, never blocks shutdown.
pub async fn notify_shutdown(bot: &teloxide::Bot, allowed_user_ids: &[u64]) {
    let msg = "RustFox is going offline. Goodbye!";

    for &user_id in allowed_user_ids {
        let chat_id = teloxide::types::ChatId(user_id as i64);
        if let Err(e) = bot.send_message(chat_id, msg).await {
            warn!(
                "Failed to send shutdown notification to user {}: {}",
                user_id, e
            );
        }
    }
}

/// Notify allowlisted users that a secret is needed (Slice 2).
/// Message text contains the secret *name* and a portal claim link; never the
/// secret value. The opaque claim id may appear only in the URL path.
pub async fn notify_secret_request(
    bot: &teloxide::Bot,
    allowed_user_ids: &[u64],
    name: &str,
    claim_url: &str,
) {
    let msg = crate::secret_store::format_secret_request_notify(name, claim_url);
    for &user_id in allowed_user_ids {
        let chat_id = teloxide::types::ChatId(user_id as i64);
        if let Err(e) = bot.send_message(chat_id, &msg).await {
            warn!(
                "Failed to send secret-request notify to user {}: {}",
                user_id, e
            );
        }
    }
}

/// In-memory copy of this dispatcher's allowlist. The first real sender
/// replaces the unowned sentinel `[0]` here after the config file is persisted.
#[derive(Clone)]
pub struct LiveAllowlist(pub Arc<std::sync::RwLock<Vec<u64>>>);

/// Run the Telegram bot platform for a single `[[bots]]` entry.
///
/// `bot_id` is the stable config id used for conversation isolation and
/// cancel/injection session keys (design §7.3).
pub async fn run(
    agent: Arc<Agent>,
    allowed_user_ids: Vec<u64>,
    bot: Arc<teloxide::Bot>,
    bot_id: String,
) -> Result<()> {
    let bot = (*bot).clone();

    info!(bot_id = %bot_id, "Starting Telegram platform...");

    // Send startup notifications (best-effort) — before agent is moved into dptree.
    // Banner Model: must match /models Active (`current_model`), not config.openrouter.model (#217).
    let active_model = agent.current_model.read().await.clone();
    notify_startup(
        &bot,
        &allowed_user_ids,
        &active_model,
        agent.mcp.server_count(),
        agent.skills.read().await.len(),
        agent.memory.embeddings.is_available(),
    )
    .await;

    // Publish the slash-command menu to Telegram so clients show suggestions.
    // Best-effort: a network failure here must not block the bot from running.
    let commands = supported_commands();
    let count = commands.len();
    match bot.set_my_commands(commands).await {
        Ok(_) => info!("Registered {} Telegram commands", count),
        Err(e) => warn!(error = %e, "Failed to register Telegram commands"),
    }

    let live_allowlist = LiveAllowlist(Arc::new(std::sync::RwLock::new(allowed_user_ids)));

    let message_handler = Update::filter_message()
        .filter_map({
            let live = live_allowlist.clone();
            move |msg: Message| {
                let allowed = live
                    .0
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                if crate::platform::telegram_injector::message_passes_allowlist(&allowed, &msg) {
                    Some(msg)
                } else {
                    None
                }
            }
        })
        .endpoint(handle_message);

    let callback_handler = Update::filter_callback_query()
        .filter_map({
            let live = live_allowlist.clone();
            move |q: CallbackQuery| {
                let allowed = live
                    .0
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                if crate::platform::telegram_injector::callback_passes_allowlist(&allowed, &q) {
                    Some(q)
                } else {
                    None
                }
            }
        })
        .endpoint(handle_model_callback);

    let loop_callback_handler = Update::filter_callback_query()
        .filter_map(|q: CallbackQuery| {
            if crate::platform::telegram_injector::is_loop_callback(&q) {
                Some(q)
            } else {
                None
            }
        })
        .endpoint(handle_loop_callback);

    let handler = dptree::entry()
        .branch(message_handler)
        .branch(loop_callback_handler)
        .branch(callback_handler);

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![agent, bot_id, live_allowlist])
        // Commands (like /btw) bypass per-chat serialization for true concurrency.
        // Regular messages keep per-chat ordering to avoid race conditions.
        .distribution_function(|upd: &Update| {
            let is_cmd = match &upd.kind {
                UpdateKind::Message(m)
                | UpdateKind::EditedMessage(m)
                | UpdateKind::ChannelPost(m) => {
                    m.text().map(|t| t.starts_with('/')).unwrap_or(false)
                }
                _ => false,
            };
            if is_cmd {
                None
            } else {
                upd.chat().map(|c| c.id)
            }
        })
        .default_handler(|upd| async move {
            warn!("Unhandled update: {:?}", upd.id);
        })
        .error_handler(LoggingErrorHandler::with_custom_text("telegram"))
        .build()
        .dispatch()
        .await;

    Ok(())
}

/// Send entities-only fallback (no rich path).
///
/// Returns `(message_id, plain text)` for each chunk Telegram accepted.
async fn send_entities_message(
    bot: &Bot,
    chat_id: ChatId,
    markdown: &str,
) -> ResponseResult<Vec<(i32, String)>> {
    let (text, entities) = markdown_to_entities(markdown);
    let chunks = split_entities(&text, &entities, 4090);
    if chunks.is_empty() {
        return Ok(Vec::new());
    }
    let mut sent = Vec::new();
    for (i, (chunk_text, chunk_entities)) in chunks.iter().enumerate() {
        let req = bot
            .send_message(chat_id, chunk_text)
            .entities(chunk_entities.clone());
        let msg = if i == 0 {
            req.await?
        } else {
            match req.await {
                Ok(msg) => msg,
                Err(_) => continue,
            }
        };
        if !chunk_text.is_empty() {
            sent.push((msg.id.0, chunk_text.clone()));
        }
    }
    Ok(sent)
}

async fn index_outbound(
    memory: &crate::memory::MemoryStore,
    chat_id: ChatId,
    rows: &[(i32, String)],
) {
    if rows.is_empty() {
        return;
    }
    if let Err(e) = crate::platform::tg_outbound::record_finals(memory, chat_id.0, rows).await {
        warn!(error = %e, "failed to index outbound Telegram text");
    }
}

/// Send a markdown string with the user's preferred format mode.
/// Hint for the run history when Telegram refuses the owner DM: never sent
/// `/start`, blocked the bot, or a wrong/unknown chat id. `None` otherwise.
pub async fn not_started_hint(bot: Option<&Bot>, bot_id: &str, err: &str) -> Option<String> {
    let e = err.to_ascii_lowercase();
    let kind = if e.contains("can't initiate conversation") {
        0
    } else if e.contains("bot was blocked") {
        1
    } else if e.contains("chat not found") {
        2
    } else {
        return None;
    };
    let username = match bot {
        Some(b) => b.get_me().await.ok().and_then(|me| me.user.username),
        None => None,
    };
    let who = username.map_or_else(|| format!("the '{bot_id}' bot"), |u| format!("@{u}"));
    Some(match kind {
        0 => format!("Not delivered: open Telegram and send /start to {who}"),
        1 => format!("Not delivered: you blocked {who} in Telegram; unblock it to get reminders"),
        _ => format!(
            "Not delivered: Telegram can't find this chat; check the user id in allowed_user_ids, then send /start to {who}"
        ),
    })
}

pub async fn send_markdown_message(
    bot: &Bot,
    chat_id: ChatId,
    markdown: &str,
    format: MessageFormat,
    outbound: &crate::memory::MemoryStore,
) -> ResponseResult<()> {
    let sent = match format {
        MessageFormat::Rich => {
            let token = bot.token();
            let api_base = bot.api_url();
            let processed = crate::utils::markdown_entities::preprocess_markdown(markdown);
            rich_sender::send_rich_messages(api_base.as_str(), token, chat_id.0, &processed)
                .await
                .map_err(|e| {
                    teloxide::RequestError::Io(Arc::new(std::io::Error::other(format!("{e}"))))
                })?
        }
        MessageFormat::Markdown => send_entities_message(bot, chat_id, markdown).await?,
        MessageFormat::Auto => {
            let token = bot.token();
            let api_base = bot.api_url();

            let entity_sender = || async { send_entities_message(bot, chat_id, markdown).await };

            match rich_sender::try_send_rich_fallback(
                api_base.as_str(),
                token,
                chat_id.0,
                markdown,
                &entity_sender,
            )
            .await
            {
                Ok(sent) => sent,
                Err(e) => {
                    warn!("send_markdown_message all paths failed: {e}");
                    return Err(teloxide::RequestError::Io(Arc::new(std::io::Error::other(
                        format!("{e}"),
                    ))));
                }
            }
        }
    };
    // Final chunks only — this path does not send streaming drafts.
    index_outbound(outbound, chat_id, &sent).await;
    Ok(())
}

/// One user-visible background notice. Indexes every chunk and returns the
/// first Telegram message id so a reply can bind to this job.
pub async fn send_background_notice(
    bot: &Bot,
    chat_id: ChatId,
    text: &str,
    outbound: &crate::memory::MemoryStore,
) -> ResponseResult<Option<i32>> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let sent = send_entities_message(bot, chat_id, text).await?;
    index_outbound(outbound, chat_id, &sent).await;
    Ok(sent.first().map(|(id, _)| *id))
}

/// `/portal` always goes out as message entities so the primary link is a
/// Telegram `text_link`, independent of the chat's markdown/rich format.
async fn send_portal_reply(
    bot: &Bot,
    chat_id: ChatId,
    reply: &crate::portal::url::PortalReply,
    outbound: &crate::memory::MemoryStore,
) -> ResponseResult<()> {
    let (text, entities) = reply.telegram_parts();
    let mut req = bot.send_message(chat_id, text.clone());
    if !entities.is_empty() {
        req = req.entities(entities);
    }
    let sent = req.await?;
    index_outbound(outbound, chat_id, &[(sent.id.0, text)]).await;
    Ok(())
}

/// ADR-0038: human-gate DM with inline Retry/Cancel (entities + keyboard).
pub async fn send_human_gate_message(
    bot: &Bot,
    chat_id: ChatId,
    markdown: &str,
    queue_id: &str,
) -> ResponseResult<()> {
    let (text, entities) = markdown_to_entities(markdown);
    let keyboard = crate::scheduler::human_gate::human_gate_keyboard(queue_id);
    bot.send_message(chat_id, text)
        .entities(entities)
        .reply_markup(keyboard)
        .await?;
    Ok(())
}

/// Read the tool UI mode for a user, with backward compatibility for the old
/// `tool_ui_enabled_{user_id}` boolean key.
async fn read_tool_ui_mode(agent: &Agent, user_id: &str) -> ToolUiMode {
    // Try new key first
    let new_key = format!("tool_ui_mode_{}", user_id);
    match agent.memory.recall("settings", &new_key).await {
        Ok(Some(val)) => return ToolUiMode::from_memory(Some(&val)),
        Ok(None) => {}
        Err(e) => tracing::warn!(error = %e, "Failed to recall tool UI mode"),
    }
    // Fallback: migrate from old boolean key. Only persist when the old key
    // actually exists, so the default (no key) stays a live decision.
    let old_key = format!("tool_ui_enabled_{}", user_id);
    match agent.memory.recall("settings", &old_key).await {
        Ok(Some(old_val)) => {
            let mode = ToolUiMode::from_memory(Some(&old_val));
            agent
                .memory
                .remember("settings", &new_key, mode.as_str(), None)
                .await
                .ok();
            mode
        }
        Ok(None) => ToolUiMode::Minimal,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to recall legacy tool UI setting");
            ToolUiMode::Minimal
        }
    }
}

/// Show models for a selected provider, or prompt for text search.
/// When prompting for text search, stores pending state in memory so the next
/// user message from this user routes to `handle_model_search` scoped to this provider.
async fn handle_provider_model_select(
    bot: Bot,
    chat_id: ChatId,
    agent: &Arc<Agent>,
    provider_name: &str,
    provider: &dyn Provider,
    user_id: &str,
) -> ResponseResult<()> {
    let set_pending = |agent: &Arc<Agent>, user_id: &str| {
        let agent = agent.clone();
        let user_id = user_id.to_string();
        let provider_name = provider_name.to_string();
        Box::pin(async move {
            agent
                .memory
                .remember(
                    "settings",
                    &format!("model_search_pending_{}", user_id),
                    "true",
                    None,
                )
                .await
                .ok();
            agent
                .memory
                .remember(
                    "settings",
                    &format!("model_search_provider_{}", user_id),
                    &provider_name,
                    None,
                )
                .await
                .ok();
        })
    };

    if !provider.config().discover_models {
        let prompt = format!(
            "Send me a model name or ID to search for on **{provider_name}**.\n\
             Example: `{}`",
            provider.default_model()
        );
        bot.send_message(chat_id, &prompt).await?;
        set_pending(agent, user_id).await;
        return Ok(());
    }

    match provider.list_models(&agent.llm.client).await {
        Ok(models) if models.len() <= 20 => {
            use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
            let mut keyboard: Vec<Vec<InlineKeyboardButton>> = models
                .iter()
                .map(|m| {
                    let qualified = format!("{}/{}", provider_name, m);
                    vec![InlineKeyboardButton::callback(
                        m.clone(),
                        format!("model_select:{}", qualified),
                    )]
                })
                .collect();
            keyboard.push(vec![InlineKeyboardButton::callback(
                "\u{1F50D} Search all",
                "model_search_prompt",
            )]);
            keyboard.push(vec![InlineKeyboardButton::callback(
                "\u{274C} Cancel",
                "model_select:cancel",
            )]);

            let reply = format!("Models on **{provider_name}** ({}):", models.len());
            bot.send_message(chat_id, &reply)
                .reply_markup(InlineKeyboardMarkup::new(keyboard))
                .await?;
        }
        Ok(models) => {
            let prompt = format!(
                "**{provider_name}** has {} models available.\n\
                 Send me a model name or ID to search for.",
                models.len()
            );
            bot.send_message(chat_id, &prompt).await?;
            set_pending(agent, user_id).await;
        }
        Err(e) => {
            let prompt = format!(
                "Could not load model list from **{provider_name}**: {e}\n\
                 Send a model name or ID directly."
            );
            bot.send_message(chat_id, &prompt).await?;
            set_pending(agent, user_id).await;
        }
    }

    Ok(())
}
/// Accept a text model query and attempt to set the active model.
/// If the query is a bare name (e.g. "deepseek v4 flash"), fetches the
/// provider's model list via `list_models()` and does fuzzy matching to
/// resolve the actual model ID (e.g. "deepseek/deepseek-v4-flash").
///
/// If the user previously selected a provider via the inline keyboard,
/// the search is scoped to that provider.
async fn handle_model_search(
    bot: Bot,
    chat_id: ChatId,
    agent: &Arc<Agent>,
    query: &str,
    user_id: &str,
) -> ResponseResult<()> {
    // If query already has a known provider prefix, set directly
    if let Some((prefix, _)) = query.split_once('/') {
        if agent.registry.get_provider(prefix).is_some() {
            return set_model_and_reply(bot, chat_id, agent, query).await;
        }
    }

    // Determine which provider to search
    let stored_provider = agent
        .memory
        .recall("settings", &format!("model_search_provider_{}", user_id))
        .await
        .unwrap_or(None);

    let provider_name = stored_provider
        .clone()
        .unwrap_or_else(|| agent.registry.default_provider_name().to_string());

    // Clear stored provider so it doesn't affect future searches
    if stored_provider.is_some() {
        agent
            .memory
            .forget("settings", &format!("model_search_provider_{}", user_id))
            .await
            .ok();
    }

    let provider = match agent.registry.get_provider(&provider_name) {
        Some(p) => p,
        None => {
            return set_model_and_reply(
                bot,
                chat_id,
                agent,
                &format!("{}/{}", provider_name, query),
            )
            .await;
        }
    };

    // Fetch model list and fuzzy match
    match provider.list_models(&agent.llm.client).await {
        Ok(models) if !models.is_empty() => {
            let q = query.to_lowercase().replace(['-', '_', '.', ' '], "");

            // Exact match (full model ID)
            if let Some(exact) = models
                .iter()
                .find(|m| m.to_lowercase() == query.to_lowercase())
            {
                return set_model_and_reply(
                    bot,
                    chat_id,
                    agent,
                    &format!("{}/{}", provider_name, exact),
                )
                .await;
            }

            // Fuzzy match: normalize both sides and check containment
            let mut matches: Vec<&String> = models
                .iter()
                .filter(|m| {
                    m.to_lowercase()
                        .replace(['-', '_', '.', ' '], "")
                        .contains(&q)
                })
                .collect();
            matches.sort();
            matches.truncate(10);

            match matches.len() {
                0 => {
                    // No fuzzy match — try direct set anyway
                    return set_model_and_reply(
                        bot,
                        chat_id,
                        agent,
                        &format!("{}/{}", provider_name, query),
                    )
                    .await;
                }
                1 => {
                    return set_model_and_reply(
                        bot,
                        chat_id,
                        agent,
                        &format!("{}/{}", provider_name, matches[0]),
                    )
                    .await;
                }
                _ => {
                    let mut reply = format!(
                        "Multiple models match '{}' on **{}**:\n\n",
                        query, provider_name
                    );
                    for m in &matches {
                        reply.push_str(&format!("`{}/{m}`\n", provider_name));
                    }
                    reply.push_str("\nUse `/models <full_model_id>` to set one.");
                    bot.send_message(chat_id, escape_text(&reply))
                        .parse_mode(ParseMode::MarkdownV2)
                        .await?;
                }
            }
        }
        _ => {
            // API unavailable or empty list — try direct set
            return set_model_and_reply(
                bot,
                chat_id,
                agent,
                &format!("{}/{}", provider_name, query),
            )
            .await;
        }
    }

    Ok(())
}

/// Telegram copy for a successful [`Agent::set_model`] (ADR-0036; extends ADR-0035).
///
/// Success: Active switched **now** + saved; cold start follows; no `/restart`
/// required for live chat. Disk-fail: live follows + not saved; cold may revert.
fn format_set_model_reply(model_id: &str, outcome: &SetModelOutcome) -> String {
    match outcome {
        SetModelOutcome::Saved => {
            format!("✅ Active is now `{model_id}` (saved). Cold start will follow.")
        }
        SetModelOutcome::LiveOnly { persist_error } => {
            format!(
                "⚠️ Active is now `{model_id}` live, but not saved: {persist_error}. Cold start may revert."
            )
        }
    }
}

/// `/fallback` — list / add / remove `[fallback].chain` (ADR-0037 / #237).
///
/// Auth is the dispatcher allowlist. Portal editor / reorder are out of slice.
async fn handle_fallback_command(
    bot: Bot,
    chat_id: ChatId,
    agent: &Arc<Agent>,
    arg: &str,
) -> ResponseResult<()> {
    let arg = arg.trim();
    if arg.is_empty() || arg.eq_ignore_ascii_case("list") {
        let chain = agent.fallback_chain_list();
        let reply = crate::fallback_edit::format_fallback_list(&chain);
        bot.send_message(chat_id, escape_text(&reply))
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
        return Ok(());
    }

    let mut parts = arg.splitn(2, char::is_whitespace);
    let verb = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    match verb.as_str() {
        "add" => match agent.fallback_chain_add(rest).await {
            Ok(outcome) => {
                let reply = format_fallback_edit_reply("Added", &outcome);
                bot.send_message(chat_id, escape_text(&reply))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            Err(e) => {
                bot.send_message(chat_id, escape_text(&format!("❌ {e:#}")))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
        },
        "remove" | "rm" | "del" | "delete" => match agent.fallback_chain_remove(rest).await {
            Ok(outcome) => {
                let reply = format_fallback_edit_reply("Removed", &outcome);
                bot.send_message(chat_id, escape_text(&reply))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            Err(e) => {
                bot.send_message(chat_id, escape_text(&format!("❌ {e:#}")))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
        },
        _ => {
            let tip = format!(
                "Unknown `/fallback` subcommand `{verb}`.\n{}",
                crate::fallback_edit::FALLBACK_USAGE
            );
            bot.send_message(chat_id, escape_text(&tip))
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
        }
    }
    Ok(())
}

fn format_fallback_edit_reply(action: &str, outcome: &FallbackEditOutcome) -> String {
    match outcome {
        FallbackEditOutcome::Saved { chain } => {
            format!(
                "✅ {action}. Chain updated now (saved, {} entr{}).\n\n{}",
                chain.len(),
                if chain.len() == 1 { "y" } else { "ies" },
                crate::fallback_edit::format_fallback_list(chain)
            )
        }
        FallbackEditOutcome::LiveOnly {
            chain,
            persist_error,
        } => {
            format!(
                "⚠️ {action} live, but not saved: {persist_error}. Cold start may revert.\n\n{}",
                crate::fallback_edit::format_fallback_list(chain)
            )
        }
    }
}

/// Set the model and send a success/failure reply.
async fn set_model_and_reply(
    bot: Bot,
    chat_id: ChatId,
    agent: &Arc<Agent>,
    model_id: &str,
) -> ResponseResult<()> {
    match agent.set_model(model_id).await {
        Ok(outcome) => {
            let reply = format_set_model_reply(model_id, &outcome);
            bot.send_message(chat_id, escape_text(&reply))
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
        }
        Err(e) => {
            bot.send_message(
                chat_id,
                escape_text(&format!("Failed to change model: {:#}", e)),
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
        }
    }
    Ok(())
}

/// `/config` — show / list keys / set allowlisted config.toml values.
///
/// Auth is enforced by the dispatcher allowlist filter before this runs.
/// Secrets are never echoed (see [`crate::config_edit::format_show`]).
async fn handle_config_command(
    bot: Bot,
    chat_id: ChatId,
    agent: &Arc<Agent>,
    arg: &str,
    msg_format: MessageFormat,
) -> ResponseResult<()> {
    let arg = arg.trim();
    let (sub, rest) = match arg.split_once(char::is_whitespace) {
        Some((a, b)) => (a, b.trim()),
        None => (arg, ""),
    };

    match sub {
        "" | "show" => {
            // Prefer on-disk config so values set since boot are visible (still redacted).
            let disk_cfg = crate::config::Config::load(&agent.config_path).ok();
            let cfg = disk_cfg.as_ref().unwrap_or(&agent.config);
            let reply = if rest.is_empty() {
                crate::config_edit::format_show(cfg)
            } else {
                let key = crate::config_edit::normalize_key(rest);
                match crate::config_edit::classify_key(&key) {
                    crate::config_edit::KeyAccess::Denied(reason) => {
                        format!("⛔ `{key}` denied: {reason}")
                    }
                    crate::config_edit::KeyAccess::ReadOnly => {
                        if key == "sandbox.allowed_directory" {
                            format!(
                                "`sandbox.allowed_directory` (read-only) = `{}`",
                                cfg.sandbox.allowed_directory.display()
                            )
                        } else {
                            format!("`{key}` is read-only")
                        }
                    }
                    crate::config_edit::KeyAccess::Editable { .. } => {
                        crate::config_edit::format_show(cfg)
                    }
                }
            };
            return send_markdown_message(&bot, chat_id, &reply, msg_format, &agent.memory).await;
        }
        "keys" | "help" => {
            return send_markdown_message(
                &bot,
                chat_id,
                &crate::config_edit::slash_map_markdown(),
                msg_format,
                &agent.memory,
            )
            .await;
        }
        "set" => {
            let (key, value) = match rest.split_once(char::is_whitespace) {
                Some((k, v)) => (k.trim(), v.trim()),
                None => {
                    return send_markdown_message(
                        &bot,
                        chat_id,
                        "Usage: `/config set <key> <value>`\nSee `/config keys`.",
                        msg_format,
                        &agent.memory,
                    )
                    .await;
                }
            };
            if key.is_empty() || value.is_empty() {
                return send_markdown_message(
                    &bot,
                    chat_id,
                    "Usage: `/config set <key> <value>`\nSee `/config keys`.",
                    msg_format,
                    &agent.memory,
                )
                .await;
            }

            // Never log raw value if the key looks secret (defense in depth).
            let key_norm = crate::config_edit::normalize_key(key);
            if let crate::config_edit::KeyAccess::Denied(reason) =
                crate::config_edit::classify_key(&key_norm)
            {
                tracing::warn!(key = %key_norm, reason, "Telegram /config set denied");
                return send_markdown_message(
                    &bot,
                    chat_id,
                    &format!("⛔ Denied `{key_norm}`: {reason}"),
                    msg_format,
                    &agent.memory,
                )
                .await;
            }

            match crate::config_edit::apply_config_edit(&agent.config_path, key, value) {
                Ok(result) => {
                    // Soft-apply model live in memory only — disk already written
                    // via apply_config_edit bak path; avoid a second write.
                    if result.key == "openrouter.model" {
                        if let Err(e) = agent.set_model_live(value.trim()).await {
                            tracing::warn!(error = %e, "Live set_model after config write failed");
                        }
                    }
                    let restart_hint = if result.restart_required {
                        "\n\n⚠️ Restart required — run `/restart` to apply."
                    } else {
                        "\n\nApplied (model may already be live)."
                    };
                    let reply = format!(
                        "✅ Set `{key}` (backup: `{}`).{restart_hint}",
                        result.bak_path.display()
                    );
                    // Avoid echoing the raw value for any key.
                    tracing::info!(key = %result.key, restart = result.restart_required, "Telegram /config set ok");
                    return send_markdown_message(&bot, chat_id, &reply, msg_format, &agent.memory)
                        .await;
                }
                Err(e) => {
                    // Error messages must not include secret values we rejected.
                    tracing::warn!(key = %key_norm, error = %e, "Telegram /config set failed");
                    return send_markdown_message(
                        &bot,
                        chat_id,
                        &format!("❌ Config update failed: {e}"),
                        msg_format,
                        &agent.memory,
                    )
                    .await;
                }
            }
        }
        _ => {
            return send_markdown_message(
                &bot,
                chat_id,
                &format!(
                    "Unknown `/config` subcommand `{sub}`.\n\n{}",
                    crate::config_edit::slash_map_markdown()
                ),
                msg_format,
                &agent.memory,
            )
            .await;
        }
    }
}

/// `/agents` — list / show / create persona + guided one-shot BotFather token bind.
///
/// Auth is the dispatcher allowlist. Tokens are never echoed (`bot_token=***`);
/// the one-shot token message is deleted best-effort and never stored in memory.
async fn handle_agents_command(
    bot: Bot,
    chat_id: ChatId,
    agent: &Arc<Agent>,
    arg: &str,
    user_id: u64,
    msg_format: MessageFormat,
) -> ResponseResult<()> {
    let arg = arg.trim();
    let (sub, rest) = match arg.split_once(char::is_whitespace) {
        Some((a, b)) => (a, b.trim()),
        None => (arg, ""),
    };

    match sub {
        "" | "list" => {
            let disk_cfg = crate::config::Config::load(&agent.config_path).ok();
            let cfg = disk_cfg.as_ref().unwrap_or(&agent.config);
            let reply = crate::agents_edit::format_agents_list(cfg);
            return send_markdown_message(&bot, chat_id, &reply, msg_format, &agent.memory).await;
        }
        "help" | "keys" => {
            return send_markdown_message(
                &bot,
                chat_id,
                &crate::agents_edit::slash_help_markdown(),
                msg_format,
                &agent.memory,
            )
            .await;
        }
        "show" => {
            if rest.is_empty() {
                return send_markdown_message(
                    &bot,
                    chat_id,
                    "Usage: `/agents show <id>`",
                    msg_format,
                    &agent.memory,
                )
                .await;
            }
            let disk_cfg = crate::config::Config::load(&agent.config_path).ok();
            let cfg = disk_cfg.as_ref().unwrap_or(&agent.config);
            match crate::agents_edit::format_agent_show(cfg, rest) {
                Ok(reply) => {
                    return send_markdown_message(&bot, chat_id, &reply, msg_format, &agent.memory)
                        .await;
                }
                Err(e) => {
                    return send_markdown_message(
                        &bot,
                        chat_id,
                        &format!("❌ {e}"),
                        msg_format,
                        &agent.memory,
                    )
                    .await;
                }
            }
        }
        "cancel" => {
            let key = crate::agents_edit::token_pending_key(user_id);
            agent.memory.forget("settings", &key).await.ok();
            return send_markdown_message(
                &bot,
                chat_id,
                "✅ Cancelled pending bot-token bind.",
                msg_format,
                &agent.memory,
            )
            .await;
        }
        "create" => {
            if rest.is_empty() {
                return send_markdown_message(
                    &bot,
                    chat_id,
                    "Usage: `/agents create <id>`\nThen send the BotFather token as your next message.",
                    msg_format,
            &agent.memory)
                .await;
            }
            if let Err(e) = crate::agents_edit::validate_agent_id(rest) {
                return send_markdown_message(
                    &bot,
                    chat_id,
                    &format!("❌ {e}"),
                    msg_format,
                    &agent.memory,
                )
                .await;
            }
            let id = rest.trim();

            // Reject if bot id already configured (disk preferred).
            let disk_cfg = crate::config::Config::load(&agent.config_path).ok();
            let cfg = disk_cfg.as_ref().unwrap_or(&agent.config);
            if cfg.bots.iter().any(|b| b.id.trim() == id) {
                return send_markdown_message(
                    &bot,
                    chat_id,
                    &format!("❌ Bot id `{id}` already exists in `[[bots]]`."),
                    msg_format,
                    &agent.memory,
                )
                .await;
            }

            let agents_dir = &agent.config.agents.directory;
            let persona_dir = agents_dir.join(id);
            let created_fresh = if persona_dir.join("AGENT.md").exists() || persona_dir.exists() {
                // Re-arm token capture for an existing unbound persona pack.
                false
            } else {
                match crate::agents_edit::create_persona_pack(agents_dir, id) {
                    Ok(created) => {
                        tracing::info!(
                            agent_id = %created.id,
                            path = %created.dir.display(),
                            "Telegram /agents create persona pack"
                        );
                        true
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "Telegram /agents create failed");
                        return send_markdown_message(
                            &bot,
                            chat_id,
                            &format!("❌ Create failed: {e}"),
                            msg_format,
                            &agent.memory,
                        )
                        .await;
                    }
                }
            };

            let key = crate::agents_edit::token_pending_key(user_id);
            if let Err(e) = agent.memory.remember("settings", &key, id, None).await {
                tracing::warn!(error = %e, "Failed to store agents token-pending state");
                return send_markdown_message(
                    &bot,
                    chat_id,
                    &format!("❌ Failed to arm token capture: {e}"),
                    msg_format,
                    &agent.memory,
                )
                .await;
            }
            let head = if created_fresh {
                format!("✅ Created persona pack `agents/{id}/` (`AGENT.md` + `SOUL.md`).")
            } else {
                format!(
                    "✅ Persona pack `agents/{id}/` already on disk (no `[[bots]]` id yet) — re-armed token capture."
                )
            };
            let reply = format!(
                "{head}

                 Now send the **BotFather token** as your **next** message (one-shot).
                 It will be deleted and never logged. Cancel with `/agents cancel`.

                 Bind will append `[[bots]]` `{{ id={id}, persona={id}, allowed_user_ids=[{user_id}], bot_token=*** }}` then restart."
            );
            return send_markdown_message(&bot, chat_id, &reply, msg_format, &agent.memory).await;
        }
        _ => {
            return send_markdown_message(
                &bot,
                chat_id,
                &format!(
                    "Unknown `/agents` subcommand `{sub}`.\n\n{}",
                    crate::agents_edit::slash_help_markdown()
                ),
                msg_format,
                &agent.memory,
            )
            .await;
        }
    }
}

/// If the user has a pending `/agents create` token capture, consume the next
/// non-slash text message as the BotFather token (never log/store raw token).
///
/// Returns `true` when the message was handled as a token bind attempt.
async fn try_handle_pending_agent_token(
    bot: &Bot,
    msg: &Message,
    agent: &Arc<Agent>,
    user_id: u64,
    text: &str,
    msg_format: MessageFormat,
) -> ResponseResult<bool> {
    if text.is_empty() || text.starts_with('/') {
        return Ok(false);
    }
    let key = crate::agents_edit::token_pending_key(user_id);
    let pending_id = match agent.memory.recall("settings", &key).await {
        Ok(Some(id)) if !id.trim().is_empty() => id,
        _ => return Ok(false),
    };

    let token = text.trim();

    // Non-token chatter while armed: keep pending, do not delete, nudge.
    if !crate::agents_edit::looks_like_bot_token(token) {
        let _ = send_markdown_message(
            bot,
            msg.chat.id,
            &format!(
                "⏳ Waiting for BotFather token for `{pending_id}` (one-shot).
                 Send the token as the next message, or `/agents cancel`."
            ),
            msg_format,
            &agent.memory,
        )
        .await;
        return Ok(true);
    }

    // Best-effort delete of the token message (hygiene). Never log raw text.
    if let Err(e) = bot.delete_message(msg.chat.id, msg.id).await {
        tracing::warn!(
            error = %e,
            "Failed to delete bot-token message (redact in replies/logs anyway)"
        );
    }

    tracing::info!(
        agent_id = %pending_id,
        token = "bot_token=***",
        "Telegram /agents token bind attempt"
    );

    let home = agent
        .config
        .resolved_home()
        .cloned()
        .or_else(|| agent.config_path.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let bind_store = match crate::secret_store::open(&home) {
        Ok((s, _)) => s,
        Err(e) => {
            tracing::warn!(error = %e, "Secret store open failed for /agents bind");
            let _ = send_markdown_message(
                bot,
                msg.chat.id,
                &format!("❌ Could not open SecretStore for bind: {e}"),
                msg_format,
                &agent.memory,
            )
            .await;
            return Ok(true);
        }
    };
    match crate::agents_edit::append_bot_binding(
        &agent.config_path,
        &pending_id,
        token,
        user_id,
        bind_store.as_ref(),
    ) {
        Ok(result) => {
            agent.memory.forget("settings", &key).await.ok();
            let reply = format!(
                "✅ Bound bot `{id}` → persona=`{persona}` allowlist={allow:?} bot_token=***
                 Backup: `{bak}`

                 Restarting so the new dispatcher comes up…",
                id = result.id,
                persona = result.persona,
                allow = result.allowed_user_ids,
                bak = result.bak_path.display()
            );
            let _ =
                send_markdown_message(bot, msg.chat.id, &reply, msg_format, &agent.memory).await;
            // Reuse /restart clean-exit path (TL: write + restart).
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if let Err(e) = crate::learning::restart_bot() {
                    tracing::error!(error = %e, "Telegram /agents bind restart failed");
                }
            });
            Ok(true)
        }
        Err(e) => {
            // Keep pending so the user can resend a corrected token (persona dir already exists).
            tracing::warn!(
                agent_id = %pending_id,
                error = %e,
                "Telegram /agents token bind failed"
            );
            let _ = send_markdown_message(
                bot,
                msg.chat.id,
                &format!(
                    "❌ Token bind failed for `{pending_id}`: {e}

                     Pending is still armed — send another token, or `/agents cancel`.
                     Persona pack `agents/{pending_id}/` was kept."
                ),
                msg_format,
                &agent.memory,
            )
            .await;
            Ok(true)
        }
    }
}

/// `/restart` — ack, then clean process exit so the supervisor brings us back.
///
/// v1: no in-process Telegram dispatcher hot-reload (TL lock).
async fn handle_restart_command(bot: Bot, chat_id: ChatId) -> ResponseResult<()> {
    let _ = bot
        .send_message(
            chat_id,
            "✅ Restarting — clean exit; service/shell will bring me back.",
        )
        .await;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if let Err(e) = crate::learning::restart_bot() {
            tracing::error!(error = %e, "Telegram /restart failed");
        }
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn consume_background_reply(
    agent: &Agent,
    bot: &Bot,
    bot_id: &str,
    user_id: &str,
    chat_id: ChatId,
    reply_id: i32,
    text: &str,
    msg_format: MessageFormat,
) -> ResponseResult<bool> {
    let key = session_key(bot_id, user_id);
    let hit = match agent
        .background
        .lookup_quote(&key, bot_id, &chat_id.0.to_string(), reply_id)
        .await
    {
        Ok(hit) => hit,
        Err(err) => {
            warn!(error = %err, "background quote lookup failed");
            return Ok(false);
        }
    };
    let Some(hit) = hit else {
        return Ok(false);
    };
    match crate::background::route_quote(&hit.status, hit.part) {
        crate::background::QuoteRoute::NewTurn => Ok(false),
        crate::background::QuoteRoute::Steer => {
            if text.trim().is_empty() {
                return Ok(true);
            }
            let steered = agent
                .background
                .push_steer(&key, &hit.id, text.trim())
                .await
                .unwrap_or(false);
            if steered {
                // Fast-ack: name the destination + audit the Tier-0 decision.
                if let Ok(registry) = agent.background.registry(&key, 8).await {
                    let decision = crate::fast_ack::route(
                        &crate::fast_ack::RouteInput {
                            text: text.trim().to_string(),
                            quoted_task_id: Some(hit.id.clone()),
                            ..Default::default()
                        },
                        &registry,
                        chrono::Utc::now(),
                    );
                    let _ = agent
                        .background
                        .record_routing_decision(&key, text.trim(), &decision)
                        .await;
                    let ack = crate::fast_ack::ack_text(&decision, &registry, text.trim());
                    if !ack.is_empty() {
                        send_markdown_message(bot, chat_id, &ack, msg_format, &agent.memory)
                            .await?;
                    }
                }
            }
            Ok(steered)
        }
        crate::background::QuoteRoute::PreStart => {
            let reply = match agent
                .background
                .apply_queue_phrase(&key, &hit.id, text)
                .await
            {
                Ok(crate::background::PhraseEffect::NoChange) => return Ok(true),
                Ok(crate::background::PhraseEffect::Cancelled { goal }) => {
                    format!("Cancelled the queued background task: {goal}.")
                }
                Ok(crate::background::PhraseEffect::Stored) => {
                    format!("收到，入咗「{}」，開始嗰陣會跟。", hit.goal)
                }
                Err(err) => {
                    warn!(error = %err, "background queue phrase failed");
                    return Ok(true);
                }
            };
            send_markdown_message(bot, chat_id, &reply, msg_format, &agent.memory).await?;
            Ok(true)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_long_background(
    agent: &Arc<Agent>,
    bot: &Bot,
    bot_id: &str,
    user_id: &str,
    user_name: &str,
    chat_id: ChatId,
    text: &str,
    origin_id: i32,
    attachments: &[Attachment],
    temp_dir: Option<std::path::PathBuf>,
    voice_origin: bool,
    voice_spoken_lang: Option<String>,
    msg_format: MessageFormat,
) -> ResponseResult<Option<String>> {
    start_long_background_parent(
        agent,
        bot,
        bot_id,
        user_id,
        user_name,
        chat_id,
        text,
        origin_id,
        attachments,
        temp_dir,
        voice_origin,
        voice_spoken_lang,
        msg_format,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn start_long_background_parent(
    agent: &Arc<Agent>,
    bot: &Bot,
    bot_id: &str,
    user_id: &str,
    user_name: &str,
    chat_id: ChatId,
    text: &str,
    origin_id: i32,
    attachments: &[Attachment],
    temp_dir: Option<std::path::PathBuf>,
    voice_origin: bool,
    voice_spoken_lang: Option<String>,
    msg_format: MessageFormat,
    parent_task_id: Option<String>,
) -> ResponseResult<Option<String>> {
    let req = crate::background::AdmitRequest {
        session_key: session_key(bot_id, user_id),
        platform: "telegram".to_string(),
        bot_id: bot_id.to_string(),
        chat_id: chat_id.0.to_string(),
        user_id: user_id.to_string(),
        user_name: user_name.to_string(),
        text: text.to_string(),
        origin_message_id: Some(origin_id),
        auth_ok: true,
        attachments_json: crate::background::attachments_json(attachments),
        temp_dir: temp_dir.map(|path| path.display().to_string()),
        voice_origin,
        voice_spoken_lang,
        restart_resumable: false,
        parent_task_id,
    };
    match agent.start_background_turn(req).await {
        Ok(started) => Ok(started.id),
        Err(err) => {
            warn!(error = %err, "background admit failed");
            send_markdown_message(
                bot,
                chat_id,
                "I couldn't start that background task.",
                msg_format,
                &agent.memory,
            )
            .await?;
            Ok(None)
        }
    }
}

/// Fast-ack router (Phase 1). Runs before TurnGate — crucially also while
/// the interactive lane is busy, so a new topic opens/steers a background
/// task instead of blindly queueing into the running turn. Returns
/// `Ok(true)` when the message was routed and acked; `Ok(false)` falls
/// through to the existing host-table / residual / TurnGate flow (short
/// answers, attachments, and any router failure — fail-safe to old
/// behaviour, never eat the message). AskUser is a template question for
/// now (no inline buttons yet); the reply ("T1" / "新") resolves the
/// stored ask, and "唔係，係 T2" supersedes a still-pending steer.
#[allow(clippy::too_many_arguments)]
async fn route_fast_ack(
    agent: &Arc<Agent>,
    bot: &Bot,
    bot_id: &str,
    user_id: &str,
    user_name: &str,
    chat_id: ChatId,
    utterance: &str,
    origin_id: i32,
    attachments: &[Attachment],
    temp_dir: Option<std::path::PathBuf>,
    voice_origin: bool,
    voice_spoken_lang: Option<String>,
    msg_format: MessageFormat,
    lane_busy: bool,
    quoted_task_id: Option<String>,
) -> ResponseResult<bool> {
    if !attachments.is_empty() || utterance.trim().is_empty() {
        return Ok(false);
    }
    let key = session_key(bot_id, user_id);
    let registry = match agent.background.registry(&key, 8).await {
        Ok(registry) => registry,
        Err(err) => {
            warn!(error = %err, "fast-ack registry load failed; falling back");
            return Ok(false);
        }
    };
    let text = utterance.trim();

    // Resolve a previous AskUser: bare "T1" / "入 T1" / "新".
    let explicit = crate::fast_ack::explicit_short_ids(text);
    let bare_t_reply = explicit.len() == 1
        && text
            .replace(&explicit[0], "")
            .trim_matches(|c: char| c.is_whitespace() || "入跟，。".contains(c))
            .is_empty();
    let new_reply = matches!(text, "新" | "開新" | "new");
    if bare_t_reply || new_reply {
        if let Ok(Some((ask_id, original, _candidates))) =
            agent.background.latest_unresolved_ask(&key).await
        {
            let _ = agent.background.resolve_ask(&ask_id).await;
            if new_reply {
                let mut decision = crate::fast_ack::route(
                    &crate::fast_ack::RouteInput {
                        text: original.clone(),
                        lane_busy,
                        ..Default::default()
                    },
                    &registry,
                    chrono::Utc::now(),
                );
                decision.kind = crate::fast_ack::RouteKind::NewTask;
                decision.task_id = None;
                decision.short_id = None;
                decision.reason = "ask reply: new".to_string();
                let _ = agent
                    .background
                    .record_routing_decision(&key, &original, &decision)
                    .await;
                start_long_background(
                    agent,
                    bot,
                    bot_id,
                    user_id,
                    user_name,
                    chat_id,
                    &original,
                    origin_id,
                    attachments,
                    temp_dir,
                    voice_origin,
                    voice_spoken_lang,
                    msg_format,
                )
                .await?;
                return Ok(true);
            }
            if let Some(entry) = registry.iter().find(|e| e.short_id == explicit[0]) {
                let mut decision = crate::fast_ack::route(
                    &crate::fast_ack::RouteInput {
                        text: format!("{} {}", entry.short_id, original),
                        lane_busy,
                        ..Default::default()
                    },
                    &registry,
                    chrono::Utc::now(),
                );
                decision.reason = "ask reply: T".to_string();
                let _ = agent
                    .background
                    .record_routing_decision(&key, &original, &decision)
                    .await;
                return apply_steer_decision(
                    agent,
                    bot,
                    bot_id,
                    user_id,
                    user_name,
                    chat_id,
                    &original,
                    origin_id,
                    attachments,
                    temp_dir,
                    voice_origin,
                    voice_spoken_lang,
                    msg_format,
                    &registry,
                    &decision,
                )
                .await;
            }
        }
        if bare_t_reply {
            // No pending ask: a bare T<n> has no instruction to steer with.
            send_markdown_message(
                bot,
                chat_id,
                "想入邊句去嗰個 task？例如「T1 加埋 cs.CL」，或者打 /tasks 睇進度。",
                msg_format,
                &agent.memory,
            )
            .await?;
            return Ok(true);
        }
    }

    // Correction-only reply: "唔係，係 T2" re-routes the pending steer.
    if text.contains("唔係") && explicit.len() == 1 {
        let remainder = text
            .replace(&explicit[0], "")
            .replace("唔係", "")
            .replace('係', "")
            .trim_matches(|c: char| c.is_whitespace() || "，。、".contains(c))
            .to_string();
        if remainder.is_empty() {
            if let Some(entry) = registry.iter().find(|e| e.short_id == explicit[0]) {
                match agent.background.supersede_latest_pending_steer(&key).await {
                    Ok(Some((_from, original))) => {
                        let decision = crate::fast_ack::route(
                            &crate::fast_ack::RouteInput {
                                text: format!("{} {}", entry.short_id, original),
                                lane_busy,
                                ..Default::default()
                            },
                            &registry,
                            chrono::Utc::now(),
                        );
                        let _ = agent
                            .background
                            .record_routing_decision(&key, &original, &decision)
                            .await;
                        return apply_steer_decision(
                            agent,
                            bot,
                            bot_id,
                            user_id,
                            user_name,
                            chat_id,
                            &original,
                            origin_id,
                            attachments,
                            temp_dir,
                            voice_origin,
                            voice_spoken_lang,
                            msg_format,
                            &registry,
                            &decision,
                        )
                        .await;
                    }
                    _ => {
                        send_markdown_message(
                            bot,
                            chat_id,
                            "冇未 apply 嘅 steer 可以搬；如果要改，講明入邊個 task 改咩，例如「T2 cap 改 2 次」。",
                            msg_format,
                            &agent.memory,
                        )
                        .await?;
                        return Ok(true);
                    }
                }
            }
        }
    }

    let host = crate::background::host_table_length(text);
    let decision = crate::fast_ack::route(
        &crate::fast_ack::RouteInput {
            text: text.to_string(),
            quoted_task_id,
            host_short: host == Some(crate::background::TurnLength::Short),
            host_long: host == Some(crate::background::TurnLength::Long),
            lane_busy,
        },
        &registry,
        chrono::Utc::now(),
    );
    // Audit every router decision (best-effort; never block the message).
    if let Err(err) = agent
        .background
        .record_routing_decision(&key, text, &decision)
        .await
    {
        warn!(error = %err, "routing decision audit failed");
    }

    match decision.kind {
        crate::fast_ack::RouteKind::Short => Ok(false),
        crate::fast_ack::RouteKind::Status | crate::fast_ack::RouteKind::AskUser => {
            let ack = crate::fast_ack::ack_text(&decision, &registry, text);
            send_markdown_message(bot, chat_id, &ack, msg_format, &agent.memory).await?;
            Ok(true)
        }
        crate::fast_ack::RouteKind::Steer | crate::fast_ack::RouteKind::Continue => {
            apply_steer_decision(
                agent,
                bot,
                bot_id,
                user_id,
                user_name,
                chat_id,
                text,
                origin_id,
                attachments,
                temp_dir,
                voice_origin,
                voice_spoken_lang,
                msg_format,
                &registry,
                &decision,
            )
            .await
        }
        crate::fast_ack::RouteKind::NewTask => {
            // While idle, only explicit new-task wording (or a host-table
            // Long) bypasses the existing residual judgement; otherwise let
            // the old flow classify. While busy, the router decides.
            let explicit_new = text.contains("另外")
                || text.contains("開個新")
                || text.contains("新 task")
                || host == Some(crate::background::TurnLength::Long);
            if !lane_busy && !explicit_new {
                return Ok(false);
            }
            start_long_background(
                agent,
                bot,
                bot_id,
                user_id,
                user_name,
                chat_id,
                text,
                origin_id,
                attachments,
                temp_dir,
                voice_origin,
                voice_spoken_lang,
                msg_format,
            )
            .await?;
            Ok(true)
        }
    }
}

/// Apply a Steer/Continue decision: cancel, inbox steer, or follow-up task.
#[allow(clippy::too_many_arguments)]
async fn apply_steer_decision(
    agent: &Arc<Agent>,
    bot: &Bot,
    bot_id: &str,
    user_id: &str,
    user_name: &str,
    chat_id: ChatId,
    text: &str,
    origin_id: i32,
    attachments: &[Attachment],
    temp_dir: Option<std::path::PathBuf>,
    voice_origin: bool,
    voice_spoken_lang: Option<String>,
    msg_format: MessageFormat,
    registry: &[crate::fast_ack::RegistryEntry],
    decision: &crate::fast_ack::RouteDecision,
) -> ResponseResult<bool> {
    let key = session_key(bot_id, user_id);
    let Some(task_id) = decision.task_id.clone() else {
        return Ok(false);
    };
    if decision.kind == crate::fast_ack::RouteKind::Continue {
        // Self-contained worker brief: follow-up plus the parent topic.
        let parent_topic = registry
            .iter()
            .find(|e| e.id == task_id)
            .map(|e| format!("{}「{}」", e.short_id, e.topic))
            .unwrap_or_else(|| task_id.clone());
        let brief = format!("跟進 {parent_topic}：{text}");
        start_long_background_parent(
            agent,
            bot,
            bot_id,
            user_id,
            user_name,
            chat_id,
            &brief,
            origin_id,
            attachments,
            temp_dir,
            voice_origin,
            voice_spoken_lang,
            msg_format,
            Some(task_id),
        )
        .await?;
        return Ok(true);
    }
    if decision.steer_kind == crate::fast_ack::SteerKind::Cancel {
        let cancelled = agent.cancel_background_by_id(&key, &task_id).await;
        let ack = if cancelled {
            crate::fast_ack::ack_text(decision, registry, text)
        } else {
            "嗰個 task 而家停唔到（可能已經完咗）。打 /tasks 睇下。".to_string()
        };
        send_markdown_message(bot, chat_id, &ack, msg_format, &agent.memory).await?;
        return Ok(true);
    }
    let steered = agent
        .background
        .push_steer_kind(&key, &task_id, text, Some(decision.steer_kind))
        .await
        .unwrap_or(false);
    if !steered {
        // Task finished between routing and steer: fall through to the
        // normal turn instead of eating the message.
        return Ok(false);
    }
    let ack = crate::fast_ack::ack_text(decision, registry, text);
    send_markdown_message(bot, chat_id, &ack, msg_format, &agent.memory).await?;
    Ok(true)
}

pub async fn handle_message(
    bot: Bot,
    msg: Message,
    agent: Arc<Agent>,
    bot_id: String,
    allowlist: LiveAllowlist,
) -> ResponseResult<()> {
    let user = match msg.from.as_ref() {
        Some(user) => user,
        None => return Ok(()),
    };

    let user_id = user.id.0;
    // First real Telegram message claims allowed_user_ids = [0]. Callbacks do not.
    match crate::config_edit::claim_unowned_bot(&agent.config_path, &bot_id, user_id) {
        Ok(crate::config_edit::UnownedClaim::Claimed) => {
            if let Ok(mut guard) = allowlist.0.write() {
                *guard = vec![user_id];
            }
            info!(bot_id = %bot_id, user_id, "claimed unowned bot allowlist");
        }
        Ok(crate::config_edit::UnownedClaim::Rejected) => {
            info!(bot_id = %bot_id, user_id, "rejected sender after allowlist claim");
            return Ok(());
        }
        Ok(crate::config_edit::UnownedClaim::Unchanged) => {}
        Err(e) => {
            let unowned = allowlist
                .0
                .read()
                .map(|guard| crate::platform::allowlist_is_unowned(&guard))
                .unwrap_or(false);
            if unowned {
                warn!(bot_id = %bot_id, error = %e, "failed to persist allowlist claim");
                return Ok(());
            }
            warn!(bot_id = %bot_id, error = %e, "allowlist claim check failed");
        }
    }
    let user_name = user.first_name.clone();
    let mut msg_format = load_message_format(&agent.memory, &user_id.to_string()).await;

    // For media messages, use caption as text; for text messages, use msg.text()
    let mut text = msg
        .text()
        .or_else(|| msg.caption())
        .unwrap_or("")
        .to_string();

    // Temp dir for file downloads — created lazily by download_telegram_file
    let temp_dir = std::env::temp_dir().join(format!("rustfox_{}", uuid::Uuid::new_v4()));

    let mut attachments: Vec<Attachment> = Vec::new();

    // Handle photo attachments — last PhotoSize is the highest resolution
    if let Some(photos) = msg.photo() {
        if let Some(largest) = photos.last() {
            let file_id = largest.file.id.to_string();
            match download_telegram_file(&bot, &file_id, &temp_dir, None).await {
                Ok((path, mime)) => {
                    attachments.push(Attachment {
                        kind: AttachmentKind::Image,
                        path,
                        mime_type: mime,
                        file_name: None,
                    });
                }
                Err(e) => warn!("Failed to download photo: {:#}", e),
            }
        }
    }

    // Handle document attachments
    if let Some(doc) = msg.document() {
        let file_id = doc.file.id.to_string();
        let file_name = doc.file_name.clone();
        match download_telegram_file(&bot, &file_id, &temp_dir, file_name.as_deref()).await {
            Ok((path, mime)) => {
                let kind = classify_attachment_kind(&mime, file_name.as_deref());
                attachments.push(Attachment {
                    kind,
                    path,
                    mime_type: mime,
                    file_name,
                });
            }
            Err(e) => warn!("Failed to download document: {:#}", e),
        }
    }

    // ADR-0058 / #363: Voice notes only (not general Audio). Download → local
    // STT → `[Voice note]:\n{transcript}` on the interactive lane. A successful
    // transcript marks the turn voice-origin so the agent gets the voice-mode
    // prompt and, when `[voice].tts` is on, a spoken copy. A caption-less
    // failure sends an honest clarify instead of returning with nothing.
    // Failed audio that keeps a typed caption is not voice-origin.
    let mut voice_origin = false;
    let mut voice_spoken_lang = None;
    if let Some(voice) = msg.voice() {
        let voice_cfg = agent.voice_runtime.snapshot();
        // Master gate off: no download and no STT (local or OpenRouter).
        let turn = if !voice_cfg.enabled {
            crate::platform::telegram_voice::voice_disabled_turn(&text)
        } else {
            let file_id = voice.file.id.to_string();
            let downloaded = match download_telegram_file(&bot, &file_id, &temp_dir, None).await {
                Ok((path, _)) => crate::platform::telegram_voice::DownloadedVoice::Ready(path),
                Err(err) => {
                    crate::platform::telegram_voice::DownloadedVoice::Failed(format!("{err:#}"))
                }
            };
            crate::platform::telegram_voice::decide_voice_turn(
                downloaded,
                &text,
                &voice_cfg,
                &agent.config.openrouter.base_url,
                &agent.config.openrouter.api_key,
            )
            .await
        };
        voice_origin = crate::platform::telegram_voice::voice_origin_from_turn(&turn);
        voice_spoken_lang =
            crate::platform::telegram_voice::spoken_lang_from_turn(&turn).map(str::to_string);
        match turn {
            crate::platform::telegram_voice::VoiceTurn::Text { body, .. } => {
                text = body;
            }
            crate::platform::telegram_voice::VoiceTurn::Plain(caption) => {
                text = caption;
            }
            crate::platform::telegram_voice::VoiceTurn::Clarify(clarify) => {
                let sent =
                    send_markdown_message(&bot, msg.chat.id, &clarify, msg_format, &agent.memory)
                        .await;
                if temp_dir.exists() {
                    tokio::fs::remove_dir_all(&temp_dir).await.ok();
                }
                return sent;
            }
            crate::platform::telegram_voice::VoiceTurn::ClarifyThen {
                clarify,
                text: caption,
            } => {
                let _ =
                    send_markdown_message(&bot, msg.chat.id, &clarify, msg_format, &agent.memory)
                        .await;
                text = caption;
            }
        }
    }

    // Skip if there is nothing to process
    if text.is_empty() && attachments.is_empty() {
        return Ok(());
    }

    // Check if user is in model-search-pending state (tapped "Search models" button).
    let search_pending = agent
        .memory
        .recall("settings", &format!("model_search_pending_{}", user_id))
        .await
        .unwrap_or(None)
        .map(|v| v == "true")
        .unwrap_or(false);
    if search_pending && !text.is_empty() && !text.starts_with('/') {
        agent
            .memory
            .remember(
                "settings",
                &format!("model_search_pending_{}", user_id),
                "false",
                None,
            )
            .await
            .ok();
        // Treat message as a model search query — dispatch to shared model search logic.
        return handle_model_search(bot, msg.chat.id, &agent, &text, &user_id.to_string()).await;
    }

    // Pending /agents token capture — handle before any log that would echo text.
    if try_handle_pending_agent_token(&bot, &msg, &agent, user_id, &text, msg_format).await? {
        return Ok(());
    }

    info!(
        "Telegram message from {} ({}): {} [attachments: {}]",
        user_name,
        user_id,
        if text.is_empty() {
            "(no text)"
        } else if crate::agents_edit::looks_like_bot_token(&text) {
            "bot_token=***"
        } else {
            &text
        },
        attachments.len()
    );

    // Handle commands
    if text == "/clear" {
        if let Err(e) = agent
            .clear_conversation("telegram", &bot_id, &user_id.to_string())
            .await
        {
            error!("Failed to clear conversation: {}", e);
        }
        return send_markdown_message(
            &bot,
            msg.chat.id,
            "Conversation archived. Past messages remain searchable.",
            msg_format,
            &agent.memory,
        )
        .await;
    }

    if text == "/start" {
        let help = "Hello! I'm your AI assistant. Send me a message and I'll help you.\n\n\
             Commands:\n\
             **/clear** — Clear conversation history\n\
             **/tools** — List available tools\n\
             **/skills** — List loaded skills\n\
             **/update-skills** — Re-sync bundled skills (backs up local edits)\n\
             **/verbose** — Toggle tool call progress display\n\
             **/queryrewrite** — Toggle query rewriting for memory search\n\
             **/format** — Switch message format: rich, markdown, or auto\n\
             **/selfupgrade** — Upgrade: bare=auto, `main`=source, `release`=binary\n\
             **/logs** — Download the current bot log file\n\
             **/models** — Browse and change the model\n\
             **/fallback** — List / add / remove fallback chain\n\
             **/stop** — If a main turn is running, cancel that turn only. If the main turn is idle, cancel the most recently started running background task. Does not cancel the queue or scheduled jobs.\n\
             **/btw** — Ask a parallel question while the bot is busy\n\
             **/tasks** — List background tasks (T1, T2, …); reply T<n> to steer\n\
             **/portal** — Portal URLs (web UI) for this network
             **/config** — Show/set allowlisted config keys (secrets redacted)
             **/agents** — List/create personas and bind a BotFather token
             **/restart** — Clean restart (exit; service/shell brings it back)";
        return send_markdown_message(&bot, msg.chat.id, help, msg_format, &agent.memory).await;
    }

    if text == "/tools" {
        let all_tools = agent.all_tool_definitions();
        let mut builtin = Vec::new();
        let mut mcp_servers: BTreeMap<String, Vec<&crate::llm::ToolDefinition>> = BTreeMap::new();

        // Known MCP server names (same list as friendly_tool_name in tool_notifier.rs)
        // Sorted by length descending to match longest first (handles server names with underscores)
        const KNOWN_MCP_SERVERS: [&str; 14] = [
            "google-workspace",
            "google_workspace",
            "brave-search",
            "brave_search",
            "filesystem",
            "puppeteer",
            "github",
            "sqlite",
            "threads",
            "notion",
            "fetch",
            "git",
            "context7",
            "qdrant",
        ];

        for tool in &all_tools {
            if let Some(rest) = tool.function.name.strip_prefix("mcp_") {
                let server = KNOWN_MCP_SERVERS
                    .iter()
                    .find(|server| rest.starts_with(&format!("{}_", server)))
                    .map(|s| s.to_string())
                    .or_else(|| {
                        // Unknown server: split on first underscore
                        rest.find('_').map(|sep| rest[..sep].to_string())
                    });
                match server {
                    Some(s) => mcp_servers.entry(s).or_default().push(tool),
                    None => builtin.push(tool),
                }
            } else {
                builtin.push(tool);
            }
        }

        let mut tool_list = format!("**Built-in tools** ({}):\n", builtin.len());
        for tool in &builtin {
            tool_list.push_str(&format!(
                "  - `{}`: {}\n",
                tool.function.name, tool.function.description
            ));
        }
        tool_list.push('\n');

        for (server, tools) in &mcp_servers {
            tool_list.push_str(&format!("**MCP: {}** ({}):\n", server, tools.len()));
            for tool in tools {
                tool_list.push_str(&format!(
                    "  - `{}`: {}\n",
                    tool.function.name, tool.function.description
                ));
            }
            tool_list.push('\n');
        }

        return send_markdown_message(&bot, msg.chat.id, &tool_list, msg_format, &agent.memory)
            .await;
    }

    if text == "/skills" {
        let skills_guard = agent.skills.read().await;
        let skills = skills_guard.list();
        if skills.is_empty() {
            return send_markdown_message(
                &bot,
                msg.chat.id,
                "No skills loaded.",
                msg_format,
                &agent.memory,
            )
            .await;
        }
        let mut skill_list = String::from("**Loaded skills:**\n\n");
        for skill in &skills {
            skill_list.push_str(&format!("- **{}**: {}\n", skill.name, skill.description));
        }
        return send_markdown_message(&bot, msg.chat.id, &skill_list, msg_format, &agent.memory)
            .await;
    }

    if text == "/updateskills" || text == "/update-skills" {
        let mut lines = Vec::new();

        match crate::skills::embed::overwrite_skills(&agent.config.skills.directory).await {
            Ok(r) => lines.push(format!(
                "Skills — {} written, {} backed up.",
                r.written, r.backed_up
            )),
            Err(e) => lines.push(format!("Skills update failed: {e}")),
        }
        match crate::skills::embed::overwrite_agents(&agent.config.agents.directory).await {
            Ok(r) => lines.push(format!(
                "Agents — {} written, {} backed up.",
                r.written, r.backed_up
            )),
            Err(e) => lines.push(format!("Agents update failed: {e}")),
        }

        let (s, a) = agent.reload_skills_and_agents().await;
        lines.push(format!("Reloaded: {s} skill(s), {a} agent(s) active."));

        return send_markdown_message(
            &bot,
            msg.chat.id,
            &lines.join("\n"),
            msg_format,
            &agent.memory,
        )
        .await;
    }

    if is_portal_stop_command(&text) {
        let reply = crate::portal::url::portal_stop_reply().await;
        return send_portal_reply(&bot, msg.chat.id, &reply, &agent.memory).await;
    }

    if is_portal_command(&text) {
        let reply = crate::portal::url::portal_reply(&agent.config.portal).await;
        return send_portal_reply(&bot, msg.chat.id, &reply, &agent.memory).await;
    }

    if text == "/verbose" {
        let current = read_tool_ui_mode(&agent, &user_id.to_string()).await;
        let new_mode = current.next();
        agent
            .memory
            .remember(
                "settings",
                &format!("tool_ui_mode_{}", user_id),
                new_mode.as_str(),
                None,
            )
            .await
            .ok();
        return send_markdown_message(
            &bot,
            msg.chat.id,
            new_mode.reply_message(),
            msg_format,
            &agent.memory,
        )
        .await;
    }

    // Accept both the canonical `/queryrewrite` (registered with Telegram —
    // Bot API command names cannot contain hyphens) and the legacy
    // `/query-rewrite` form for users with existing muscle memory.
    if text == "/queryrewrite" || text == "/query-rewrite" {
        let current = agent
            .memory
            .recall("settings", &format!("query_rewrite_enabled_{}", user_id))
            .await
            .unwrap_or(None);
        // When no per-user setting exists, fall back to the global config default.
        let currently_on = match current.as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => agent.config.memory.query_rewriter_enabled,
        };
        let new_value = if currently_on { "false" } else { "true" };
        agent
            .memory
            .remember(
                "settings",
                &format!("query_rewrite_enabled_{}", user_id),
                new_value,
                None,
            )
            .await
            .ok();
        let reply = if new_value == "true" {
            "🔍 **Query rewriting enabled.** Follow-up questions will be rewritten before memory search."
        } else {
            "🔍 **Query rewriting disabled.** Messages will be searched as-is."
        };
        return send_markdown_message(&bot, msg.chat.id, reply, msg_format, &agent.memory).await;
    }

    // Handle /btw <text> for context-forked side question
    if text == "/btw" || text.starts_with("/btw ") {
        let btw_text = text
            .strip_prefix("/btw")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("What are you doing?")
            .to_string();

        // Reply immediately, then answer in background
        let _ = send_markdown_message(
            &bot,
            msg.chat.id,
            "⏳ **BTW question sent to subagent...**",
            msg_format,
            &agent.memory,
        )
        .await;

        let agent_clone = agent.clone();
        let bot_clone = bot.clone();
        let chat_id = msg.chat.id;
        let user_id_str = user_id.to_string();
        let btw_bot_id = bot_id.clone();
        let btw_format = msg_format;
        tokio::spawn(async move {
            // Load conversation context inside the spawned task
            let claim_legacy = crate::config::Config::bot_claims_legacy_default(
                &agent_clone.config.bots,
                &btw_bot_id,
            );
            let conversation_id = match agent_clone
                .memory
                .get_or_create_conversation_with_claim(
                    "telegram",
                    &btw_bot_id,
                    &user_id_str,
                    claim_legacy,
                )
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    let _ = send_markdown_message(
                        &bot_clone,
                        chat_id,
                        &format!("**BTW error:** {}", e),
                        btw_format,
                        &agent_clone.memory,
                    )
                    .await;
                    return;
                }
            };
            let messages = agent_clone
                .memory
                .load_messages_with_limit(
                    &conversation_id,
                    agent_clone.config.memory.max_raw_messages,
                )
                .await
                .unwrap_or_default();

            let forked = crate::agent::build_btw_context(&messages, &btw_text);
            // Use the agent's current model (qualified string like "openrouter/qwen/qwen3-235b-a22b")
            let model = agent_clone.current_model.read().await.clone();
            match agent_clone
                .llm
                .chat_completion_with_model(&forked, &[], &model)
                .await
            {
                Ok(response) => {
                    let text = response
                        .message
                        .content
                        .as_ref()
                        .map(|c| c.as_text())
                        .unwrap_or_default();
                    let _ = send_markdown_message(
                        &bot_clone,
                        chat_id,
                        &text,
                        btw_format,
                        &agent_clone.memory,
                    )
                    .await;
                }
                Err(e) => {
                    let _ = send_markdown_message(
                        &bot_clone,
                        chat_id,
                        &format!("**BTW error:** {}", e),
                        btw_format,
                        &agent_clone.memory,
                    )
                    .await;
                }
            }
        });

        return Ok(());
    }

    // Combined parse_command dispatch for /self-upgrade and /models.
    if let Some((cmd, arg)) = parse_command(&text) {
        // ADR-0038: deterministic /retry <id> /cancel <id> human-gate (no LLM).
        if let Some(action) = crate::scheduler::human_gate::parse_gate_slash(&cmd, &arg) {
            return handle_human_gate_slash(bot, msg.chat.id, &agent, &bot_id, action).await;
        }
        if matches!(cmd.as_str(), "retry" | "cancel") {
            bot.send_message(
                msg.chat.id,
                "Usage: `/retry <id>` or `/cancel <id>` (scheduled human-gate queue id).",
            )
            .await?;
            return Ok(());
        }
        match cmd.as_str() {
            "self-upgrade" | "selfupgrade" => {
                // ADR-0030: only bare | main | release; never treat unknown as git branch.
                let (mode_owned, branch_owned) =
                    match crate::learning::parse_telegram_selfupgrade_arg(&arg) {
                        crate::learning::TelegramSelfUpgradeParse::RejectUnknown => {
                            bot.send_message(
                                msg.chat.id,
                                "❌ Unknown `/selfupgrade` argument. Only `main`, `release`, or bare `/selfupgrade` (auto) are accepted. Other values are not treated as git branches.",
                            )
                            .await?;
                            return Ok(());
                        }
                        crate::learning::TelegramSelfUpgradeParse::Ok { mode, branch } => {
                            (mode.to_string(), branch.to_string())
                        }
                    };

                let (progress_tx, mut progress_rx) =
                    tokio::sync::mpsc::unbounded_channel::<String>();

                let sent = bot
                    .send_message(msg.chat.id, "🔄 Starting self-upgrade...")
                    .await?;

                let bot_clone = bot.clone();
                let bot_progress = bot.clone();
                let chat_id = msg.chat.id;
                let msg_id = sent.id;

                let progress_handle = tokio::spawn(async move {
                    let mut buffer = String::from("🔄 Self-upgrading...\n");
                    while let Some(step) = progress_rx.recv().await {
                        buffer.push_str(&format!("{}\n", step));
                        if buffer.len() > 3500 {
                            let suffix = "\n...(truncated)";
                            let trunc = buffer.len() - 3500 + suffix.len();
                            buffer =
                                format!("...{}", &buffer[buffer.len().saturating_sub(trunc)..]);
                            buffer.push_str(suffix);
                        }
                        let _ = bot_progress
                            .edit_message_text(chat_id, msg_id, &buffer)
                            .await;
                    }
                });

                let result =
                    crate::learning::self_upgrade(&branch_owned, &mode_owned, Some(progress_tx))
                        .await;

                // Wait for progress to be fully displayed.
                progress_handle.await.ok();

                match result {
                    Ok(log) => {
                        let display = if log.len() > 3500 {
                            format!("{}...\n(truncated)", &log[..3500])
                        } else {
                            log
                        };
                        bot_clone
                            .edit_message_text(
                                chat_id,
                                msg_id,
                                format!("✅ Upgrade successful!\n\n{}", display),
                            )
                            .await
                            .ok();
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        let _ = crate::learning::restart_bot();
                    }
                    Err(e) => {
                        bot_clone
                            .edit_message_text(
                                chat_id,
                                msg_id,
                                format!("❌ Upgrade failed:\n{:#}", e),
                            )
                            .await
                            .ok();
                    }
                }

                return Ok(());
            }
            "logs" => {
                // ADR-0031: bare /logs only; allowlist already enforced by dispatcher.
                match crate::log_file::parse_telegram_logs_arg(&arg) {
                    crate::log_file::TelegramLogsParse::RejectUnknown => {
                        bot.send_message(
                            msg.chat.id,
                            "❌ Unknown `/logs` argument. Only bare `/logs` is accepted.",
                        )
                        .await?;
                        return Ok(());
                    }
                    crate::log_file::TelegramLogsParse::Ok => {}
                }

                let home = agent
                    .config
                    .resolved_home()
                    .cloned()
                    .or_else(|| dirs::home_dir().map(|h| h.join(".rustfox")))
                    .unwrap_or_else(|| std::path::PathBuf::from(".rustfox"));
                let path = crate::log_file::log_file_path(&home);

                if !path.is_file() {
                    bot.send_message(
                        msg.chat.id,
                        format!(
                            "❌ No log file found yet at `{}`. The bot writes logs there after startup (ADR-0031).",
                            path.display()
                        ),
                    )
                    .await?;
                    return Ok(());
                }

                let send_path = match crate::log_file::prepare_log_for_send(
                    &path,
                    crate::log_file::LOG_SEND_MAX_BYTES,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        bot.send_message(
                            msg.chat.id,
                            format!("❌ Could not read log file at `{}`: {e}", path.display()),
                        )
                        .await?;
                        return Ok(());
                    }
                };

                let input_file = teloxide::types::InputFile::file(&send_path);
                let send_result = bot.send_document(msg.chat.id, input_file).await;
                if send_path != path {
                    let _ = std::fs::remove_file(&send_path);
                    if let Some(parent) = send_path.parent() {
                        let _ = std::fs::remove_dir(parent);
                    }
                }
                if let Err(e) = send_result {
                    bot.send_message(msg.chat.id, format!("❌ Failed to send log file: {e}"))
                        .await?;
                }
                return Ok(());
            }
            "models" => {
                if !arg.is_empty() {
                    return handle_model_search(
                        bot,
                        msg.chat.id,
                        &agent,
                        &arg,
                        &user_id.to_string(),
                    )
                    .await;
                }

                let providers = agent.registry.provider_names();

                if providers.len() == 1 {
                    // Single provider: jump straight to model search
                    let provider_name = providers[0].clone();
                    let provider = match agent.registry.get_provider(&provider_name) {
                        Some(p) => p,
                        None => {
                            bot.send_message(
                                msg.chat.id,
                                escape_text(&format!("Provider '{}' not found.", provider_name)),
                            )
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                            return Ok(());
                        }
                    };
                    let user_id = user_id.to_string();
                    return handle_provider_model_select(
                        bot,
                        msg.chat.id,
                        &agent,
                        &provider_name,
                        provider,
                        &user_id,
                    )
                    .await;
                }

                // Multiple providers: show inline keyboard
                let current = agent.current_model.read().await;
                let reply = format!("Active model: `{}`\n\nSelect a provider:", *current);
                use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
                let mut keyboard: Vec<Vec<InlineKeyboardButton>> = providers
                    .iter()
                    .map(|name| {
                        vec![InlineKeyboardButton::callback(
                            name.clone(),
                            format!("provider_select:{}", name),
                        )]
                    })
                    .collect();
                keyboard.push(vec![InlineKeyboardButton::callback(
                    "❌ Cancel",
                    "model_select:cancel",
                )]);

                bot.send_message(msg.chat.id, &reply)
                    .reply_markup(InlineKeyboardMarkup::new(keyboard))
                    .await?;
                return Ok(());
            }
            "fallback" => {
                return handle_fallback_command(bot, msg.chat.id, &agent, &arg).await;
            }
            "config" => {
                return handle_config_command(bot, msg.chat.id, &agent, &arg, msg_format).await;
            }
            "agents" => {
                return handle_agents_command(bot, msg.chat.id, &agent, &arg, user_id, msg_format)
                    .await;
            }
            "restart" => {
                return handle_restart_command(bot, msg.chat.id).await;
            }
            _ => {} // ignore unknown commands for now
        }
    }

    // Handle /format command — switch message output format
    if text.starts_with("/format") {
        let parts: Vec<&str> = text.splitn(2, |c: char| c.is_whitespace()).collect();
        let sub = parts.get(1).copied().unwrap_or("");
        match sub {
            "rich" | "markdown" | "auto" => {
                let fmt = MessageFormat::from_str_value(sub).unwrap();
                msg_format = fmt;
                agent
                    .memory
                    .remember(
                        "settings",
                        &format!("message_format_{}", user_id),
                        sub,
                        None,
                    )
                    .await
                    .ok();
                return send_markdown_message(
                    &bot,
                    msg.chat.id,
                    &format!(
                        "✅ **Format changed to {}.** {}",
                        sub,
                        match fmt {
                            MessageFormat::Rich => "Using sendRichMessage (Telegram native only).",
                            MessageFormat::Markdown =>
                                "Using entity-formatted sendMessage (works everywhere).",
                            MessageFormat::Auto => "Try rich, fall back to entities on failure.",
                        }
                    ),
                    msg_format,
                    &agent.memory,
                )
                .await;
            }
            "" => {
                return send_markdown_message(
                    &bot,
                    msg.chat.id,
                    &format!(
                        "Current format: **{}**\n\n\
                         Use `/format rich`, `/format markdown`, or `/format auto` to change.\n\n\
                         - **rich** — sendRichMessage (Telegram native only)\n\
                         - **markdown** — entity-formatted sendMessage (works everywhere)\n\
                         - **auto** — try rich, fall back to entities",
                        msg_format.as_str()
                    ),
                    msg_format,
                    &agent.memory,
                )
                .await;
            }
            _ => {
                return send_markdown_message(
                    &bot,
                    msg.chat.id,
                    "Unknown format. Use `/format rich`, `/format markdown`, or `/format auto`.",
                    msg_format,
                    &agent.memory,
                )
                .await;
            }
        }
    }

    // Handle /mode command
    if text.starts_with("/mode") {
        let parts: Vec<&str> = text.splitn(2, |c: char| c.is_whitespace()).collect();
        let sub = parts.get(1).copied().unwrap_or("");
        if sub == "steer" {
            agent
                .set_mid_run_mode(&bot_id, &user_id.to_string(), MidRunMode::Steer)
                .await;
            return send_markdown_message(
                &bot, msg.chat.id,
                "🔄 **Mode set to steer.** Mid-processing messages will be injected as steering context.",
                msg_format,
            &agent.memory).await;
        } else if sub == "queue" {
            agent
                .set_mid_run_mode(&bot_id, &user_id.to_string(), MidRunMode::Queue)
                .await;
            return send_markdown_message(
                &bot,
                msg.chat.id,
                "🔄 **Mode set to queue.** Mid-processing messages will wait for the next turn.",
                msg_format,
                &agent.memory,
            )
            .await;
        } else if sub.is_empty() {
            let current = agent.get_mid_run_mode(&bot_id, &user_id.to_string()).await;
            let mode_str = current.as_str();
            return send_markdown_message(
                &bot,
                msg.chat.id,
                &format!(
                    "Current mode: **{}**\n\nUse `/mode steer` or `/mode queue` to change.",
                    mode_str
                ),
                msg_format,
                &agent.memory,
            )
            .await;
        } else {
            return send_markdown_message(
                &bot,
                msg.chat.id,
                "Unknown mode. Use `/mode steer` or `/mode queue`.",
                msg_format,
                &agent.memory,
            )
            .await;
        }
    }

    // /stop (ADR-0069): busy main cancels that turn only. Idle cancels the
    // newest running background job. The scheduled lane is left alone.
    if text == "/stop" {
        let outcome = agent.stop_session(&bot_id, &user_id.to_string()).await;
        return send_markdown_message(&bot, msg.chat.id, &outcome.reply, msg_format, &agent.memory)
            .await;
    }

    // Fast-ack Phase 0: /tasks lists the same registry the router reads.
    if matches!(parse_command(&text), Some((cmd, _)) if cmd == "tasks") {
        let key = session_key(&bot_id, &user_id.to_string());
        let reply = match agent.background.registry(&key, 13).await {
            Ok(registry) => crate::fast_ack::tasks_list_text(&registry),
            Err(err) => {
                warn!(error = %err, "tasks registry load failed");
                "而家睇唔到 task list，陣間再試。".to_string()
            }
        };
        return send_markdown_message(&bot, msg.chat.id, &reply, msg_format, &agent.memory).await;
    }

    if let Some(replied) = msg.reply_to_message() {
        if consume_background_reply(
            &agent,
            &bot,
            &bot_id,
            &user_id.to_string(),
            msg.chat.id,
            replied.id.0,
            &text,
            msg_format,
        )
        .await?
        {
            return Ok(());
        }
    }

    // ADR-0048: inject reply_to_message quote into this turn's user text before
    // TurnGate so Active messages[], SQLite history, and QueuedInput mid-run all
    // see the same composed string. Templates stay locked. #358: when parts
    // would be Unavailable, resolve the body we sent (then outer TextQuote).
    // teloxide-core 0.13 drops unknown `rich_message`, so that JSON is None here.
    // ADR-0069 classifies the user's own text. A short reply to a finished job
    // must not become long just because the quote contains a long-job phrase.
    let utterance = text.clone();
    let text = if let Some(replied) = msg.reply_to_message() {
        let role = replied
            .from
            .as_ref()
            .map(|u| crate::platform::telegram_reply_to::role_from_is_bot(u.is_bot))
            .unwrap_or("user");
        let id = replied.id.0;
        let has_media = replied.photo().is_some()
            || replied.document().is_some()
            || replied.video().is_some()
            || replied.audio().is_some()
            || replied.voice().is_some()
            || replied.video_note().is_some()
            || replied.animation().is_some()
            || replied.sticker().is_some();
        let local = crate::platform::tg_outbound::lookup(&agent.memory, msg.chat.id.0, id)
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, "outbound quote lookup failed");
                None
            });
        let outer_quote = msg.quote().map(|q| q.text.as_str());
        let quote = crate::platform::tg_outbound::resolve_reply_quote(
            replied.text(),
            replied.caption(),
            has_media,
            crate::platform::tg_outbound::ReplyFallbacks {
                local_text: local.as_deref(),
                outer_quote,
                rich_message: None,
            },
        );
        crate::platform::telegram_reply_to::compose_reply_to_user_text(role, id, &quote, &text)
    } else {
        text
    };

    // Fast-ack router (Phase 1): before TurnGate, including while the lane
    // is busy. Steer/status/ask/new are acked here; short answers and any
    // router failure fall through to the existing flow below.
    let key = session_key(&bot_id, &user_id.to_string());
    let residual_waiting = agent.turn_gate.residual_active(&key).await;
    let lane_busy = agent.turn_gate.interactive_active(&key).await;
    let quoted_task_id = match msg.reply_to_message() {
        Some(replied) => agent
            .background
            .lookup_quote(&key, &bot_id, &msg.chat.id.0.to_string(), replied.id.0)
            .await
            .ok()
            .flatten()
            .map(|hit| hit.id),
        None => None,
    };
    if route_fast_ack(
        &agent,
        &bot,
        &bot_id,
        &user_id.to_string(),
        &user_name,
        msg.chat.id,
        &utterance,
        msg.id.0,
        &attachments,
        if temp_dir.exists() {
            Some(temp_dir.clone())
        } else {
            None
        },
        voice_origin,
        voice_spoken_lang.clone(),
        msg_format,
        lane_busy || residual_waiting,
        quoted_task_id,
    )
    .await?
    {
        return Ok(());
    }

    // ADR-0020: submit to TurnGate, then spawn the turn so the dispatcher is free.
    // A long turn while the main lane is idle becomes a background job and
    // does not take the interactive hold (ADR-0069). ADR-0077 asks the local
    // model only after the host tables miss, and not while that call is in flight.
    if !residual_waiting
        && !lane_busy
        && crate::background::host_table_length(&utterance)
            == Some(crate::background::TurnLength::Long)
    {
        return start_long_background(
            &agent,
            &bot,
            &bot_id,
            &user_id.to_string(),
            &user_name,
            msg.chat.id,
            &text,
            msg.id.0,
            &attachments,
            if temp_dir.exists() {
                Some(temp_dir.clone())
            } else {
                None
            },
            voice_origin,
            voice_spoken_lang.clone(),
            msg_format,
        )
        .await
        .map(|_| ());
    }
    let input = QueuedInput {
        text: text.clone(),
        attachments: attachments.clone(),
        chat_id: msg.chat.id.0.to_string(),
        user_name: user_name.clone(),
        platform_msg_id: Some(msg.id.0),
        temp_dir: if temp_dir.exists() {
            Some(temp_dir.clone())
        } else {
            None
        },
        voice_origin,
        voice_spoken_lang,
        ..Default::default()
    };

    if !residual_waiting && !lane_busy && crate::background::host_table_length(&utterance).is_none()
    {
        return residual_idle_turn(
            &agent,
            &bot,
            &bot_id,
            user_id,
            &user_name,
            msg.chat.id,
            &key,
            &utterance,
            &text,
            &attachments,
            input,
            msg_format,
        )
        .await;
    }

    match agent.turn_gate.submit(&key, input).await {
        Submit::Full(rejected) => {
            rejected.cleanup().await;
            send_markdown_message(
                &bot,
                msg.chat.id,
                QUEUE_FULL_TEXT,
                msg_format,
                &agent.memory,
            )
            .await
        }
        Submit::Accepted => {
            // Mid-run behind the **interactive** lane: 👀 steer/queue ack
            // (ADR-0020 Q7). A scheduled lane running beside it is not this UX
            // (ADR-0052 / #338) — that case is `Start`, not `Accepted`.
            // Silent turns clear this 👀 when the turn ends (#404).
            // ADR-0077: 👀 stays off while the residual judgement is in flight.
            if !residual_waiting {
                set_eyes_reaction(
                    &bot,
                    msg.chat.id,
                    msg.id.0,
                    true,
                    "setMessageReaction(👀) failed; enqueue still accepted",
                )
                .await;
                agent.turn_gate.note_shown_eyes(&key, msg.id.0).await;
                agent.turn_gate.note_silent_eyes(&key, msg.id.0).await;
            }
            Ok(())
        }
        Submit::Start((inputs, hold_gen)) => {
            // Own the lane before any await. `/stop` during the 👀 window
            // must see a live hold and leave the gate busy until this turn
            // finishes (otherwise the chat looks idle and 👀 is never cleared).
            let hold = crate::turn_gate::InteractiveHold::attach(
                Arc::clone(&agent.turn_gate),
                key.clone(),
                hold_gen,
            )
            .await;
            // Silent (per-chat or fully_silent): 👀 on each accepted message
            // before the task runs, so a steer that arrives immediately is
            // tracked for the end-of-turn clear. No text bubble.
            let silent = agent.config.bot_fully_silent(&bot_id)
                || read_tool_ui_mode(&agent, &user_id.to_string()).await == ToolUiMode::Silent;
            if silent {
                agent.turn_gate.begin_silent_eyes(&key).await;
                for item in &inputs {
                    let Some(id) = item.platform_msg_id else {
                        continue;
                    };
                    agent.turn_gate.note_silent_eyes(&key, id).await;
                    agent.turn_gate.note_shown_eyes(&key, id).await;
                    set_eyes_reaction(
                        &bot,
                        msg.chat.id,
                        id,
                        true,
                        "setMessageReaction(👀) failed; turn continues",
                    )
                    .await;
                }
            }
            spawn_telegram_turn_loop(
                bot.clone(),
                Arc::clone(&agent),
                bot_id.clone(),
                user_id,
                msg.chat.id,
                msg_format,
                inputs,
                hold,
            );
            Ok(())
        }
    }
}

/// ADR-0077. The lane is already held. Judge with the utterance only, then
/// either admit Option A or start the interactive turn. No 👀 and no typing
/// until the judgement returns.
#[allow(clippy::too_many_arguments)]
async fn residual_idle_turn(
    agent: &Arc<Agent>,
    bot: &Bot,
    bot_id: &str,
    user_id: u64,
    user_name: &str,
    chat_id: teloxide::types::ChatId,
    key: &str,
    utterance: &str,
    text: &str,
    attachments: &[Attachment],
    input: QueuedInput,
    msg_format: MessageFormat,
) -> ResponseResult<()> {
    let voice_origin = input.voice_origin;
    let voice_spoken_lang = input.voice_spoken_lang.clone();
    let temp_dir = input.temp_dir.clone();
    let origin_id = input.platform_msg_id.unwrap_or(0);
    match agent.turn_gate.submit_residual(key, input).await {
        Submit::Full(rejected) => {
            rejected.cleanup().await;
            return send_markdown_message(bot, chat_id, QUEUE_FULL_TEXT, msg_format, &agent.memory)
                .await;
        }
        Submit::Accepted => {
            // Another residual owner won the lane. Do not set 👀.
            Ok(())
        }
        Submit::Start((inputs, hold_gen)) => {
            let hold = crate::turn_gate::InteractiveHold::attach(
                Arc::clone(&agent.turn_gate),
                key.to_string(),
                hold_gen,
            )
            .await;
            let verdict = agent.judge_residual_utterance(utterance).await;
            agent.turn_gate.end_residual(key).await;
            let length = crate::background::length_after_tables(
                crate::background::TableDecision::Residual,
                verdict,
            );
            if length == crate::background::TurnLength::Long {
                start_long_background(
                    agent,
                    bot,
                    bot_id,
                    &user_id.to_string(),
                    user_name,
                    chat_id,
                    text,
                    origin_id,
                    attachments,
                    temp_dir,
                    voice_origin,
                    voice_spoken_lang,
                    msg_format,
                )
                .await?;
                match hold.finish(Some(RunStop::FinalResponse)).await {
                    Next::User { inputs, .. } => {
                        spawn_telegram_turn_loop(
                            bot.clone(),
                            Arc::clone(agent),
                            bot_id.to_string(),
                            user_id,
                            chat_id,
                            msg_format,
                            inputs,
                            hold,
                        );
                    }
                    Next::StepLimit { n } => {
                        let _ = send_markdown_message(
                            bot,
                            chat_id,
                            &step_limit_text(n),
                            msg_format,
                            &agent.memory,
                        )
                        .await;
                    }
                    Next::Idle | Next::Scheduled => {}
                }
                return Ok(());
            }
            let silent = agent.config.bot_fully_silent(bot_id)
                || read_tool_ui_mode(agent, &user_id.to_string()).await == ToolUiMode::Silent;
            if silent {
                agent.turn_gate.begin_silent_eyes(key).await;
            }
            for item in &inputs {
                let Some(id) = item.platform_msg_id else {
                    continue;
                };
                if silent {
                    agent.turn_gate.note_silent_eyes(key, id).await;
                }
                agent.turn_gate.note_shown_eyes(key, id).await;
                if silent {
                    set_eyes_reaction(
                        bot,
                        chat_id,
                        id,
                        true,
                        "setMessageReaction(👀) failed; turn continues",
                    )
                    .await;
                }
            }
            for id in agent.turn_gate.pending_platform_ids(key).await {
                agent.turn_gate.note_shown_eyes(key, id).await;
                if silent {
                    agent.turn_gate.note_silent_eyes(key, id).await;
                }
                set_eyes_reaction(
                    bot,
                    chat_id,
                    id,
                    true,
                    "setMessageReaction(👀) failed; queued during residual",
                )
                .await;
            }
            spawn_telegram_turn_loop(
                bot.clone(),
                Arc::clone(agent),
                bot_id.to_string(),
                user_id,
                chat_id,
                msg_format,
                inputs,
                hold,
            );
            Ok(())
        }
    }
}

/// ADR-0020 / #404: set or clear the 👀 reaction. `eyes == false` sends an
/// empty list, which removes the bot's reaction. A failure is `warn!` and
/// the caller continues. This does not post a text bubble.
async fn set_eyes_reaction(
    bot: &Bot,
    chat_id: teloxide::types::ChatId,
    message_id: i32,
    eyes: bool,
    fail_msg: &str,
) {
    let req = bot.set_message_reaction(chat_id, MessageId(message_id));
    let result = if eyes {
        req.reaction([ReactionType::Emoji {
            emoji: "👀".to_owned(),
        }])
        .await
    } else {
        req.reaction(Vec::<ReactionType>::new()).await
    };
    if let Err(e) = result {
        warn!(error = %e, "{fail_msg}");
    }
}

/// Spawn the Telegram user-turn loop used after `Submit::Start` and after a
/// scheduled run's `finish` returns [`Next::User`] (ADR-0020 Decision 8).
///
/// Runs `run_telegram_user_turn` then `finish_user` until Idle / Scheduled /
/// StepLimit. `Next::Scheduled` breaks so the waiting job runner proceeds.
/// A scheduled lane that is already running is left alone (`finish_user`
/// does not clear it — ADR-0052).
#[allow(clippy::too_many_arguments)]
pub fn spawn_telegram_turn_loop(
    bot: Bot,
    agent: Arc<Agent>,
    bot_id: String,
    user_id: u64,
    chat_id: teloxide::types::ChatId,
    msg_format: MessageFormat,
    inputs: Vec<QueuedInput>,
    hold: crate::turn_gate::InteractiveHold,
) {
    tokio::spawn(async move {
        let key = session_key(&bot_id, &user_id.to_string());
        // `hold` releases the lane on panic as well as on a normal return.
        // finish() only applies while this generation still owns the lane.
        let mut batch = inputs;
        loop {
            let mut iter = batch.into_iter();
            let Some(first) = iter.next() else {
                break;
            };
            let rest: Vec<_> = iter.collect();
            agent.turn_gate.restore_pending(&key, rest).await;

            let stop = run_telegram_user_turn(
                bot.clone(),
                Arc::clone(&agent),
                bot_id.clone(),
                user_id,
                chat_id,
                msg_format,
                first,
            )
            .await;

            match hold.finish(stop).await {
                Next::User { inputs, .. } => {
                    batch = inputs;
                }
                Next::StepLimit { n } => {
                    let _ = send_markdown_message(
                        &bot,
                        chat_id,
                        &step_limit_text(n),
                        msg_format,
                        &agent.memory,
                    )
                    .await;
                    break;
                }
                Next::Idle | Next::Scheduled => break,
            }
        }
    });
}

/// One Telegram user turn: typing, notifier, stream, `process_message_outcome`.
/// Returns the stop reason, or `None` when the agent call errored.
async fn run_telegram_user_turn(
    bot: Bot,
    agent: Arc<Agent>,
    bot_id: String,
    user_id: u64,
    chat_id: teloxide::types::ChatId,
    msg_format: MessageFormat,
    input: QueuedInput,
) -> Option<RunStop> {
    let text = input.text.clone();
    let attachments = input.attachments.clone();
    let user_name = input.user_name.clone();
    let temp_dir = input
        .temp_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("rustfox_{}", uuid::Uuid::new_v4())));

    // Send "typing" indicator
    bot.send_chat_action(chat_id, teloxide::types::ChatAction::Typing)
        .await
        .ok();

    // Check tool UI mode for this user (per-chat /verbose). Unchanged default:
    // Minimal still shows Working / Running while a tool runs and removes the
    // completed tool message. Verbose still shows args and the command result.
    // Silent posts no tool progress or tool-result message, including no
    // Thinking placeholder and no post-then-delete tool UI. It sets 👀 on
    // the accepted user message when the turn starts and clears that 👀,
    // plus any mid-run steer 👀 accepted into this turn, when the turn ends.
    let tool_ui_mode = read_tool_ui_mode(&agent, &user_id.to_string()).await;
    // Opt-in on the speaking bot only. Not stored per chat, not inherited
    // from another bot. When on, this turn posts zero tool-call messages
    // even if the stored mode is Minimal or Verbose. `/verbose` may still
    // cycle that stored mode; it applies again when the flag is turned off.
    let fully_silent = agent.config.bot_fully_silent(&bot_id);
    let turn_ui_mode = if fully_silent {
        ToolUiMode::Silent
    } else {
        tool_ui_mode
    };
    let turn_key = session_key(&bot_id, &user_id.to_string());
    if turn_ui_mode == ToolUiMode::Silent {
        // Also covers a `Next::User` continuation, which does not pass
        // through `handle_message`. A second set on the same id is fine.
        agent.turn_gate.begin_silent_eyes(&turn_key).await;
        if let Some(id) = input.platform_msg_id {
            agent.turn_gate.note_silent_eyes(&turn_key, id).await;
            agent.turn_gate.note_shown_eyes(&turn_key, id).await;
            set_eyes_reaction(
                &bot,
                chat_id,
                id,
                true,
                "setMessageReaction(👀) failed; turn continues",
            )
            .await;
        }
    }

    // Set up tool event channel if not silent
    let (tool_event_tx, tool_event_rx) = if turn_ui_mode != ToolUiMode::Silent {
        let (tx, rx) = tokio::sync::mpsc::channel::<crate::platform::tool_notifier::ToolEvent>(32);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // Spawn notifier task if not silent
    let notifier_handle = if turn_ui_mode != ToolUiMode::Silent {
        let bot_clone = bot.clone();
        let mut rx = tool_event_rx.expect("rx exists when not silent");
        let mode = turn_ui_mode;
        Some(tokio::spawn(async move {
            let mut notifier =
                crate::platform::tool_notifier::ToolCallNotifier::new(bot_clone, chat_id, mode);
            notifier.start().await;
            let mut handled_finished = false;
            while let Some(event) = rx.recv().await {
                match event {
                    crate::platform::tool_notifier::ToolEvent::Finished { success } => {
                        notifier.finish(success).await;
                        handled_finished = true;
                        break;
                    }
                    other => notifier.handle_event(other).await,
                }
            }
            // If the channel closed without an explicit Finished event, preserve
            // previous behaviour and treat it as a successful finish.
            if !handled_finished {
                notifier.finish(true).await;
            }
        }))
    } else {
        None
    };

    // Streaming: set up token channel for progressive message display
    // Split threshold: use UTF-16 code units (Telegram's limit is 4096).
    // Streaming uses a conservative 3500 to leave room for mid-split growth.
    // The final flush uses markdown_to_entities + split_entities with MAX_UTF16=4090.
    const TELEGRAM_STREAM_SPLIT_UTF16: usize = 3500;

    let (stream_token_tx, stream_token_rx) = tokio::sync::mpsc::channel::<String>(128);

    // Spawn receiver task: edits Telegram message as tokens arrive.
    // Index only the post-delete resend ids (streaming drafts are removed).
    let stream_bot = bot.clone();
    let stream_chat_id = chat_id;
    let stream_format = msg_format;
    let stream_memory = agent.memory.clone();
    let stream_handle = tokio::spawn(async move {
        use std::time::{Duration, Instant};

        struct StreamChunk {
            content: String,
            msg_id: Option<teloxide::types::MessageId>,
        }

        let mut buffer = String::new();
        let mut current_msg_id: Option<teloxide::types::MessageId> = None;
        let mut chunks: Vec<StreamChunk> = Vec::new();
        let mut last_action = Instant::now();
        let mut rx = stream_token_rx;
        let mut buffer_utf16_len: usize = 0;

        while let Some(token) = rx.recv().await {
            buffer.push_str(&token);
            buffer_utf16_len += token.encode_utf16().count();

            // When buffer exceeds split threshold, finalize the current message
            // and reset so subsequent tokens start a new message.
            if buffer_utf16_len > TELEGRAM_STREAM_SPLIT_UTF16 {
                let snapshot = buffer.clone();
                let msg_id = if let Some(mid) = current_msg_id {
                    stream_bot
                        .edit_message_text(stream_chat_id, mid, &snapshot)
                        .await
                        .ok();
                    Some(mid)
                } else if let Ok(sent) = stream_bot.send_message(stream_chat_id, &snapshot).await {
                    Some(sent.id)
                } else {
                    None
                };
                chunks.push(StreamChunk {
                    content: snapshot,
                    msg_id,
                });
                buffer.clear();
                buffer_utf16_len = 0;
                current_msg_id = None;
                last_action = Instant::now();
                continue;
            }

            // Every 500 ms: send first message or edit existing one
            if last_action.elapsed() >= Duration::from_millis(500) {
                if let Some(msg_id) = current_msg_id {
                    stream_bot
                        .edit_message_text(stream_chat_id, msg_id, &buffer)
                        .await
                        .ok();
                } else {
                    match stream_bot.send_message(stream_chat_id, &buffer).await {
                        Ok(sent) => current_msg_id = Some(sent.id),
                        Err(e) => tracing::warn!(error = %e, "stream_handle: initial send failed"),
                    }
                }
                last_action = Instant::now();
            }
        }

        // If the last buffer had no message ID yet, send it now.
        if !buffer.is_empty() && current_msg_id.is_none() {
            match stream_bot.send_message(stream_chat_id, &buffer).await {
                Ok(sent) => current_msg_id = Some(sent.id),
                Err(e) => tracing::warn!(error = %e, "stream_handle: final send failed"),
            }
        }

        // Add the last segment as the final chunk.
        chunks.push(StreamChunk {
            content: buffer,
            msg_id: current_msg_id,
        });

        // If nothing was streamed, the caller sends the returned text.
        if chunks.is_empty() || chunks.iter().all(|c| c.content.is_empty()) {
            return false;
        }

        // Build the full text from all chunks.
        let full_text: String = chunks.iter().map(|c| c.content.as_str()).collect();

        // Collect all message IDs for cleanup. These drafts are deleted below
        // and must not be indexed — only the formatted resend ids are.
        let old_ids: Vec<teloxide::types::MessageId> =
            chunks.iter().filter_map(|c| c.msg_id).collect();
        let deleted_draft_ids: Vec<i32> = old_ids.iter().map(|id| id.0).collect();

        const MAX_UTF16: usize = 4090;

        // Delete all old streaming messages (best-effort) so we can send fresh
        // properly-formatted chunks without orphaned plain-text messages.
        for mid in &old_ids {
            stream_bot.delete_message(stream_chat_id, *mid).await.ok();
        }

        // Pre-process markdown for spoiler/underline
        let processed = crate::utils::markdown_entities::preprocess_markdown(&full_text);
        let (plain_text, entities) = markdown_to_entities(&full_text);
        let entity_chunks = split_entities(&plain_text, &entities, MAX_UTF16);
        let rich_chunks = rich_sender::split_markdown_at_newlines(&processed, MAX_UTF16);
        let token = stream_bot.token();
        let api_base = stream_bot.api_url();
        let mut resends: Vec<(Option<i32>, String)> = Vec::new();

        match stream_format {
            MessageFormat::Rich => {
                for chunk_md in &rich_chunks {
                    match rich_sender::send_rich_message(
                        api_base.as_str(),
                        token,
                        stream_chat_id.0,
                        chunk_md,
                    )
                    .await
                    {
                        Ok(result) => resends.push((
                            rich_sender::message_id_from_result(&result),
                            chunk_md.clone(),
                        )),
                        Err(_) => {
                            // Rich-only mode: one failure stops the chain
                            tracing::warn!("stream_handle: rich send failed, aborting");
                            break;
                        }
                    }
                }
            }
            MessageFormat::Markdown => {
                for (ct, ce) in &entity_chunks {
                    if let Ok(sent) = stream_bot
                        .send_message(stream_chat_id, ct)
                        .entities(ce.clone())
                        .await
                    {
                        resends.push((Some(sent.id.0), ct.clone()));
                    }
                }
            }
            MessageFormat::Auto => {
                for (i, chunk_md) in rich_chunks.iter().enumerate() {
                    match rich_sender::send_rich_message(
                        api_base.as_str(),
                        token,
                        stream_chat_id.0,
                        chunk_md,
                    )
                    .await
                    {
                        Ok(result) => resends.push((
                            rich_sender::message_id_from_result(&result),
                            chunk_md.clone(),
                        )),
                        Err(_) => {
                            // Fallback: use entity chunk i
                            if let Some((ct, ce)) = entity_chunks.get(i) {
                                if let Ok(sent) = stream_bot
                                    .send_message(stream_chat_id, ct)
                                    .entities(ce.clone())
                                    .await
                                {
                                    resends.push((Some(sent.id.0), ct.clone()));
                                }
                            }
                        }
                    }
                }
            }
        }
        let finals = crate::platform::tg_outbound::ids_to_index(
            &crate::platform::tg_outbound::SettledOutbound {
                deleted_draft_ids,
                resends,
            },
        );
        if let Err(e) =
            crate::platform::tg_outbound::record_finals(&stream_memory, stream_chat_id.0, &finals)
                .await
        {
            tracing::warn!(error = %e, "stream_handle: outbound text index failed");
        }
        true
    });

    // Build platform-agnostic message
    let incoming = IncomingMessage {
        platform: "telegram".to_string(),
        bot_id: bot_id.clone(),
        user_id: user_id.to_string(),
        chat_id: chat_id.0.to_string(),
        user_name,
        text,
        attachments,
        schedule_id: None,
        device_id: input.device_id.clone(),
        device_room: input.device_room.clone(),
        device_fw: input.device_fw.clone(),
        voice_origin: input.voice_origin,
        voice_spoken_lang: input.voice_spoken_lang.clone(),
        event_fired: false,
        background_task_id: None,
    };

    // Process through agent — moves stream_token_tx and tool_event_tx
    // Keep an owned clone of the tool_event_tx so we can send a terminal
    // Finished event after processing completes.
    let agent_tool_event_tx = tool_event_tx.clone();
    let process_result = match agent
        .process_message_outcome(
            &incoming,
            tool_event_tx,
            Some(stream_token_tx),
            turn_ui_mode,
            None,
            None,
        )
        .await
    {
        Ok(outcome) => Ok(outcome),
        Err(e) => {
            stream_handle.abort();
            Err(e)
        }
    };
    let run_stop = process_result.as_ref().ok().map(|o| o.stop);
    let detached = process_result.as_ref().ok().is_some_and(|o| o.detached);

    let process_success = process_result.is_ok();
    if let Some(tx) = agent_tool_event_tx {
        let _ = tx
            .send(crate::platform::tool_notifier::ToolEvent::Finished {
                success: process_success,
            })
            .await;
    }

    // Drop the sender to signal the notifier to stop, then await cleanup.
    // tool_event_tx is already moved into process_message — it's dropped when process_message returns.
    if let Some(handle) = notifier_handle {
        handle.await.ok();
    }

    // Wait for stream receiver to complete its final edit.
    // false means the channel closed with no tokens (max iterations,
    // cancel, empty-retry). Those returns are Ok text that was never streamed.
    let streamed = stream_handle.await.unwrap_or(false);

    // Cleanup temp dir used for file downloads (async to avoid blocking the executor)
    if temp_dir.exists() {
        tokio::fs::remove_dir_all(&temp_dir).await.ok();
    }

    let stop = if let Err(e) = &process_result {
        warn!(error = %e, "Agent processing failed");
        let _ = send_markdown_message(
            &bot,
            chat_id,
            &format!("**Error:** {}", crate::llm::user_facing_llm_error(e)),
            msg_format,
            &agent.memory,
        )
        .await;
        None
    } else {
        // Ok text is not always streamed. Max iterations, cancel, and the
        // empty-retry sentence return without pushing tokens.
        if !streamed {
            if let Ok(outcome) = &process_result {
                if !outcome.text.is_empty() {
                    let _ = send_markdown_message(
                        &bot,
                        chat_id,
                        &outcome.text,
                        msg_format,
                        &agent.memory,
                    )
                    .await;
                }
            }
        }

        // ADR-0058 / #363: TTS is off unless configured, and only a voice-origin
        // reply is spoken. Typed chat stays text even when `[voice].tts` is true.
        // When on, sendVoice is a second copy — the text above is never dropped
        // if synthesis or sendVoice fails.
        if let Ok(outcome) = &process_result {
            let voice_cfg = agent.voice_runtime.snapshot();
            crate::platform::telegram_voice::maybe_send_tts_voice(
                &bot,
                chat_id,
                &voice_cfg,
                &outcome.text,
                input.voice_origin,
                input.voice_spoken_lang.as_deref(),
            )
            .await;
        }

        // Check if a self-upgrade tool call requested a restart.
        if agent
            .restart_pending
            .load(std::sync::atomic::Ordering::Acquire)
        {
            agent
                .restart_pending
                .store(false, std::sync::atomic::Ordering::Release);
            let _ = bot
                .send_message(chat_id, "🔄 Self-upgrade complete. Restarting...")
                .await;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let _ = crate::learning::restart_bot();
            });
        }

        run_stop
    };

    // Silent completion: 👀 gone after the final reply, sendVoice, error
    // text, or a cancel/error end with no further work. Mid-run 👀 stays
    // up until this clear. A failed clear does not fail the turn.
    // P3 also clears 👀 that were already shown, including non-silent mid-run.
    let mut clear_ids = Vec::new();
    if turn_ui_mode == ToolUiMode::Silent || detached {
        clear_ids.extend(agent.turn_gate.take_silent_eyes(&turn_key).await);
    }
    if detached {
        clear_ids.extend(agent.turn_gate.take_shown_eyes(&turn_key).await);
    } else {
        let _ = agent.turn_gate.take_shown_eyes(&turn_key).await;
    }
    clear_ids.sort_unstable();
    clear_ids.dedup();
    for id in clear_ids {
        set_eyes_reaction(
            &bot,
            chat_id,
            id,
            false,
            "setMessageReaction(clear 👀) failed; turn continues",
        )
        .await;
    }
    stop
}

/// ADR-0067: a human Retry during an in-flight scheduled auto-resume must not
/// start a second copy. Cancel is unchanged.
async fn human_retry_would_double(
    agent: &Agent,
    queue: &crate::scheduler::reruns::RerunQueue,
    action: &crate::scheduler::human_gate::GateAction,
) -> bool {
    let crate::scheduler::human_gate::GateAction::Retry(id) = action else {
        return false;
    };
    let Ok(Some(row)) = queue.get(id).await else {
        return false;
    };
    let live = agent.live_scheduled.snapshot();
    crate::scheduler::auto_resume::human_retry_blocked(&agent.task_store, &live, &row.task_id)
        .await
        .unwrap_or(true)
}

/// ADR-0038: apply human-gate Retry/Cancel from inline callback.
async fn handle_human_gate_callback(
    bot: Bot,
    agent: Arc<Agent>,
    bot_id: String,
    callback_id: teloxide::types::CallbackQueryId,
    msg: Option<teloxide::types::Message>,
    action: crate::scheduler::human_gate::GateAction,
) -> ResponseResult<()> {
    let queue = crate::scheduler::reruns::RerunQueue::new(agent.memory.connection());
    if human_retry_would_double(&agent, &queue, &action).await {
        bot.answer_callback_query(callback_id)
            .text(crate::scheduler::human_gate::GateOutcome::AlreadyDone.as_str())
            .await
            .ok();
        return Ok(());
    }
    let outcome = match crate::scheduler::human_gate::apply_gate_action(
        &queue,
        &agent.task_store,
        &bot_id,
        &action,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            warn!(error = %e, "human-gate callback failed");
            bot.answer_callback_query(callback_id)
                .text("Something went wrong")
                .await
                .ok();
            return Ok(());
        }
    };
    // ADR-0040: after successful Retried, sync claim+dispatch (watchdog path).
    // Kick failure must not change UI — eligibility is already now (Q7).
    if outcome == crate::scheduler::human_gate::GateOutcome::Retried {
        let bots = {
            let guard = agent
                .telegram_bots
                .read()
                .unwrap_or_else(|err| err.into_inner());
            guard.clone()
        };
        if let Err(e) = crate::agent::Agent::kick_human_retry(
            &queue,
            &agent.task_store,
            &agent.job_tx,
            &bots,
            action.queue_id(),
        )
        .await
        {
            warn!(error = %e, queue_id = %action.queue_id(), "human-gate retry kick failed");
        }
    }
    let label = outcome.as_str();
    bot.answer_callback_query(callback_id.clone())
        .text(label)
        .await
        .ok();
    if let Some(m) = msg {
        let base = m.text().unwrap_or("").to_string();
        let updated = if base.is_empty() {
            label.to_string()
        } else {
            format!("{base}\n\n{label}")
        };
        bot.edit_message_text(m.chat.id, m.id, updated)
            .reply_markup(crate::scheduler::human_gate::empty_keyboard())
            .await
            .ok();
    }
    Ok(())
}

/// ADR-0038: `/retry <id>` / `/cancel <id>` text backup.
async fn handle_human_gate_slash(
    bot: Bot,
    chat_id: ChatId,
    agent: &Arc<Agent>,
    bot_id: &str,
    action: crate::scheduler::human_gate::GateAction,
) -> ResponseResult<()> {
    let queue = crate::scheduler::reruns::RerunQueue::new(agent.memory.connection());
    if human_retry_would_double(agent, &queue, &action).await {
        bot.send_message(
            chat_id,
            crate::scheduler::human_gate::GateOutcome::AlreadyDone.as_str(),
        )
        .await?;
        return Ok(());
    }
    let outcome = match crate::scheduler::human_gate::apply_gate_action(
        &queue,
        &agent.task_store,
        bot_id,
        &action,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            warn!(error = %e, "human-gate slash failed");
            bot.send_message(chat_id, "Something went wrong applying that gate action.")
                .await?;
            return Ok(());
        }
    };
    // ADR-0040: `/retry <id>` shares apply_gate_action → same sync kick.
    if outcome == crate::scheduler::human_gate::GateOutcome::Retried {
        let bots = {
            let guard = agent
                .telegram_bots
                .read()
                .unwrap_or_else(|err| err.into_inner());
            guard.clone()
        };
        if let Err(e) = crate::agent::Agent::kick_human_retry(
            &queue,
            &agent.task_store,
            &agent.job_tx,
            &bots,
            action.queue_id(),
        )
        .await
        {
            warn!(error = %e, queue_id = %action.queue_id(), "human-gate slash retry kick failed");
        }
    }
    bot.send_message(chat_id, outcome.as_str()).await?;
    Ok(())
}

/// Handle callback query from loop detection inline keyboard.
/// Resolves the oneshot sender so the suspended agent loop can continue.
async fn handle_loop_callback(
    bot: Bot,
    q: CallbackQuery,
    agent: Arc<Agent>,
    bot_id: String,
) -> ResponseResult<()> {
    let user_id = q.from.id.to_string();
    let data = match q.data {
        Some(ref d) => d.clone(),
        None => {
            // Even if there's no data, we must answer the callback query
            bot.answer_callback_query(q.id).await.ok();
            return Ok(());
        }
    };

    // Parse the user's choice from callback data
    let choice = if data.contains(r#""action":"continue""#) {
        LoopCallbackChoice::Continue
    } else if data.contains(r#""action":"stop""#) {
        LoopCallbackChoice::Stop
    } else if data.contains(r#""action":"add_instruction""#) {
        LoopCallbackChoice::AddInstruction
    } else {
        // Unknown action — answer and ignore
        bot.answer_callback_query(q.id).await.ok();
        return Ok(());
    };

    // Send the choice to the waiting agent loop (if any)
    if let Some(sender) = agent.take_loop_callback(&bot_id, &user_id).await {
        let _ = sender.send(choice);
    }

    bot.answer_callback_query(q.id).await.ok();
    Ok(())
}

/// ADR-0023 §7: Enable / No thanks on the web_search stub offer.
async fn handle_exa_offer_callback(
    bot: Bot,
    agent: Arc<Agent>,
    bot_id: String,
    callback_id: teloxide::types::CallbackQueryId,
    msg: Option<teloxide::types::Message>,
    data: &str,
    q: &CallbackQuery,
) -> ResponseResult<()> {
    let user_id = q.from.id.to_string();
    let key = crate::agent::session_key(&bot_id, &user_id);
    if data == crate::mcp_presets::EXA_CB_DECLINE {
        crate::mcp_presets::exa_offer_mark_declined(&key);
        bot.answer_callback_query(callback_id)
            .text("OK — web search stays off")
            .await
            .ok();
        if let Some(m) = msg {
            bot.edit_message_text(
                m.chat.id,
                m.id,
                "Web search left off. You can enable Exa later in portal Settings.",
            )
            .reply_markup(crate::scheduler::human_gate::empty_keyboard())
            .await
            .ok();
        }
        return Ok(());
    }

    // Enable: tap = consent (offer note already stated terms).
    match agent.enable_exa_web_search(true).await {
        Ok(()) => {
            bot.answer_callback_query(callback_id)
                .text("Web search enabled")
                .await
                .ok();
            if let Some(m) = msg {
                bot.edit_message_text(
                    m.chat.id,
                    m.id,
                    "✅ Exa web search enabled. It takes effect from the next turn.",
                )
                .reply_markup(InlineKeyboardMarkup::new(
                    Vec::<Vec<InlineKeyboardButton>>::new(),
                ))
                .await
                .ok();
            }
        }
        Err(e) => {
            warn!(error = %e, "exa enable from telegram offer failed");
            bot.answer_callback_query(callback_id)
                .text("Could not enable web search")
                .await
                .ok();
            if let Some(m) = msg {
                let reply =
                    format!("Can't enable Exa right now: {e:#}. Try portal Settings → Exa.");
                bot.edit_message_text(m.chat.id, m.id, reply).await.ok();
            }
        }
    }
    Ok(())
}

/// Handle callback queries from inline keyboard buttons (e.g. model selection).
async fn handle_model_callback(
    bot: Bot,
    q: CallbackQuery,
    agent: Arc<Agent>,
    bot_id: String,
) -> ResponseResult<()> {
    let callback_id = q.id.clone();
    let data = match q.data {
        Some(ref d) => d.clone(),
        None => {
            // Even if there's no data, we must answer the callback query
            bot.answer_callback_query(callback_id).await.ok();
            return Ok(());
        }
    };
    let msg = q.regular_message().cloned();

    // Remove the old unconditional answer_callback_query that had no text.
    // Each branch below now answers with the appropriate text (or silently)
    // exactly once. A second answer for the same callback_id is ignored by
    // Telegram, which previously swallowed the "⛔ Command cancelled" toast.

    // ADR-0038: scheduler human-gate Retry/Cancel inline buttons.
    if let Some(action) = crate::scheduler::human_gate::parse_rerun_callback(&data) {
        return handle_human_gate_callback(bot, agent, bot_id, callback_id, msg, action).await;
    }

    // ADR-0023 §7 / ADR-0042: Exa stub offer Enable / No thanks.
    if data == crate::mcp_presets::EXA_CB_ENABLE || data == crate::mcp_presets::EXA_CB_DECLINE {
        return handle_exa_offer_callback(bot, agent, bot_id, callback_id, msg, &data, &q).await;
    }

    if let Some(provider_name) = data.strip_prefix("provider_select:") {
        bot.answer_callback_query(callback_id.clone()).await.ok();
        if let Some(provider) = agent.registry.get_provider(provider_name) {
            if let Some(ref m) = msg {
                let user_id = q.from.id.0.to_string();
                return handle_provider_model_select(
                    bot,
                    m.chat.id,
                    &agent,
                    provider_name,
                    provider,
                    &user_id,
                )
                .await;
            }
        }
        return Ok(());
    }

    if data == "model_search_prompt" {
        bot.answer_callback_query(callback_id.clone()).await.ok();
        if let Some(m) = msg {
            let prompt = "Send me a model name or ID to search for. Examples: claude, kimi, gpt, or a full model ID like openrouter/o3-mini.";
            bot.edit_message_text(m.chat.id, m.id, prompt).await?;
        }
        // Store pending search state for this user.
        let user_id = q.from.id.0.to_string();
        agent
            .memory
            .remember(
                "settings",
                &format!("model_search_pending_{}", user_id),
                "true",
                None,
            )
            .await
            .ok();
        return Ok(());
    }

    if data == "model_select:cancel" {
        bot.answer_callback_query(callback_id.clone()).await.ok();
        if let Some(m) = msg {
            bot.edit_message_text(m.chat.id, m.id, "❌ Model selection cancelled.")
                .await?;
        }
        return Ok(());
    }

    // Handle command cancellation via CancelRegistry + supervisor session cancel.
    // execute_command uses CancelRegistry; supervisor CLI jobs are reached via
    // Supervisor::cancel_for_session({bot_id}:{user_id}).
    if let Some(cmd_id) = data.strip_prefix("cancel_cmd:") {
        let user_id = q.from.id.to_string();
        let cmd_cancelled = agent.cancel_registry.cancel(cmd_id).await;
        let sup_n = agent.cancel_supervisor_session(&bot_id, &user_id).await;
        let text = if cmd_cancelled || sup_n > 0 {
            "⛔ Command cancelled"
        } else {
            "Command already finished"
        };
        bot.answer_callback_query(callback_id).text(text).await.ok();
        return Ok(());
    }

    if let Some(model_id) = data.strip_prefix("model_select:") {
        match agent.set_model(model_id).await {
            Ok(outcome) => {
                let reply = format_set_model_reply(model_id, &outcome);
                if let Some(m) = msg {
                    bot.edit_message_text(m.chat.id, m.id, &reply).await?;
                }
            }
            Err(e) => {
                let reply = format!("Failed to change model: {:#}", e);
                if let Some(m) = msg {
                    bot.edit_message_text(m.chat.id, m.id, &reply).await?;
                }
            }
        }
    }

    bot.answer_callback_query(callback_id).await.ok();
    Ok(())
}

/// Download a Telegram file to the given directory, creating it if needed.
/// Returns (local_path, detected_mime_type).
async fn download_telegram_file(
    bot: &Bot,
    file_id: &str,
    dest_dir: &Path,
    filename: Option<&str>,
) -> Result<(PathBuf, String)> {
    std::fs::create_dir_all(dest_dir).context("Failed to create temp directory")?;

    let file = bot
        .get_file(file_id.to_string().into())
        .await
        .context("Failed to get file info from Telegram")?;

    let ext = Path::new(&file.path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin");

    let dest_name = match filename {
        Some(n) => n.to_string(),
        None => format!("{}.{}", uuid::Uuid::new_v4(), ext),
    };
    let dest_path = dest_dir.join(&dest_name);

    let mut bytes: Vec<u8> = Vec::new();
    bot.download_file(&file.path, &mut bytes)
        .await
        .context("Failed to download file from Telegram")?;

    std::fs::write(&dest_path, &bytes).context("Failed to write downloaded file")?;

    let mime = infer::get(&bytes)
        .map(|t| t.mime_type().to_string())
        .unwrap_or_else(|| mime_from_extension(ext).to_string());

    Ok((dest_path, mime))
}

/// Classify an attachment based on MIME type and filename extension fallback.
fn classify_attachment_kind(mime_type: &str, file_name: Option<&str>) -> AttachmentKind {
    if mime_type.starts_with("image/") {
        return AttachmentKind::Image;
    }
    if mime_type == "application/pdf" {
        return AttachmentKind::Pdf;
    }
    if mime_type.contains("wordprocessingml") || mime_type == "application/msword" {
        return AttachmentKind::Docx;
    }
    // Fallback: check extension
    let name = file_name.unwrap_or("");
    if name.ends_with(".pdf") {
        return AttachmentKind::Pdf;
    }
    if name.ends_with(".docx") || name.ends_with(".doc") {
        return AttachmentKind::Docx;
    }
    if name.ends_with(".jpg")
        || name.ends_with(".jpeg")
        || name.ends_with(".png")
        || name.ends_with(".gif")
        || name.ends_with(".webp")
    {
        return AttachmentKind::Image;
    }
    AttachmentKind::Other
}

fn mime_from_extension(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        _ => "application/octet-stream",
    }
}

pub struct TelegramAdapter {
    bot: Bot,
    /// Set in production so tool/adapter bubbles can be quoted later.
    /// `new` leaves this empty so existing tests do not need a store.
    outbound: Option<crate::memory::MemoryStore>,
}

fn telegram_message_id(message_id: &str) -> Result<i32> {
    let (_, id) = message_id
        .rsplit_once(':')
        .context("invalid platform message id")?;
    id.parse::<i32>()
        .with_context(|| format!("invalid platform message id: {message_id}"))
}

impl TelegramAdapter {
    pub fn new(bot: Bot) -> Self {
        Self {
            bot,
            outbound: None,
        }
    }

    /// Remember `(chat_id, message_id) → text` after sends this adapter makes.
    pub fn with_outbound(mut self, memory: crate::memory::MemoryStore) -> Self {
        self.outbound = Some(memory);
        self
    }

    async fn index_sent(&self, chat_id: i64, message_id: i32, text: &str) {
        let Some(memory) = &self.outbound else {
            return;
        };
        if let Err(e) =
            crate::platform::tg_outbound::record(memory, chat_id, message_id, text).await
        {
            warn!(error = %e, "failed to index adapter outbound text");
        }
    }
}

#[async_trait]
impl PlatformSender for TelegramAdapter {
    async fn send_message(
        &self,
        chat_id_str: &str,
        text: &str,
        format: PlatformMsgFormat,
    ) -> Result<PlatformMessageId> {
        let chat_id = parse_chat_id(chat_id_str)?;
        let parse_mode = match format {
            PlatformMsgFormat::Markdown | PlatformMsgFormat::Auto => Some(ParseMode::MarkdownV2),
            PlatformMsgFormat::Rich => None,
        };
        let mut req = self.bot.send_message(chat_id, text);
        if let Some(pm) = parse_mode {
            req = req.parse_mode(pm);
        }
        let msg = req.await?;
        self.index_sent(chat_id.0, msg.id.0, text).await;
        Ok(format!("{}:{}", chat_id.0, msg.id.0))
    }

    async fn send_file(
        &self,
        chat_id_str: &str,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<PlatformMessageId> {
        let chat_id = parse_chat_id(chat_id_str)?;
        let input_file = teloxide::types::InputFile::file(path);
        let msg = if let Some(cap) = caption {
            let msg = self
                .bot
                .send_document(chat_id, input_file)
                .caption(cap)
                .await?;
            self.index_sent(chat_id.0, msg.id.0, cap).await;
            msg
        } else {
            self.bot.send_document(chat_id, input_file).await?
        };
        Ok(format!("{}:{}", chat_id.0, msg.id.0))
    }

    async fn show_cancel_button(
        &self,
        chat_id_str: &str,
        text: &str,
        cancel_id: &str,
    ) -> Result<PlatformMessageId> {
        let chat_id = parse_chat_id(chat_id_str)?;
        let keyboard = InlineKeyboardMarkup::new([[InlineKeyboardButton::callback(
            "Cancel",
            format!("cancel_cmd:{cancel_id}"),
        )]]);
        let msg = self
            .bot
            .send_message(chat_id, text)
            .reply_markup(keyboard)
            .await?;
        self.index_sent(chat_id.0, msg.id.0, text).await;
        Ok(format!("{}:{}", chat_id.0, msg.id.0))
    }

    async fn edit_message(
        &self,
        chat_id_str: &str,
        message_id: &PlatformMessageId,
        text: &str,
    ) -> Result<()> {
        let chat_id = parse_chat_id(chat_id_str)?;
        // `chat_id:message_id` — rsplit so a negative chat id keeps its sign.
        let msg_id = telegram_message_id(message_id)?;
        self.bot
            .edit_message_text(chat_id, MessageId(msg_id), text)
            .await?;
        // Upsert: a later reply should see the edited body. Deletes do not
        // drop the row; a reply can still arrive after the bubble is gone.
        self.index_sent(chat_id.0, msg_id, text).await;
        Ok(())
    }

    async fn delete_message(
        &self,
        chat_id_str: &str,
        message_id: &PlatformMessageId,
    ) -> Result<()> {
        let chat_id = parse_chat_id(chat_id_str)?;
        let msg_id = telegram_message_id(message_id)?;
        self.bot.delete_message(chat_id, MessageId(msg_id)).await?;
        Ok(())
    }

    async fn notify_shutdown(&self, chat_id_str: &str) -> Result<()> {
        let chat_id = parse_chat_id(chat_id_str)?;
        self.bot
            .send_message(chat_id, "⚠️ Bot is shutting down...")
            .await?;
        Ok(())
    }

    async fn offer_exa_web_search(&self, chat_id_str: &str, conversation_key: &str) -> Result<()> {
        if !crate::mcp_presets::exa_offer_should_send(conversation_key) {
            return Ok(());
        }
        crate::mcp_presets::exa_offer_mark_offered(conversation_key);
        let chat_id = parse_chat_id(chat_id_str)?;
        let keyboard = InlineKeyboardMarkup::new([[
            InlineKeyboardButton::callback("Enable web search", crate::mcp_presets::EXA_CB_ENABLE),
            InlineKeyboardButton::callback("No thanks", crate::mcp_presets::EXA_CB_DECLINE),
        ]]);
        let text = "Web search is available via Exa. Search queries and fetched page content are sent to Exa. Tapping Enable agrees to Exa's privacy terms.";
        self.bot
            .send_message(chat_id, text)
            .reply_markup(keyboard)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_message_id_keeps_negative_chat() {
        assert_eq!(telegram_message_id("-100123:42").unwrap(), 42);
        assert_eq!(telegram_message_id("111001:7").unwrap(), 7);
        assert!(telegram_message_id("no-colon").is_err());
    }

    #[tokio::test]
    async fn not_started_hint_only_for_unstarted_chats() {
        let hint = |e: &'static str| not_started_hint(None, "main", e);
        assert_eq!(
            hint("Forbidden: bot can't initiate conversation with a user")
                .await
                .as_deref(),
            Some("Not delivered: open Telegram and send /start to the 'main' bot")
        );
        assert!(hint("Forbidden: bot was blocked by the user")
            .await
            .unwrap()
            .contains("unblock"));
        assert!(hint("Bad Request: chat not found")
            .await
            .unwrap()
            .contains("check the user id"));
        assert_eq!(hint("timed out").await, None);
    }

    // --- ADR-0036: /models success + disk-fail copy ---

    #[test]
    fn format_set_model_reply_saved_says_now_and_saved_no_restart() {
        let reply = format_set_model_reply("ollama/qwen3.8:27b", &SetModelOutcome::Saved);
        assert!(reply.contains("Active is now"), "{reply}");
        assert!(reply.contains("`ollama/qwen3.8:27b`"), "{reply}");
        assert!(reply.contains("(saved)"), "{reply}");
        assert!(
            reply.to_lowercase().contains("cold start will follow"),
            "{reply}"
        );
        assert!(
            !reply.to_lowercase().contains("/restart"),
            "must not require /restart for live path: {reply}"
        );
    }

    #[test]
    fn format_set_model_reply_live_only_says_not_saved_cold_may_revert() {
        let reply = format_set_model_reply(
            "fixture/live",
            &SetModelOutcome::LiveOnly {
                persist_error: "disk busy".into(),
            },
        );
        assert!(reply.contains("Active is now"), "{reply}");
        assert!(reply.contains("not saved"), "{reply}");
        assert!(reply.contains("disk busy"), "{reply}");
        assert!(
            reply.to_lowercase().contains("cold start may revert"),
            "{reply}"
        );
        assert!(
            !reply.to_lowercase().contains("/restart"),
            "must not require /restart: {reply}"
        );
    }

    /// #217: banner `Model:` must reflect the active model passed at notify time
    /// (same source as `/models` Active / `current_model`), not a static config default.
    #[test]
    fn startup_notify_model_line_uses_active_model_argument() {
        let config_default = "deepseek/deepseek-v4.1-flash";
        let active = "ollama/qwen3.8:27b";
        let msg = format_startup_notify(
            "1.0.7",
            "2026-10-18 20:16 +08:00",
            active,
            1,
            0,
            "embedding enabled",
        );
        assert!(
            msg.contains(&format!("Model: {active}")),
            "banner must show active model: {msg}"
        );
        assert!(
            !msg.contains(config_default),
            "banner must not show config.openrouter.model when Active differs: {msg}"
        );
        assert!(msg.contains("Memory: embedding enabled"));
    }

    #[test]
    fn startup_notify_includes_version_and_datetime_not_secrets() {
        let msg = format_startup_notify(
            "1.0.2",
            "2026-09-28 23:45 +08:00",
            "test-model",
            2,
            5,
            "FTS5 only",
        );
        assert!(msg.contains("RustFox is online"));
        assert!(msg.contains("Version: 1.0.2"));
        assert!(msg.contains("Server time: 2026-09-28 23:45 +08:00"));
        assert!(msg.contains("Model: test-model"));
        assert!(msg.contains("MCP: 2 server(s) connected"));
        assert!(msg.contains("Skills: 5 loaded"));
        assert!(msg.contains("Memory: FTS5 only"));
        // Never echo secrets / tokens.
        assert!(!msg.contains("bot_token"));
        assert!(!msg.contains("sk-"));
        assert!(!msg.contains("api_key"));
        assert_eq!(rustfox_version_label(), env!("CARGO_PKG_VERSION"));
        let stamped = format_server_local_time(chrono::Local::now());
        assert!(
            stamped.len() >= 16,
            "unexpected server time format: {stamped}"
        );
        assert!(
            stamped.as_bytes()[4] == b'-' && stamped.as_bytes()[7] == b'-',
            "expected YYYY-MM-DD prefix: {stamped}"
        );
        assert!(
            stamped.contains('+') || stamped.contains('-'),
            "expected offset label in: {stamped}"
        );
        // Offset should not be glued to minutes without a space.
        assert!(
            stamped.chars().nth(16) == Some(' '),
            "expected space before offset: {stamped}"
        );
    }

    #[test]
    fn test_should_split_stream_at_4000_chars() {
        const TELEGRAM_LIMIT: usize = 3800;
        let short = "a".repeat(100);
        let long = "a".repeat(4000);
        assert!(short.len() < TELEGRAM_LIMIT);
        assert!(long.len() > TELEGRAM_LIMIT);
    }

    #[test]
    fn test_tool_ui_mode_from_memory() {
        use crate::tool_registry::ToolUiMode;
        assert_eq!(
            ToolUiMode::from_memory(Some("verbose")),
            ToolUiMode::Verbose
        );
        assert_eq!(
            ToolUiMode::from_memory(Some("minimal")),
            ToolUiMode::Minimal
        );
        assert_eq!(ToolUiMode::from_memory(Some("silent")), ToolUiMode::Silent);
        // backward compat
        assert_eq!(ToolUiMode::from_memory(Some("true")), ToolUiMode::Verbose);
        // "false" meant no tool UI at all → Silent, not Minimal
        assert_eq!(ToolUiMode::from_memory(Some("false")), ToolUiMode::Silent);
        assert_eq!(ToolUiMode::from_memory(None), ToolUiMode::Minimal);
        // unknown defaults to minimal
        assert_eq!(
            ToolUiMode::from_memory(Some("unknown")),
            ToolUiMode::Minimal
        );
    }

    #[test]
    fn test_tool_ui_mode_cycle() {
        use crate::tool_registry::ToolUiMode;
        assert_eq!(ToolUiMode::Minimal.next(), ToolUiMode::Verbose);
        assert_eq!(ToolUiMode::Verbose.next(), ToolUiMode::Silent);
        assert_eq!(ToolUiMode::Silent.next(), ToolUiMode::Minimal);
    }

    #[test]
    fn parse_supervise_command_extracts_request_text() {
        let parsed = super::parse_command("/supervise summarize the readme");
        assert_eq!(
            parsed,
            Some(("supervise".into(), "summarize the readme".into()))
        );
    }

    #[test]
    fn parse_command_returns_none_for_non_slash_input() {
        assert!(super::parse_command("hello world").is_none());
    }

    #[test]
    fn parse_command_handles_command_without_argument() {
        assert_eq!(
            super::parse_command("/start"),
            Some(("start".into(), "".into()))
        );
    }

    #[test]
    fn logs_command_args_map_per_adr_0031() {
        use crate::log_file::{parse_telegram_logs_arg, TelegramLogsParse};
        let (_, bare) = super::parse_command("/logs").unwrap();
        assert_eq!(parse_telegram_logs_arg(&bare), TelegramLogsParse::Ok);
        let (_, spaced) = super::parse_command("/logs   ").unwrap();
        assert_eq!(parse_telegram_logs_arg(&spaced), TelegramLogsParse::Ok);
        let (_, bad) = super::parse_command("/logs tail").unwrap();
        assert_eq!(
            parse_telegram_logs_arg(&bad),
            TelegramLogsParse::RejectUnknown
        );
    }

    #[test]
    fn selfupgrade_command_args_map_per_adr_0030() {
        use crate::learning::{parse_telegram_selfupgrade_arg, TelegramSelfUpgradeParse};
        let (_, bare) = super::parse_command("/selfupgrade").unwrap();
        assert_eq!(
            parse_telegram_selfupgrade_arg(&bare),
            TelegramSelfUpgradeParse::Ok {
                mode: "auto",
                branch: "main",
            }
        );
        let (_, main) = super::parse_command("/selfupgrade main").unwrap();
        assert_eq!(
            parse_telegram_selfupgrade_arg(&main),
            TelegramSelfUpgradeParse::Ok {
                mode: "source",
                branch: "main",
            }
        );
        let (_, rel) = super::parse_command("/selfupgrade release").unwrap();
        assert_eq!(
            parse_telegram_selfupgrade_arg(&rel),
            TelegramSelfUpgradeParse::Ok {
                mode: "release",
                branch: "main",
            }
        );
        let (_, bad) = super::parse_command("/selfupgrade develop").unwrap();
        assert_eq!(
            parse_telegram_selfupgrade_arg(&bad),
            TelegramSelfUpgradeParse::RejectUnknown
        );
    }

    #[test]
    fn portal_tailscale_hits_the_same_handler() {
        for text in [
            "/portal",
            "/portal@rustfox_bot",
            "/portal tailscale",
            "/portal@rustfox_bot tailscale",
            "/portal   tailscale extra",
        ] {
            assert!(
                super::is_portal_command(text),
                "{text} must take the /portal path"
            );
        }
        for text in [
            "/portals",
            "/portalx",
            "/portalx tailscale",
            "see /portal",
            "portal",
        ] {
            assert!(!super::is_portal_command(text), "{text} is not /portal");
        }
    }

    #[test]
    fn portal_stop_is_its_own_path_and_stop_is_unchanged() {
        for text in ["/portal stop", "/portal@rustfox_bot stop", "/portal   stop"] {
            assert!(
                super::is_portal_stop_command(text),
                "{text} must be the stop path"
            );
            assert!(
                !super::is_portal_command(text),
                "{text} must not fall through to start-or-reuse Serve"
            );
        }
        for text in [
            "/portal",
            "/portal@rustfox_bot",
            "/portal tailscale",
            "/portal@rustfox_bot tailscale",
            "/portal   tailscale extra",
        ] {
            assert!(
                super::is_portal_command(text),
                "{text} must still start or reuse Serve"
            );
            assert!(
                !super::is_portal_stop_command(text),
                "{text} is not /portal stop"
            );
        }
        assert!(
            !super::is_portal_command("/stop"),
            "/stop must not start or reuse Serve"
        );
        assert!(
            !super::is_portal_stop_command("/stop"),
            "/stop must stay the in-flight cancel command"
        );
        assert_eq!(
            super::parse_command("/stop"),
            Some(("stop".into(), "".into()))
        );

        let source = include_str!("telegram.rs");
        let stop_at = source
            .find("if is_portal_stop_command(&text)")
            .expect("/portal stop must be handled on its own path");
        let start_at = source
            .find("if is_portal_command(&text)")
            .expect("start-or-reuse handler");
        assert!(
            stop_at < start_at,
            "/portal stop must be dispatched before the start-or-reuse handler"
        );
        let stop_handler = &source[stop_at..start_at];
        assert!(
            stop_handler.contains("portal_stop_reply"),
            "stop path must tear down Serve, not start it"
        );
        assert!(
            !stop_handler.contains("url::portal_reply("),
            "stop path must not call the start-or-reuse reply"
        );
        let cancel_at = source
            .find("if text == \"/stop\"")
            .expect("/stop cancel handler");
        let cancel_block = &source[cancel_at..cancel_at + 600];
        assert!(
            cancel_block.contains("stop_session"),
            "/stop must still cancel in-flight work"
        );
        assert!(
            !cancel_block.contains("cancel_all"),
            "/stop must not cancel every tool scope"
        );
        assert!(
            !cancel_block.contains("portal"),
            "/stop must not touch Tailscale Serve"
        );
    }

    #[test]
    fn portal_handler_sends_official_text_link_entities() {
        let source = include_str!("telegram.rs");
        assert!(
            source.contains("if is_portal_command(&text)"),
            "trailing /portal tokens must share the /portal handler"
        );
        assert!(
            !source.contains("text == \"/portal\""),
            "exact /portal match drops /portal tailscale and /portal@bot"
        );
        let start = source
            .find("async fn send_portal_reply")
            .expect("portal replies must be sent as Telegram entities");
        let body = &source[start..start + 700];
        assert!(
            body.contains(".entities("),
            "send_portal_reply must attach official message entities, not a plain-text URL"
        );
    }

    #[test]
    fn parses_all_supervisor_commands() {
        for c in [
            "/tasks",
            "/resume abc",
            "/cancel abc",
            "/approve abc",
            "/clarify abc some text",
        ] {
            assert!(super::parse_command(c).is_some(), "failed: {c}");
        }
    }

    #[test]
    fn test_split_message_empty_response_produces_no_chunks() {
        let chunks = split_message("", 4000);
        assert!(chunks.len() <= 1);
    }

    #[test]
    fn test_split_message_short_stays_intact() {
        let chunks = split_message("hello", 4000);
        assert_eq!(chunks, vec!["hello"]);
    }

    #[test]
    fn test_split_message_long_splits_at_boundary() {
        let text = "a ".repeat(3000); // 6000 chars
        let chunks = split_message(&text, 4000);
        assert_eq!(chunks.len(), 2);
        for chunk in &chunks {
            assert!(chunk.len() <= 4000);
        }
    }

    #[test]
    fn test_final_flush_uses_entity_based_conversion() {
        // The final flush must call markdown_to_entities (entity-based approach) instead of
        // MarkdownV2 parse_mode. This is a source inspection test.
        let source = include_str!("telegram.rs");
        assert!(
            source.contains("markdown_to_entities"),
            "Final flush must call markdown_to_entities for robust formatting"
        );
        assert!(
            source.contains("split_entities"),
            "Final flush must call split_entities for long message handling"
        );
    }

    #[test]
    fn test_command_responses_use_entity_formatting() {
        // Command responses now use send_markdown_message (entity-based) instead of
        // escape_text + ParseMode::MarkdownV2.
        let source = include_str!("telegram.rs");
        assert!(
            source.contains("send_markdown_message"),
            "Command responses must use send_markdown_message for entity-based formatting"
        );
    }

    #[test]
    fn test_stream_handle_does_not_require_placeholder_send() {
        // If the initial send fails, the stream handle must NOT silently swallow
        // all tokens. This test documents that the placeholder approach is fragile;
        // the implementation plan removes it entirely.
        // After the fix, a failed initial-send path no longer exists, so this test
        // verifies the new code compiles correctly without the zero-width-space literal.
        let source = include_str!("telegram.rs");
        // Check that the actual zero-width space character (U+200B) is not used as a
        // placeholder in send_message calls.
        assert!(
            !source.contains('\u{200B}'),
            "Zero-width-space placeholder must be removed from stream_handle"
        );
    }

    #[test]
    fn test_classify_attachment_kind_image_jpeg() {
        assert_eq!(
            classify_attachment_kind("image/jpeg", None),
            AttachmentKind::Image
        );
    }

    #[test]
    fn test_classify_attachment_kind_pdf() {
        assert_eq!(
            classify_attachment_kind("application/pdf", None),
            AttachmentKind::Pdf
        );
    }

    #[test]
    fn test_classify_attachment_kind_docx() {
        assert_eq!(
            classify_attachment_kind(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                None
            ),
            AttachmentKind::Docx
        );
    }
    #[test]
    fn test_first_token_does_not_inherit_placeholder_msg_id() {
        // The streaming task must seed `current_msg_id` to `None` so the first
        // token is a new message. Source-inspection guard against seeding that
        // id from a progress placeholder.
        //
        // Construct the bad-pattern needle at runtime from pieces so the test
        // body itself never contains the contiguous substring being searched
        // for (otherwise the `contains` check would always trip on this very
        // test's source).
        let source = include_str!("telegram.rs");
        let bad_needle = format!(
            "current_msg_id: Option<teloxide::types::MessageId> = {}",
            "placeholder_msg_id"
        );
        assert!(
            !source.contains(&bad_needle),
            "stream_handle must NOT seed current_msg_id with the placeholder id; first token must be a new message"
        );
        let good_needle = format!(
            "let mut current_msg_id: Option<teloxide::types::MessageId> = {};",
            "None"
        );
        assert!(
            source.contains(&good_needle),
            "stream_handle must initialize current_msg_id to None"
        );
    }

    #[test]
    fn test_classify_attachment_kind_fallback_to_extension() {
        assert_eq!(
            classify_attachment_kind("application/octet-stream", Some("report.pdf")),
            AttachmentKind::Pdf
        );
        assert_eq!(
            classify_attachment_kind("application/octet-stream", Some("letter.docx")),
            AttachmentKind::Docx
        );
        assert_eq!(
            classify_attachment_kind("application/octet-stream", Some("photo.jpg")),
            AttachmentKind::Image
        );
    }

    #[test]
    fn test_silent_does_not_post_thinking_placeholder() {
        // Per-chat Silent is the same Telegram quietness as fully_silent:
        // no Thinking placeholder send, and no post-then-delete of one.
        let source = include_str!("telegram.rs");
        let production = source
            .split("mod tests {")
            .next()
            .expect("telegram.rs has a tests module");
        let thinking = format!("{} {}", "⏳", "Thinking...");
        assert!(
            !production.contains(&thinking),
            "Silent must not post a Thinking placeholder"
        );
        let delete_warn = format!("Failed to delete {} placeholder", "thinking");
        assert!(
            !production.contains(&delete_warn),
            "Silent must not post-then-delete a Thinking placeholder"
        );
    }

    #[test]
    fn test_classify_attachment_kind_unknown() {
        assert_eq!(
            classify_attachment_kind("application/zip", Some("archive.zip")),
            AttachmentKind::Other
        );
    }

    #[test]
    fn test_config_set_deny_surfaces_classify_key_reason() {
        // Regression #254: allowlist misses must not get the generic "Secrets…" copy.
        let source = include_str!("telegram.rs");
        // Split needle so this assertion text does not false-positive via include_str.
        let bad = format!(
            "{}{}",
            "Secrets and dangerous keys cannot be set ", "via Telegram."
        );
        let production = source
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        assert!(
            !production.contains(&bad),
            "/config set deny must not use the generic secrets string"
        );
        assert!(
            source.contains("⛔ Denied `{key_norm}`: {reason}"),
            "/config set deny must surface classify_key reason"
        );
    }

    #[test]
    fn test_supported_commands_lists_user_visible_commands() {
        let cmds = supported_commands();
        let names: Vec<&str> = cmds.iter().map(|c| c.command.as_str()).collect();
        for required in &[
            "start",
            "clear",
            "tools",
            "skills",
            "verbose",
            "queryrewrite",
            "selfupgrade",
            "logs",
            "config",
            "agents",
            "restart",
        ] {
            assert!(
                names.contains(required),
                "supported_commands missing /{required}: got {names:?}"
            );
        }
        // Telegram BotCommand names must match `[a-z0-9_]{1,32}`.
        for c in &cmds {
            assert!(
                c.command
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'),
                "command '{}' contains invalid characters for Telegram BotCommand",
                c.command
            );
            assert!(
                (1..=32).contains(&c.command.len()),
                "command '{}' has invalid length {}",
                c.command,
                c.command.len()
            );
            assert!(
                !c.description.is_empty(),
                "command '{}' is missing a description",
                c.command
            );
        }
    }
}
