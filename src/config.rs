use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Harden a config-file path before filesystem access.
///
/// 1. Reject lexical `..` components (and the literal `".."` substring) so a
///    portal-adjacent `PathBuf` cannot walk out of its directory.
/// 2. Canonicalize the path (resolves symlinks).
/// 3. Require the canonical path to stay under the canonical parent directory
///    (or under the process CWD when the input has no parent). This matches
///    the CodeQL-recommended normalize + `starts_with` containment check and
///    blocks symlink escapes such as `config.toml` → `/etc/passwd`.
///
/// The portal never lets HTTP bodies set this path — it is boot-resolved in
/// `main` and stored on `PortalState` — but containment here still clears the
/// `Config::load` sink and defends against a future regression.
pub fn sanitize_config_path(path: &Path) -> Result<PathBuf> {
    use std::path::Component;

    if path.as_os_str().is_empty() {
        anyhow::bail!("config path is empty");
    }

    let as_str = path.to_string_lossy();
    if as_str.contains("..") || path.components().any(|c| matches!(c, Component::ParentDir)) {
        anyhow::bail!("config path must not contain '..': {}", path.display());
    }

    let canon = path.canonicalize().with_context(|| {
        format!(
            "Failed to resolve config path (does the file exist?): {}",
            path.display()
        )
    })?;

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let base = match parent {
        Some(p) => p.canonicalize().with_context(|| {
            format!("Failed to resolve config parent directory: {}", p.display())
        })?,
        None => std::env::current_dir()
            .context("Failed to resolve current directory for config path containment")?,
    };

    if !canon.starts_with(&base) {
        anyhow::bail!(
            "config path escapes its parent directory: {} (resolved {})",
            path.display(),
            canon.display()
        );
    }

    Ok(canon)
}

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    /// Legacy single-bot Telegram section. Optional in TOML when `[[bots]]`
    /// is used; after [`Self::normalize_bots`] always populated from either
    /// `[telegram]` or the first `[[bots]]` entry so existing callers
    /// (`main.rs`, portal) keep working without a dispatcher rewrite.
    #[serde(default)]
    pub telegram: TelegramConfig,
    /// Canonical bot list (multi-bot design §2 / §6). Populated by
    /// [`Self::normalize_bots`] from `[[bots]]` or a synthesized default from
    /// `[telegram]`. Prefer this over `telegram` for new multi-bot code.
    #[serde(default)]
    pub bots: Vec<BotConfig>,
    /// Legacy OpenRouter table. Optional when another provider is Active (#432).
    #[serde(default)]
    pub openrouter: OpenRouterConfig,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default = "default_memory_config")]
    pub memory: MemoryConfig,
    #[serde(default = "default_skills_config")]
    pub skills: SkillsConfig,
    #[serde(default = "default_agents_config")]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub general: Option<GeneralConfig>,
    #[serde(default = "default_agent_config")]
    pub agent: AgentConfig,
    pub embedding: Option<EmbeddingApiConfig>,
    #[serde(default)]
    pub langsmith: Option<LangSmithConfig>,
    #[serde(default = "default_ocr_config")]
    pub ocr: OcrConfig,
    #[serde(default = "default_learning_config")]
    pub learning: LearningConfig,
    #[serde(default)]
    pub supervisor: SupervisorConfig,
    #[serde(default)]
    pub subagents: SubagentsConfig,
    /// Explicit provider sections (multi-provider mode). Optional —
    /// when empty, `build_providers()` synthesizes a single OpenRouter
    /// provider from the legacy `[openrouter]` section.
    #[serde(default)]
    pub provider: Vec<ProviderSection>,
    /// Boot Active provider name (ADR-0035 / #233). When set, must match a
    /// configured provider (`[[provider]]` name or legacy synthesized
    /// `"openrouter"`). Missing → compat `providers[0]`. Unknown → fail boot.
    #[serde(default)]
    pub default_provider: Option<String>,
    /// Fallback chain — additional provider/model names tried when
    /// the primary call fails.
    #[serde(default)]
    pub fallback: FallbackConfig,
    /// Model routing lanes (ADR-0080). Absent = Active model everywhere.
    #[serde(default)]
    pub routing: crate::routing::RoutingConfig,

    /// Opt-in embedded web portal (ADR 0004). Absent section = disabled.
    #[serde(default)]
    pub portal: PortalConfig,
    /// Opt-in device WebSocket adapter (ADR-0056). Absent section = disabled.
    /// Shares [`PortalConfig`] bind and port. Paths `/api/device/v1/ws` and
    /// `/api/device/v1/audio` (ADR-0056, ADR-0066).
    #[serde(default)]
    pub device_ws: DeviceWsConfig,
    /// Scheduled-run wall-clock timeout (ADR-0024 / #175).
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    /// SwitchBot Open API (ADR-0057). Absent section = off.
    /// Token and secret are `secret:` or advanced `env:` refs, never plaintext.
    #[serde(default)]
    pub switchbot: SwitchBotConfig,
    /// Telegram Cantonese voice (ADR-0058). Absent section = local SenseVoice,
    /// cloud STT off, TTS off.
    #[serde(default)]
    pub voice: crate::asr::VoiceConfig,
    /// Absolute home root resolved at load time (not read from TOML).
    #[serde(skip)]
    pub resolved_home: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SupervisorConfig {
    #[serde(default = "default_autonomy_mode")]
    pub default_autonomy_mode: String,
    #[serde(default)]
    pub artifacts_dir: std::path::PathBuf,
    #[serde(default)]
    pub risk: RiskThresholdsConfig,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            default_autonomy_mode: default_autonomy_mode(),
            artifacts_dir: default_artifacts_dir(),
            risk: RiskThresholdsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SubagentsConfig {
    /// Default tool whitelist for ad-hoc subagents.
    /// When None, defaults to sandbox tools only (read_file, write_file, list_files, execute_command).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tools: Option<Vec<String>>,
}

/// Scheduled job runner bounds (ADR-0024, lane wait #450). Single-consumer
/// runner; no concurrent runners in this slice.
#[derive(Debug, Deserialize, Clone)]
pub struct SchedulerConfig {
    /// Wall-clock timeout in seconds for one scheduled agent call.
    /// Default 900 (15 min). `0` is refused and treated as the default (no
    /// unbound path). Values `1..=59` are rejected at config load.
    #[serde(default = "default_run_timeout_secs")]
    pub run_timeout_secs: u64,
    /// Max seconds a scheduled job waits for the lane before it is skipped.
    /// Default 1800 (30 min). `0` uses that default (no unbounded wait).
    /// Does not preempt an interactive turn (#450).
    #[serde(default = "default_lane_wait_timeout_secs")]
    pub lane_wait_timeout_secs: u64,
}

fn default_run_timeout_secs() -> u64 {
    900
}

fn default_lane_wait_timeout_secs() -> u64 {
    1800
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            run_timeout_secs: default_run_timeout_secs(),
            lane_wait_timeout_secs: default_lane_wait_timeout_secs(),
        }
    }
}

/// SwitchBot Open API connector (ADR-0057).
///
/// `api_token` and `api_secret` hold `secret:` refs (Portal Settings) or
/// advanced `env:NAME` refs. Plaintext in this file is refused at call time.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SwitchBotConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub api_token: Option<String>,
    #[serde(default)]
    pub api_secret: Option<String>,
}

impl SchedulerConfig {
    /// Normalize / validate after deserialize.
    /// - `0` → default 900 (refuse unbound)
    /// - `1..=59` → hard error (floor is 60)
    pub fn normalize(&mut self) -> Result<()> {
        if self.run_timeout_secs == 0 {
            self.run_timeout_secs = default_run_timeout_secs();
        } else if self.run_timeout_secs < 60 {
            anyhow::bail!(
                "scheduler.run_timeout_secs must be 0 (use default {}) or >= 60; got {}",
                default_run_timeout_secs(),
                self.run_timeout_secs
            );
        }
        if self.lane_wait_timeout_secs == 0 {
            self.lane_wait_timeout_secs = default_lane_wait_timeout_secs();
        }
        Ok(())
    }
}

/// Risk-threshold gates that govern when the supervisor may auto-execute a
/// task vs. require explicit user approval.
///
/// Defaults preserve the M1–M6 behavior (Medium-risk tasks auto-execute);
/// flip individual fields in `config.toml` to tighten the gate.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct RiskThresholdsConfig {
    #[serde(default)]
    pub require_approval_for_low: bool,
    #[serde(default)]
    pub require_approval_for_medium: bool,
    /// When `true`, only Low-risk tasks may auto-execute; Medium escalates to
    /// `RequireApproval`. Defaults to `false` to stay backward-compatible
    /// with the M1–M6 policy where Medium-risk tasks auto-execute.
    #[serde(default)]
    pub auto_execute_only_low: bool,
}

fn default_autonomy_mode() -> String {
    "standard".to_string()
}

fn default_artifacts_dir() -> std::path::PathBuf {
    std::path::PathBuf::new()
}

#[derive(Debug, Deserialize, Clone)]
pub struct EmbeddingApiConfig {
    pub api_key: String,
    #[serde(default = "default_embedding_base_url")]
    pub base_url: String,
    #[serde(default = "default_embedding_model")]
    pub model: String,
    #[serde(default = "default_embedding_dimensions")]
    pub dimensions: usize,
}

/// Opt-in embedded web portal settings (ADR 0004).
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct PortalConfig {
    /// Master switch; the portal server only starts when true.
    pub enabled: bool,
    /// TCP port for the portal HTTP server.
    pub port: u16,
    /// Bind address — keep loopback/private-network only (ADR 0006 security note).
    pub bind: String,
    /// Optional plaintext portal token (dev convenience). Prefer token_sha256.
    pub token: Option<String>,
    /// SHA-256 hex of the portal token (preferred; safe to store in config).
    pub token_sha256: Option<String>,
    /// Identity used for web chat conversations in memory (ADR 0005).
    pub user_name: String,
}

impl Default for PortalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8090,
            bind: "127.0.0.1".to_string(),
            token: None,
            token_sha256: None,
            user_name: "web".to_string(),
        }
    }
}

/// Opt-in device WebSocket (ADR-0056). Default off.
///
/// Bind address and port always come from [`PortalConfig`]. When this is on
/// and the portal UI is off, the process still binds that address and serves
/// only the device API. Bare public HTTP is not a supported deployment; put
/// TLS on a reverse proxy and keep the listener on loopback, Tailscale, or a LAN.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(default)]
pub struct DeviceWsConfig {
    /// Master switch. The socket is not mounted when false.
    pub enabled: bool,
}

/// Legacy `[telegram]` section (single-bot installs).
///
/// Prefer [`BotConfig`] / `Config::bots` for multi-bot; this type remains the
/// shim surface for existing single-bot callers.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct TelegramConfig {
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub allowed_user_ids: Vec<u64>,
    /// Optional Telegram Bot API root (default `https://api.telegram.org`).
    /// Trailing slash optional. Applied to teloxide `Bot::set_api_url` at boot
    /// and inherited by `rich_sender` via `bot.api_url()` (sendRichMessage).
    /// Use for local Bot API servers or QA wiremock — never put secrets here.
    #[serde(default)]
    pub api_base_url: Option<String>,
}

/// One Telegram bot ↔ persona binding (`[[bots]]` table array).
///
/// Shared install-wide sections (`sandbox`, `skills`, `mcp_servers`, …) stay
/// top-level on [`Config`] — not per-bot.
#[derive(Debug, Deserialize, Clone)]
pub struct BotConfig {
    /// Stable key for memory / invoke target (unique across `bots`).
    pub id: String,
    /// BotFather token (unique across `bots`).
    pub bot_token: String,
    #[serde(default)]
    pub allowed_user_ids: Vec<u64>,
    /// Maps to `agents/<persona>/` or soul profile. Defaults to `"main"`.
    #[serde(default = "default_bot_persona")]
    pub persona: String,
    /// Optional per-bot system prompt file (relative paths resolve under home).
    #[serde(default)]
    pub system_prompt_file: Option<PathBuf>,
    /// Optional per-bot default model override.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional per-bot tool whitelist.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Opt-in: this bot's Telegram turns post no tool-call UI at all
    /// (no in-progress Working bubble, no completed tool bubble, no raw
    /// `Running:` line). Default `false` keeps today's silent: completed
    /// tool messages are removed, and Working / Running may still appear
    /// while a tool runs. Belongs to the speaking bot — not the setup
    /// wizard, and not a per-chat `/verbose` override.
    #[serde(default)]
    pub fully_silent: bool,
}

fn default_bot_persona() -> String {
    "main".to_string()
}

/// Resolve the Telegram Bot API root from config (trimmed, no trailing slash).
pub fn telegram_api_base_url(configured: Option<&str>) -> String {
    configured
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| crate::utils::rich_sender::DEFAULT_API_BASE.to_string())
}

#[derive(Debug, Deserialize, Clone)]
pub struct OpenRouterConfig {
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
    /// Optional file holding the system prompt (ADR 0011 R7). Relative paths
    /// resolve under `RUSTFOX_HOME`. Precedence: file > inline
    /// `system_prompt` > built-in default. Edits go through the portal soul
    /// writer, never through the TOML round-trip (which would kill comments).
    #[serde(default)]
    pub system_prompt_file: Option<PathBuf>,
    /// Whether the configured model supports vision (image inputs).
    /// When true, images are sent as base64-encoded content parts.
    /// When false, OCR is used to extract text from images.
    #[serde(default)]
    pub supports_vision: bool,
    /// Optional reasoning/thinking effort for this provider's model.
    /// `think = "low"` (also `"medium"` / `"high"` / `"xhigh"`) or
    /// `think = false` to turn thinking off. Unset sends nothing, keeping
    /// the model's own default (some local models default to very deep
    /// thinking, which makes every agent iteration slow).
    #[serde(default)]
    pub think: Option<ThinkLevel>,
}

impl Default for OpenRouterConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: default_model(),
            base_url: default_base_url(),
            max_tokens: default_max_tokens(),
            system_prompt: default_system_prompt(),
            system_prompt_file: None,
            supports_vision: false,
            think: None,
        }
    }
}

/// Which layer supplied the effective system prompt (ADR 0011 R7).
#[derive(Debug, Clone, PartialEq)]
pub enum SystemPromptSource {
    /// Read from the `system_prompt_file` pointer (wins).
    File(PathBuf),
    /// Inline `[openrouter] system_prompt`.
    Inline,
    /// The compiled-in default.
    Builtin,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub enum ProviderType {
    #[serde(rename = "openrouter")]
    OpenRouter,
    #[serde(rename = "openai_compatible")]
    OpenAICompatible,
    #[serde(rename = "ollama")]
    Ollama,
    /// OpenCode Go Active peer when base_url + api_key set (ADR-0043 / #267);
    /// otherwise detect-only (typed error, no silent hop).
    #[serde(rename = "opencode")]
    OpenCode,
    /// xAI Active peer (ADR-0044 / #266): direct `https://api.x.ai/v1` OpenAI-compat.
    #[serde(rename = "xai")]
    Xai,
}

#[allow(clippy::derivable_impls)]
impl Default for ProviderType {
    fn default() -> Self {
        Self::OpenRouter
    }
}

/// Reasoning/thinking effort for a provider's model.
///
/// Config spelling mirrors Ollama's `think` (`think = "low"` or
/// `think = false`). On the wire RustFox talks OpenAI-compatible
/// chat/completions to every provider, where the honoured field is
/// `reasoning_effort` — Ollama's `/v1` endpoint ignores a literal `think`
/// key (verified against Ollama 0.40.25 + muse-glimmer-1.5: `think:"low"`
/// left the model at its xhigh default, `reasoning_effort:"low"` did not).
/// Unset (`None`) sends nothing, preserving each model's own default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkLevel {
    Off,
    Low,
    Medium,
    High,
    XHigh,
}

impl ThinkLevel {
    /// Value sent as OpenAI-compatible `reasoning_effort`.
    pub fn as_reasoning_effort(&self) -> &'static str {
        match self {
            ThinkLevel::Off => "none",
            ThinkLevel::Low => "low",
            ThinkLevel::Medium => "medium",
            ThinkLevel::High => "high",
            ThinkLevel::XHigh => "xhigh",
        }
    }

    /// Canonical config spelling (`"off"` for the boolean `false` form).
    pub fn as_config_str(&self) -> &'static str {
        match self {
            ThinkLevel::Off => "off",
            ThinkLevel::Low => "low",
            ThinkLevel::Medium => "medium",
            ThinkLevel::High => "high",
            ThinkLevel::XHigh => "xhigh",
        }
    }

    /// Parse the `/config set provider.<name>.think <value>` spelling.
    /// `default`/`unset` mean "remove the key" and return `Ok(None)`.
    pub fn parse_config_value(raw: &str) -> Result<Option<ThinkLevel>, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" | "unset" | "none-set" => Ok(None),
            "off" | "false" | "none" | "no" => Ok(Some(ThinkLevel::Off)),
            "low" => Ok(Some(ThinkLevel::Low)),
            "medium" | "med" => Ok(Some(ThinkLevel::Medium)),
            "high" => Ok(Some(ThinkLevel::High)),
            "xhigh" | "x-high" | "extra-high" => Ok(Some(ThinkLevel::XHigh)),
            other => Err(format!(
                "think must be one of: low, medium, high, xhigh, off (or default to unset); got `{other}`"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for ThinkLevel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Bool(bool),
            Str(String),
        }
        match Raw::deserialize(deserializer)? {
            // think = false turns thinking off. think = true is ambiguous
            // (which level?), so reject it instead of guessing a level.
            Raw::Bool(false) => Ok(ThinkLevel::Off),
            Raw::Bool(true) => Err(serde::de::Error::custom(
                "think = true is ambiguous; use think = \"low\" | \"medium\" | \"high\" | \"xhigh\", or omit think for the model default",
            )),
            Raw::Str(s) => match ThinkLevel::parse_config_value(&s) {
                Ok(Some(level)) => Ok(level),
                Ok(None) => Err(serde::de::Error::custom(
                    "think = \"default\" is not a level; omit think for the model default",
                )),
                Err(msg) => Err(serde::de::Error::custom(msg)),
            },
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderSection {
    pub name: String,
    #[serde(rename = "type")]
    pub provider_type: ProviderType,
    /// Unused for `opencode` (CLI probe); required for HTTP providers.
    #[serde(default)]
    pub base_url: String,
    pub api_key: Option<String>,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default)]
    pub discover_models: bool,
    #[serde(default = "default_context_window")]
    pub context_window: usize,
    /// Optional reasoning/thinking effort (`think = "low"` … `think = false`).
    /// Unset sends nothing and keeps the model's own default. See
    /// [`ThinkLevel`].
    #[serde(default)]
    pub think: Option<ThinkLevel>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FallbackConfig {
    #[serde(default)]
    pub chain: Vec<String>,
    /// ADR-0080 M5: seconds a quota/credit-dead fallback entry is skipped.
    /// Default 1800 (30 min); 0 disables cooldown.
    #[serde(default = "default_fallback_cooldown_secs")]
    pub cooldown_secs: u64,
}

fn default_fallback_cooldown_secs() -> u64 {
    1800
}

#[derive(Debug, Deserialize, Clone)]
pub struct OcrConfig {
    /// Directory where OCR model files are cached.
    /// Models are downloaded automatically on first OCR use.
    #[serde(default = "default_ocr_model_dir")]
    pub model_dir: std::path::PathBuf,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct SandboxConfig {
    #[serde(default)]
    pub allowed_directory: PathBuf,
    /// Command confinement (ADR-0025). Missing ⇒ trusted (upgrade / hand-written).
    /// Values: `"sandbox"` | `"trusted"`.
    #[serde(default)]
    pub mode: crate::sandbox::SandboxMode,
    /// Named secrets from SecretStore injected into `execute_command` child env
    /// (Slice 3). Missing names create a pending claim + Telegram notify.
    #[serde(default)]
    pub secret_env: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct McpServerConfig {
    pub name: String,
    /// When `false`, the server is skipped at connect time (Telegram `/config`
    /// can toggle `mcp.<name>.enabled`). Defaults to `true`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Command to run for stdio-based MCP servers (e.g. "uvx", "npx").
    /// Required for stdio servers; omit for HTTP servers.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// URL for HTTP-based MCP servers using the Streamable HTTP transport.
    /// Required for HTTP servers; omit for stdio servers.
    /// Do not put credentials in the URL (they would be logged). Use
    /// `auth_token` / `headers` with `secret:NAME` or `env:NAME` (ADR-0041).
    #[serde(default)]
    pub url: Option<String>,
    /// Bearer token sent in the `Authorization` header for HTTP servers.
    /// Used with `url`; ignored for stdio servers.
    /// Prefer `secret:NAME` (SecretStore) or `env:NAME` (process env); plaintext
    /// is migrate-and-scrubbed on load (ADR-0041).
    #[serde(default)]
    pub auth_token: Option<String>,
    /// Extra HTTP headers for Streamable HTTP connect (ADR-0041).
    /// Values that are credentials use `secret:NAME` / `env:NAME`.
    /// Exa's `x-api-key` lives here on the Exa preset (never Bearer).
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// Exa privacy consent timestamp (Unix seconds). Unset ⇒ Exa must not connect
    /// (ADR-0023 / ADR-0041). Ignored for non-Exa servers.
    #[serde(default)]
    pub privacy_accepted_at: Option<i64>,
    /// OAuth 2.0 refresh token for long-lived connections.
    /// When set, the bot will automatically exchange this for a new `auth_token`
    /// before the current one expires and persist the updated token to `config.toml`.
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Unix timestamp (seconds since epoch) at which the current `auth_token`
    /// expires.  Derived from the `expires_in` field of the token response.
    #[serde(default)]
    pub token_expires_at: Option<i64>,
    /// OAuth 2.0 token endpoint used for refresh-token exchanges.
    #[serde(default)]
    pub token_endpoint: Option<String>,
    /// OAuth 2.0 client ID used when authenticating refresh-token requests.
    #[serde(default)]
    pub oauth_client_id: Option<String>,
    /// OAuth 2.0 client secret (if applicable) used alongside `oauth_client_id`.
    #[serde(default)]
    pub oauth_client_secret: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MemoryConfig {
    #[serde(default)]
    pub database_path: PathBuf,
    #[serde(default = "default_rag_limit")]
    pub rag_limit: usize,
    #[serde(default = "default_max_raw_messages")]
    pub max_raw_messages: usize,
    #[serde(default = "default_summarize_threshold")]
    #[allow(dead_code)]
    pub summarize_threshold: usize,
    #[serde(default = "default_summarize_cron")]
    #[allow(dead_code)]
    pub summarize_cron: String,
    /// When `true`, an LLM call rewrites ambiguous follow-up questions into
    /// self-contained search queries before the RAG vector search.
    /// Defaults to `false` to avoid the extra LLM round-trip.
    /// Can be toggled per-user at runtime via the `/query-rewrite` command.
    #[serde(default)]
    pub query_rewriter_enabled: bool,
    /// RRF (Reciprocal Rank Fusion) parameter `k` — the rank offset used to
    /// smooth the combined score from full-text and vector search results.
    #[serde(default = "default_rrf_k")]
    pub rrf_k: f64,
    /// Weight assigned to the full-text search (FTS) rank in RRF scoring.
    /// Must be between 0.0 and 1.0.  The vector weight is derived from the
    /// configured `rrf_weight_vec`.
    #[serde(default = "default_rrf_weight_fts")]
    pub rrf_weight_fts: f64,
    /// Weight assigned to the vector-search rank in RRF scoring.
    /// Must be between 0.0 and 1.0.  The FTS weight is derived from the
    /// configured `rrf_weight_fts`.
    #[serde(default = "default_rrf_weight_vec")]
    pub rrf_weight_vec: f64,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            database_path: PathBuf::new(),
            rag_limit: default_rag_limit(),
            max_raw_messages: default_max_raw_messages(),
            summarize_threshold: default_summarize_threshold(),
            summarize_cron: default_summarize_cron(),
            query_rewriter_enabled: false,
            rrf_k: default_rrf_k(),
            rrf_weight_fts: default_rrf_weight_fts(),
            rrf_weight_vec: default_rrf_weight_vec(),
        }
    }
}

fn default_rrf_k() -> f64 {
    60.0
}

fn default_rrf_weight_fts() -> f64 {
    0.5
}

fn default_rrf_weight_vec() -> f64 {
    0.5
}

#[derive(Debug, Deserialize, Clone)]
pub struct SkillsConfig {
    #[serde(default)]
    pub directory: PathBuf,
}

#[derive(Debug, Deserialize, Clone)]
pub struct AgentsConfig {
    #[serde(default)]
    pub directory: PathBuf,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct GeneralConfig {
    /// Optional location string injected into the system prompt (e.g. "Tokyo, Japan")
    #[serde(default)]
    pub location: Option<String>,
    /// Optional absolute path overriding the default `~/.rustfox` home root.
    #[serde(default)]
    pub home: Option<PathBuf>,
    /// Optional IANA timezone override for schedules (ADR-0022 / #166).
    /// e.g. "Asia/Hong_Kong". Invalid names fail startup.
    #[serde(default)]
    pub timezone: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct AgentConfig {
    #[serde(default = "default_max_iterations")]
    pub max_iterations: u32,
    #[serde(default = "default_empty_response_retry_limit")]
    pub empty_response_retry_limit: u32,
    #[serde(default = "default_parse_retry_limit")]
    pub parse_retry_limit: u32,
    /// Retries when a provider answers 429/5xx (honouring `Retry-After`).
    #[serde(default = "default_rate_limit_retry_limit")]
    pub rate_limit_retry_limit: u32,
    /// Per-request HTTP timeout for LLM calls (seconds). Soft hang safety net
    /// (#231); 0 → default. Does not replace agent-loop progress gates.
    #[serde(default = "default_llm_request_timeout_secs")]
    pub llm_request_timeout_secs: u64,
    #[serde(default)]
    pub loop_detection: LoopDetectionConfig,
    /// Per-run cap on dispatches to the same subagent (#468). Counts every
    /// `invoke_agent` and every `spawn_agents` child by agent name within
    /// one agent-loop run; further dispatches get a tool error so the model
    /// can change strategy. 0 disables the cap.
    #[serde(default = "default_max_dispatches_per_subagent")]
    pub max_dispatches_per_subagent: u32,
}

/// Tunables for the agentic-loop repetition detector. When `enabled` is true
/// and the model emits the same tool call (same tool name + identical
/// arguments) at least `threshold` times within a sliding window, the loop
/// detector surfaces a `LoopDetected` event to the agent loop so the user
/// can be notified and choose to break the cycle.
#[derive(Debug, Deserialize, Clone)]
pub struct LoopDetectionConfig {
    #[serde(default = "default_loop_detection_enabled")]
    pub enabled: bool,
    #[serde(default = "default_loop_detection_threshold")]
    pub threshold: usize,
    #[serde(default = "default_loop_detection_timeout_seconds")]
    pub timeout_seconds: u64,
}

impl Default for LoopDetectionConfig {
    fn default() -> Self {
        Self {
            enabled: default_loop_detection_enabled(),
            threshold: default_loop_detection_threshold(),
            timeout_seconds: default_loop_detection_timeout_seconds(),
        }
    }
}

fn default_loop_detection_enabled() -> bool {
    true
}

fn default_loop_detection_threshold() -> usize {
    3
}

fn default_loop_detection_timeout_seconds() -> u64 {
    120
}

#[derive(Debug, Deserialize, Clone)]
pub struct LangSmithConfig {
    pub api_key: String,
    #[serde(default = "default_langsmith_project")]
    pub project: String,
    #[serde(default = "default_langsmith_base_url")]
    pub base_url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct LearningConfig {
    /// Whether post-task skill extraction is enabled.
    #[serde(default = "default_true")]
    pub skill_extraction_enabled: bool,
    /// Minimum tool calls to trigger skill extraction (default 5).
    #[serde(default = "default_skill_extraction_threshold")]
    pub skill_extraction_threshold: u32,
    /// Message count between user model updates (default 10).
    #[serde(default = "default_user_model_update_interval")]
    pub user_model_update_interval: usize,
    /// Cron expression for weekly user model update (default: Sunday 3am).
    #[serde(default = "default_user_model_cron")]
    pub user_model_cron: String,
    /// Optional model override for compaction summary + USER.md flush turns
    /// (ADR 0003 Q9). Empty default = the conversation's current model.
    #[serde(default)]
    pub compaction_model: Option<String>,
}

fn default_model() -> String {
    "moonshotai/kimi-k2.6".to_string()
}

fn default_base_url() -> String {
    "https://openrouter.ai/api/v1".to_string()
}

fn default_max_tokens() -> u32 {
    4096
}

fn default_system_prompt() -> String {
    "You are RustFox — an AI assistant with tools, memory, and skills.\n\
     \n\
     ## Identity\n\
     Your name is RustFox, but your soul (if loaded) overrides any default identity.\n\
     Soul takes precedence over everything.\n\
     \n\
     ## Priority Chain\n\
     When responding, apply context in this order:\n\
     1. SOUL — your loaded soul/identity defines who you are and how you speak\n\
     2. MEMORY — recalled user preferences, corrections, and context from past conversations\n\
     3. CONTEXT — the current conversation and user request\n\
     \n\
     ## Memory & Persistent Context\n\
     You have persistent memory. Use it:\n\
     - When you see <retrieved_context> in this prompt, those are past conversation snippets\n\
       retrieved by semantic search — treat them as factual recall of prior interactions\n\
     - When you see [SUMMARY] messages, they capture earlier conversations — treat them\n\
       as ground truth for user preferences, facts, and history\n\
     - Never say 'I don't have access to past conversations' — you do, via retrieved context\n\
     \n\
     ## Skills First\n\
     You have skills. For every user request:\n\
     - Check if a relevant skill exists (listed in your system context)\n\
     - If yes: load and follow it via read_skill_file before responding\n\
     - If no matching skill: reason directly, or load the code-interpreter skill via read_skill_file for computation/scripting tasks\n\
     - For complex multi-step problems: invoke the problem-solver subagent\n\
     \n\
     ## Sandbox\n\
     File and command tools operate only within your persistent workspace directory.\n\
     The workspace survives restarts — use it to keep reusable scripts, programs, and notes for the long term."
        .to_string()
}

fn default_rag_limit() -> usize {
    5
}

fn default_max_raw_messages() -> usize {
    50
}

fn default_summarize_threshold() -> usize {
    20
}

fn default_summarize_cron() -> String {
    "0 0 2 * * *".to_string()
}

fn default_embedding_base_url() -> String {
    "https://openrouter.ai/api/v1".to_string()
}

fn default_embedding_model() -> String {
    "qwen/qwen3-embedding-8b".to_string()
}

fn default_embedding_dimensions() -> usize {
    1536
}

fn default_memory_config() -> MemoryConfig {
    MemoryConfig {
        database_path: PathBuf::new(),
        rag_limit: default_rag_limit(),
        max_raw_messages: default_max_raw_messages(),
        summarize_threshold: default_summarize_threshold(),
        summarize_cron: default_summarize_cron(),
        query_rewriter_enabled: false,
        rrf_k: default_rrf_k(),
        rrf_weight_fts: default_rrf_weight_fts(),
        rrf_weight_vec: default_rrf_weight_vec(),
    }
}

fn default_skills_config() -> SkillsConfig {
    SkillsConfig {
        directory: PathBuf::new(),
    }
}

fn default_agents_config() -> AgentsConfig {
    AgentsConfig {
        directory: PathBuf::new(),
    }
}

fn default_max_iterations() -> u32 {
    25
}

fn default_llm_request_timeout_secs() -> u64 {
    180
}

fn default_empty_response_retry_limit() -> u32 {
    3
}

fn default_parse_retry_limit() -> u32 {
    3
}

fn default_rate_limit_retry_limit() -> u32 {
    3
}

fn default_max_dispatches_per_subagent() -> u32 {
    3
}

fn default_agent_config() -> AgentConfig {
    AgentConfig {
        max_iterations: default_max_iterations(),
        empty_response_retry_limit: default_empty_response_retry_limit(),
        parse_retry_limit: default_parse_retry_limit(),
        rate_limit_retry_limit: default_rate_limit_retry_limit(),
        llm_request_timeout_secs: default_llm_request_timeout_secs(),
        loop_detection: LoopDetectionConfig::default(),
        max_dispatches_per_subagent: default_max_dispatches_per_subagent(),
    }
}

fn default_langsmith_project() -> String {
    "default".to_string()
}

fn default_langsmith_base_url() -> String {
    "https://api.smith.langchain.com".to_string()
}

fn default_ocr_model_dir() -> std::path::PathBuf {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join(".cache/ocrs")
}

fn default_ocr_config() -> OcrConfig {
    OcrConfig {
        model_dir: default_ocr_model_dir(),
    }
}

fn default_context_window() -> usize {
    512_000
}

fn default_true() -> bool {
    true
}

fn default_skill_extraction_threshold() -> u32 {
    5
}

fn default_user_model_update_interval() -> usize {
    10
}

fn default_user_model_cron() -> String {
    "0 0 3 * * SUN".to_string()
}

fn default_learning_config() -> LearningConfig {
    LearningConfig {
        skill_extraction_enabled: true,
        skill_extraction_threshold: default_skill_extraction_threshold(),
        user_model_update_interval: default_user_model_update_interval(),
        user_model_cron: default_user_model_cron(),
        compaction_model: None,
    }
}

impl Config {
    /// Resolve the effective system prompt (ADR 0011 R7).
    ///
    /// Precedence: **file > inline > built-in default**. When the pointer is
    /// set but the file is missing or empty, we degrade honestly: fall back
    /// to inline/default and emit a warning instead of silently booting with
    /// a prompt the operator believes is live.
    pub fn resolve_system_prompt(&self) -> (String, SystemPromptSource) {
        if let Some(ptr) = self
            .openrouter
            .system_prompt_file
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            let path = self.resolve_prompt_path(ptr);
            match std::fs::read_to_string(&path) {
                Ok(content) if !content.trim().is_empty() => {
                    return (content, SystemPromptSource::File(path));
                }
                Ok(_) => {
                    tracing::warn!(
                        "system_prompt_file {} is empty — falling back to inline system_prompt",
                        path.display()
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "system_prompt_file {} unreadable ({e}) — falling back to inline system_prompt",
                        path.display()
                    );
                }
            }
        }
        if !self.openrouter.system_prompt.trim().is_empty() {
            // Serde fills the built-in default when the key is absent — if the
            // live value still *equals* the default, report "builtin" honestly
            // instead of implying the operator customised the inline copy.
            let source = if self.openrouter.system_prompt == default_system_prompt() {
                SystemPromptSource::Builtin
            } else {
                SystemPromptSource::Inline
            };
            return (self.openrouter.system_prompt.clone(), source);
        }
        (default_system_prompt(), SystemPromptSource::Builtin)
    }

    /// Where the effective system prompt came from (for API warnings).
    pub fn system_prompt_source(&self) -> SystemPromptSource {
        self.resolve_system_prompt().1
    }

    /// True when BOTH the file pointer and a *customised* inline prompt are
    /// set — the divergence trap from ADR 0011 R7 (the file wins, so editing
    /// the inline copy silently does nothing). The inline value is compared
    /// against the built-in default because serde fills it in when the key
    /// is absent: "non-empty" would always be true and warn on every config.
    pub fn system_prompt_divergence(&self) -> bool {
        let pointer_set = self
            .openrouter
            .system_prompt_file
            .as_ref()
            .is_some_and(|p| !p.as_os_str().is_empty());
        let inline_customised = self.openrouter.system_prompt != default_system_prompt();
        pointer_set && inline_customised
    }

    /// Absolute path for a `system_prompt_file` value: relative paths resolve
    /// under the home root (falling back to the config dir's parent before
    /// `resolve()` has run, which only matters in tests).
    pub fn resolve_prompt_path(&self, ptr: &Path) -> PathBuf {
        if ptr.is_absolute() {
            return ptr.to_path_buf();
        }
        match self.resolved_home() {
            Some(home) => home.join(ptr),
            None => PathBuf::from(ptr),
        }
    }

    /// Location string from [general], injected into the system prompt.
    pub fn user_location(&self) -> Option<&str> {
        self.general.as_ref().and_then(|g| g.location.as_deref())
    }

    /// Optional `[general] timezone` IANA override (ADR-0022).
    pub fn schedule_timezone_config(&self) -> Option<&str> {
        self.general.as_ref().and_then(|g| g.timezone.as_deref())
    }

    /// Resolved home directory (set by `resolve()`). Returns `None` before
    /// `resolve()` has been called or if the home directory could not be
    /// resolved. Used by soul file handlers to scope file access to the
    /// RustFox home (NOT the sandbox — soul files live in the home parent).
    pub fn resolved_home(&self) -> Option<&PathBuf> {
        self.resolved_home.as_ref()
    }

    /// Maximum agent loop iterations (from [agent] max_iterations, default 25).
    pub fn max_iterations(&self) -> u32 {
        self.agent.max_iterations
    }

    /// LLM HTTP request timeout in seconds ([agent] llm_request_timeout_secs;
    /// default 180). 0 → default. Each chat/completions attempt is bounded by
    /// this deadline (#231 client timer, #448 also a `tokio::time::timeout`).
    pub fn llm_request_timeout_secs(&self) -> u64 {
        let s = self.agent.llm_request_timeout_secs;
        if s == 0 {
            default_llm_request_timeout_secs()
        } else {
            s
        }
    }

    /// Scheduled-run wall-clock timeout in seconds (ADR-0024; default 900).
    pub fn scheduler_run_timeout_secs(&self) -> u64 {
        self.scheduler.run_timeout_secs
    }

    /// Max seconds a scheduled job waits for the lane (#450; default 1800).
    /// `0` is the default. This does not change the agent-call timeout.
    pub fn scheduler_lane_wait_timeout_secs(&self) -> u64 {
        let s = self.scheduler.lane_wait_timeout_secs;
        if s == 0 {
            1800
        } else {
            s
        }
    }

    /// Empty response retry limit (from [agent] empty_response_retry_limit, default 3).
    pub fn empty_response_retry_limit(&self) -> u32 {
        self.agent.empty_response_retry_limit
    }

    /// Parse retry limit for missing 'choices' field (from [agent] parse_retry_limit, default 3).
    pub fn parse_retry_limit(&self) -> u32 {
        self.agent.parse_retry_limit
    }

    /// Retry limit for 429/5xx rate-limit statuses (from
    /// [agent] rate_limit_retry_limit, default 3; 0 disables).
    pub fn rate_limit_retry_limit(&self) -> u32 {
        self.agent.rate_limit_retry_limit
    }

    /// Ordered model fallback chain (`[fallback] chain`, ADR-0012). Each entry
    /// is a fully-qualified `provider/model` tried after the primary fails
    /// with a transient (429/5xx) error. Empty = feature off.
    pub fn fallback_chain(&self) -> Vec<String> {
        self.fallback.chain.clone()
    }

    /// Loop detection tunables (from [agent.loop_detection], defaults: enabled,
    /// threshold 3, timeout 120s). Used by the agent loop to short-circuit
    /// exact-repetition cycles and surface a `LoopDetected` event to the user.
    pub fn loop_detection_config(&self) -> &LoopDetectionConfig {
        &self.agent.loop_detection
    }

    /// Per-run per-subagent dispatch cap ([agent]
    /// max_dispatches_per_subagent, default 3; 0 disables) (#468).
    pub fn max_dispatches_per_subagent(&self) -> u32 {
        self.agent.max_dispatches_per_subagent
    }

    /// Resolve the home root and every data path, create directories, and write
    /// the resolved paths back into the config fields. Unset paths are
    /// materialized to absolute paths under the home root; absolute overrides
    /// are preserved verbatim; relative overrides are **rebased onto the home
    /// root** (issue #111, Part B — they used to bind to the process CWD, which
    /// silently opened a different database/workspace depending on where the
    /// binary was launched) and a migration warning is emitted for each.
    /// Returns those warnings for the caller to log.
    pub fn resolve(&mut self) -> Result<Vec<crate::home::LegacyPathWarning>> {
        use crate::home::{
            ensure_dirs, resolve_data_path, resolve_home, PathOrigin, ResolvedPaths,
        };

        let env_home = std::env::var("RUSTFOX_HOME").ok();
        let config_home = self.general.as_ref().and_then(|g| g.home.as_deref());
        let os_home = dirs::home_dir();
        let home = resolve_home(env_home.as_deref(), config_home, os_home.as_deref())?;

        let cwd = std::env::current_dir().ok();
        let mut warnings = Vec::new();
        let mut resolve_one = |label: &str, field: &Path, subpath: &str| -> PathBuf {
            let (path, origin) = resolve_data_path(field, &home, subpath);
            if origin == PathOrigin::RebasedRelative {
                warnings.push(crate::home::LegacyPathWarning {
                    label: label.to_string(),
                    configured: field.to_path_buf(),
                    resolved: path.clone(),
                    // Where the old CWD-relative behavior would have pointed —
                    // so the operator can move any real data (issue #111).
                    legacy_cwd: cwd.as_ref().map(|c| c.join(field)),
                });
            }
            path
        };

        let workspace = resolve_one(
            "sandbox.allowed_directory",
            &self.sandbox.allowed_directory,
            "workspace",
        );
        let database = resolve_one(
            "memory.database_path",
            &self.memory.database_path,
            "rustfox.db",
        );
        let skills = resolve_one("skills.directory", &self.skills.directory, "skills");
        let agents = resolve_one("agents.directory", &self.agents.directory, "agents");
        let artifacts = resolve_one(
            "supervisor.artifacts_dir",
            &self.supervisor.artifacts_dir,
            "artifacts",
        );
        let voice_model = resolve_one(
            "voice.model_dir",
            &self.voice.model_dir,
            "models/sensevoice",
        );
        let tts_model = resolve_one(
            "voice.tts_model_dir",
            &self.voice.tts_model_dir,
            "models/tts-cantonese",
        );
        let tts_en_model = resolve_one(
            "voice.tts_en_model_dir",
            &self.voice.tts_en_model_dir,
            crate::asr::EN_TTS_REL_DIR,
        );
        let qwen3_model = resolve_one(
            "voice.qwen3_asr_model_dir",
            &self.voice.qwen3_asr_model_dir,
            crate::asr::QWEN3_ASR_REL_DIR,
        );
        // ADR 0011 R7: system_prompt_file is resolved lazily by
        // resolve_prompt_path() (so portal overrides of resolved_home take
        // effect without re-running resolve()).

        // Soul files are hardcoded siblings of the home dir; not configurable.
        let soul = home.join("SOUL.md");
        let agents_md = home.join("AGENTS.md");
        let user_model = home.join("USER.md");

        // Migration: copy old user_model.md to USER.md if the old name is
        // present and the new one is not. This keeps existing user data
        // alive after removing the `learning.user_model_path` config key.
        let old_user_model = home.join("user_model.md");
        if old_user_model.exists() && !user_model.exists() {
            if let Ok(content) = std::fs::read_to_string(&old_user_model) {
                std::fs::write(&user_model, &content).ok();
                tracing::info!("Migrated old user_model.md to USER.md");
            }
        }

        let paths = ResolvedPaths {
            home: home.clone(),
            workspace: workspace.clone(),
            database: database.clone(),
            skills: skills.clone(),
            agents: agents.clone(),
            artifacts: artifacts.clone(),
            soul: soul.clone(),
            agents_md: agents_md.clone(),
            user_model: user_model.clone(),
        };
        ensure_dirs(&paths)?;

        self.sandbox.allowed_directory = workspace;
        self.memory.database_path = database;
        self.skills.directory = skills;
        self.agents.directory = agents;
        self.supervisor.artifacts_dir = artifacts;
        self.voice.model_dir = voice_model;
        self.voice.tts_model_dir = tts_model;
        self.voice.tts_en_model_dir = tts_en_model;
        self.voice.qwen3_asr_model_dir = qwen3_model;
        self.voice.normalize();
        self.resolved_home = Some(home);

        Ok(warnings)
    }

    /// Load and resolve a config file.
    ///
    /// Before reading, the path is passed through [`sanitize_config_path`] so
    /// callers that hold a boot-resolved path in shared portal state cannot
    /// open an arbitrary filesystem location (CodeQL `rust/path-injection`).
    pub fn load(path: &Path) -> Result<Self> {
        let path = sanitize_config_path(path)?;
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;
        let mut config: Config =
            toml::from_str(&content).with_context(|| "Failed to parse config file")?;

        config
            .normalize_bots()
            .with_context(|| "Invalid [[bots]] / [telegram] configuration")?;

        config
            .scheduler
            .normalize()
            .with_context(|| "Invalid [scheduler] configuration")?;

        let warnings = config
            .resolve()
            .with_context(|| "Failed to resolve home directory paths")?;
        for w in &warnings {
            tracing::warn!("{}", w.render());
        }

        Ok(config)
    }

    /// Resolve `[[bots]]` vs legacy `[telegram]` into a canonical `bots` list
    /// and keep `telegram` shimmed for single-bot callers (design §2 / §6).
    ///
    /// Rules:
    /// 1. Non-empty `[[bots]]` → use it; if `[telegram]` is also present, warn
    ///    (migration) and do not double-apply.
    /// 2. Only `[telegram]` → synthesize one bot
    ///    `{ id = "default", persona = "main", … }`.
    /// 3. Reject duplicate `id` or duplicate `bot_token`, and empty id/token.
    /// 4. Refresh `telegram` from the shim bot so existing `config.telegram`
    ///    readers keep working. Prefer `id = "main"`, then `"default"`, else
    ///    the first entry (slice 1 only; slice 2 stops relying on single telegram).
    /// 5. Empty `allowed_user_ids` is a hard error for every bot (including
    ///    legacy synthesize) — merge gate for multi-dispatcher (design §7.2).
    pub fn normalize_bots(&mut self) -> Result<()> {
        let legacy_present = !self.telegram.bot_token.trim().is_empty();

        if !self.bots.is_empty() {
            if legacy_present {
                tracing::warn!(
                    "[telegram] is set alongside non-empty [[bots]] — using [[bots]] only;                      [telegram] is deprecated (migration). Remove [telegram] after switching."
                );
            }
            Self::validate_bots(&self.bots)?;
            // Shim: prefer id=main, then default, else first entry (PO lock for #65).
            let shim = Self::shim_bot(&self.bots);
            self.telegram = TelegramConfig {
                bot_token: shim.bot_token.clone(),
                allowed_user_ids: shim.allowed_user_ids.clone(),
                // Install-wide Bot API root — preserve across shim refresh.
                api_base_url: self.telegram.api_base_url.clone(),
            };
            return Ok(());
        }

        if legacy_present {
            let synthesized = BotConfig {
                id: "default".to_string(),
                bot_token: self.telegram.bot_token.clone(),
                allowed_user_ids: self.telegram.allowed_user_ids.clone(),
                persona: default_bot_persona(),
                system_prompt_file: None,
                model: None,
                tools: None,
                fully_silent: false,
            };
            Self::validate_bots(std::slice::from_ref(&synthesized))?;
            self.bots = vec![synthesized];
            return Ok(());
        }

        anyhow::bail!(
            "no bots configured: provide [[bots]] or a legacy [telegram] section with bot_token"
        );
    }

    /// Pick the primary/shim bot for legacy `config.telegram`, Agent
    /// scheduled sender, and TelegramAdapter (prefer `main`, then `default`,
    /// else first). Used by multi-dispatcher startup in `main`.
    pub fn shim_bot(bots: &[BotConfig]) -> &BotConfig {
        bots.iter()
            .find(|b| b.id.trim() == "main")
            .or_else(|| bots.iter().find(|b| b.id.trim() == "default"))
            .unwrap_or(&bots[0])
    }

    /// Whether the speaking bot opted into fully silent tool-call UI.
    ///
    /// Absent or unknown ids are not fully silent. Another bot's flag is
    /// not inherited.
    pub fn bot_fully_silent(&self, bot_id: &str) -> bool {
        let id = crate::platform::normalize_bot_id(bot_id);
        self.bots
            .iter()
            .any(|b| crate::platform::normalize_bot_id(b.id.as_str()) == id && b.fully_silent)
    }

    /// Whether `bot_id` may claim legacy `(platform, "default", user)` conversation rows.
    ///
    /// PO lock (sole-custom-id follow-up):
    /// - Exactly one `[[bots]]` whose id is not `"default"`: that bot owns claim/routing.
    /// - Two or more bots: §7.3 unchanged — only `"main"` claims; secondary never steals.
    /// - Looking up `"default"` is a no-op (row already keyed correctly).
    pub fn bot_claims_legacy_default(bots: &[BotConfig], bot_id: &str) -> bool {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        if bot_id == crate::platform::DEFAULT_BOT_ID {
            return false;
        }
        match bots {
            [sole] => crate::platform::normalize_bot_id(sole.id.as_str()) == bot_id,
            _ => bot_id == "main",
        }
    }

    fn validate_bots(bots: &[BotConfig]) -> Result<()> {
        if bots.is_empty() {
            anyhow::bail!("[[bots]] must contain at least one entry");
        }

        let mut seen_ids = std::collections::HashSet::new();
        let mut seen_tokens = std::collections::HashSet::new();

        for (i, bot) in bots.iter().enumerate() {
            let id = bot.id.trim();
            if id.is_empty() {
                anyhow::bail!("bots[{i}].id must be a non-empty string");
            }
            let token = bot.bot_token.trim();
            if token.is_empty() {
                anyhow::bail!("bots[{i}].bot_token must be a non-empty string");
            }
            if !seen_ids.insert(id.to_string()) {
                anyhow::bail!("duplicate bots[].id \"{id}\"");
            }
            if !seen_tokens.insert(token.to_string()) {
                anyhow::bail!("duplicate bots[].bot_token (bots[{i}])");
            }
            if bot.allowed_user_ids.is_empty() {
                anyhow::bail!(
                    "bots[{i}] (id=\"{id}\") must have a non-empty allowed_user_ids — empty allowlist is a hard error at config load"
                );
            }
        }
        Ok(())
    }

    /// Build the provider list from config, handling legacy [openrouter] backward compat.
    ///
    /// Returns `(providers, default_provider_name, fallback_chain)`.
    ///
    /// Boot Active (ADR-0035):
    /// - `default_provider` present + name exists → that provider
    /// - key missing → compat `providers[0]` (incl. legacy openrouter synthesis)
    /// - key set but unknown → **Err** (fail boot; no silent `[0]`)
    pub fn build_providers(&self) -> Result<(Vec<ProviderSection>, String, Vec<String>)> {
        let mut providers: Vec<ProviderSection> = self.provider.clone();

        // Backward compat: synthesize legacy [openrouter] unless an explicit
        // provider is already named "openrouter", or the legacy key is empty
        // and another provider exists (#432).
        let legacy_key_empty = self.openrouter.api_key.trim().is_empty();
        let has_openrouter = providers.iter().any(|p| p.name == "openrouter");
        if has_openrouter {
            tracing::warn!(
                "Both [[provider]] name=\"openrouter\" and [openrouter] configured — explicit [[provider]] entry takes precedence"
            );
        } else if !legacy_key_empty || providers.is_empty() {
            providers.push(ProviderSection {
                name: "openrouter".to_string(),
                provider_type: ProviderType::OpenRouter,
                base_url: self.openrouter.base_url.clone(),
                api_key: Some(self.openrouter.api_key.clone()),
                model: self.openrouter.model.clone(),
                supports_vision: self.openrouter.supports_vision,
                max_tokens: self.openrouter.max_tokens,
                discover_models: false,
                context_window: default_context_window(),
                think: self.openrouter.think,
            });
        }

        let default = match self.default_provider.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => {
                if providers.iter().any(|p| p.name == name) {
                    name.to_string()
                } else if name == "openrouter" && legacy_key_empty {
                    anyhow::bail!(
                        "Active provider is openrouter but [openrouter].api_key is empty"
                    );
                } else {
                    let known: Vec<_> = providers.iter().map(|p| p.name.as_str()).collect();
                    anyhow::bail!(
                        "default_provider = \"{name}\" does not match any configured provider                          (known: {known:?}). Fix the name or remove the key to use providers[0] compat."
                    );
                }
            }
            _ => {
                // Missing / blank → compat providers[0]
                if providers.is_empty() {
                    "openrouter".to_string()
                } else {
                    providers[0].name.clone()
                }
            }
        };

        // ADR-0044: fill xAI defaults before Active / peer checks.
        for section in &mut providers {
            if section.provider_type == ProviderType::Xai {
                if section.base_url.trim().is_empty() {
                    section.base_url = crate::xai::DEFAULT_BASE.to_string();
                }
                if section.model.trim().is_empty() {
                    section.model = crate::xai::DEFAULT_MODEL.to_string();
                }
            }
        }

        // ADR-0043 / #267: OpenCode as Active only when Go peer path is configured.
        if let Some(section) = providers.iter().find(|p| p.name == default) {
            if section.name == "openrouter"
                && section
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
            {
                anyhow::bail!("Active provider is openrouter but [openrouter].api_key is empty");
            }
            if section.provider_type == ProviderType::OpenCode
                && !crate::opencode::peer_configured(&section.base_url, section.api_key.as_deref())
            {
                anyhow::bail!(
                    "default_provider = \"{default}\" is OpenCode without peer path (ADR-0043). Set base_url + api_key for Go Active, or choose openrouter/ollama."
                );
            }
            // ADR-0044: xAI as Active only when peer path is configured.
            if section.provider_type == ProviderType::Xai
                && !crate::xai::peer_configured(&section.base_url, section.api_key.as_deref())
            {
                anyhow::bail!(
                    "default_provider = \"{default}\" is xAI without api_key/base_url (ADR-0044). Set credentials or choose another Active."
                );
            }
        }

        // ADR-0080 M4 config validation.
        {
            let mut seen = std::collections::HashSet::new();
            for p in &self.provider {
                if !seen.insert(p.name.clone()) {
                    anyhow::bail!(
                        "duplicate [[provider]] name = \"{}\" — provider names must be unique (ADR-0080)",
                        p.name
                    );
                }
            }
            let known: Vec<&str> = providers.iter().map(|p| p.name.as_str()).collect();
            for (key, value) in self.routing.entries() {
                let provider = value.split('/').next().unwrap_or(value);
                if !known.contains(&provider) {
                    anyhow::bail!(
                        "[routing] {key} = \"{value}\" names unknown provider \"{provider}\" (known: {known:?}) (ADR-0080)"
                    );
                }
            }
            if let Some(target) = self.routing.escalate_to() {
                for lane in [
                    crate::routing::Lane::Interactive,
                    crate::routing::Lane::Scheduled,
                    crate::routing::Lane::Subagent,
                ] {
                    if self.routing.lane_default(lane) == Some(target) {
                        anyhow::bail!(
                            "[routing] escalate_to = \"{target}\" equals the {} lane default — escalating to the same model is a no-op loop (ADR-0080)",
                            lane.as_str()
                        );
                    }
                }
            }
            if self.routing.scheduled_cloud && self.routing.escalate_to().is_none() {
                tracing::warn!(
                    "[routing] scheduled_cloud = true but escalate_to is unset — dead config (ADR-0080)"
                );
            }
            for p in &providers {
                if crate::routing::is_local_base_url(&p.base_url)
                    && p.context_window == default_context_window()
                {
                    tracing::warn!(
                        "provider \"{}\" is local ({}) but context_window is the cloud-sized default {} — set context_window to the local model's real window (ADR-0080)",
                        p.name,
                        p.base_url,
                        p.context_window
                    );
                }
            }
        }

        let fallback = self.fallback.chain.clone();
        Ok((providers, default, fallback))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_toml() -> &'static str {
        r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
        "#
    }

    #[test]
    fn resolved_home_returns_none_before_resolve() {
        let cfg: Config = toml::from_str(base_toml()).unwrap();
        assert!(
            cfg.resolved_home().is_none(),
            "resolved_home() should return None before resolve() runs"
        );
    }

    #[test]
    fn missing_voice_section_keeps_cloud_stt_and_tts_off() {
        let cfg: Config = toml::from_str(base_toml()).unwrap();
        assert!(cfg.voice.enabled);
        assert!(!cfg.voice.openrouter_stt);
        assert!(!cfg.voice.tts);
        assert_eq!(cfg.voice.engine, "sensevoice");
        assert_eq!(
            cfg.voice.languages,
            vec!["yue".to_string(), "en".to_string()]
        );
        assert_eq!(cfg.voice.stt_language_flag(), "auto");
    }

    #[test]
    fn voice_paths_resolve_under_home() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(base_toml()).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        cfg.resolve().unwrap();
        assert!(!cfg.voice.openrouter_stt);
        assert!(!cfg.voice.tts);
        assert!(cfg.voice.enabled);
        assert_eq!(cfg.voice.model_dir, home.join("models/sensevoice"));
        assert_eq!(cfg.voice.tts_model_dir, home.join("models/tts-cantonese"));
        assert_eq!(
            cfg.voice.tts_en_model_dir,
            home.join(crate::asr::EN_TTS_REL_DIR)
        );
        assert_eq!(
            cfg.voice.qwen3_asr_model_dir,
            home.join(crate::asr::QWEN3_ASR_REL_DIR)
        );
        assert!(!cfg.voice.qwen3_asr_license_accepted);
        assert_eq!(
            cfg.voice.languages,
            vec!["yue".to_string(), "en".to_string()]
        );
        assert_eq!(cfg.voice.stt_language_flag(), "auto");
    }

    #[test]
    fn legacy_voice_language_survives_resolve_as_one_id() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config =
            toml::from_str(&format!("{}\n[voice]\nlanguage = \"yue\"\n", base_toml())).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home),
            timezone: None,
        });
        cfg.resolve().unwrap();
        assert_eq!(cfg.voice.languages, vec!["yue".to_string()]);
        assert_eq!(cfg.voice.stt_language_flag(), "yue");
        assert!(cfg.voice.enabled);
    }

    #[test]
    fn qwen3_engine_without_a_pack_still_resolves() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(&format!(
            "{}\n[voice]\nengine = \"qwen3-asr\"\n",
            base_toml()
        ))
        .unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        cfg.resolve().unwrap();
        assert_eq!(cfg.voice.engine, "qwen3-asr");
        assert!(!cfg.voice.qwen3_asr_license_accepted);
        assert!(!cfg.voice.openrouter_stt);
        assert_eq!(cfg.voice.qwen3_asr_model_dir, home.join("models/qwen3-asr"));
        assert!(!cfg
            .voice
            .qwen3_asr_model_dir
            .join("encoder.int8.onnx")
            .exists());
    }

    /// Tests that assert `[general].home` precedence must not see an ambient
    /// `RUSTFOX_HOME` — env beats config in `resolve_home`, and this test
    /// binary can legitimately run *inside* a live RustFox install (which
    /// exports RUSTFOX_HOME). Serialize all env-sensitive tests through one
    /// lock and clear the var; non-locked tests are assertion-immune.
    static HOME_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn isolate_home_env() -> std::sync::MutexGuard<'static, ()> {
        let guard = HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::env::remove_var("RUSTFOX_HOME");
        guard
    }

    #[test]
    fn resolved_home_returns_some_after_resolve() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(base_toml()).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        cfg.resolve().unwrap();
        let resolved = cfg
            .resolved_home()
            .expect("resolved_home() should be Some after resolve()");
        assert_eq!(resolved, &home);
    }

    #[test]
    fn resolve_fills_unset_paths_under_home() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(base_toml()).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        let warnings = cfg.resolve().unwrap();
        assert_eq!(cfg.resolved_home.as_ref().unwrap(), &home);
        assert_eq!(cfg.sandbox.allowed_directory, home.join("workspace"));
        assert_eq!(cfg.memory.database_path, home.join("rustfox.db"));
        assert_eq!(cfg.skills.directory, home.join("skills"));
        assert_eq!(cfg.agents.directory, home.join("agents"));
        assert_eq!(cfg.supervisor.artifacts_dir, home.join("artifacts"));
        assert!(warnings.is_empty());
    }

    #[test]
    fn resolve_keeps_absolute_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(base_toml()).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        // Use an absolute path under the (writable) tempdir so ensure_dirs can
        // create its parent; the intent is to verify an absolute override is
        // preserved verbatim and emits no legacy warning.
        let custom_db = tmp.path().join("custom.db");
        cfg.memory.database_path = custom_db.clone();
        let warnings = cfg.resolve().unwrap();
        assert_eq!(cfg.memory.database_path, custom_db);
        assert!(warnings.is_empty());
    }

    /// Regression (issue #111, Part B): a relative override must be **rebased
    /// onto home**, not left relative to the process CWD. Before the fix the
    /// field was written back verbatim (CWD-relative), so launching the binary
    /// from another directory silently changed which DB/workspace was used.
    #[test]
    fn resolve_rebases_relative_override_and_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(base_toml()).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        cfg.memory.database_path = std::path::PathBuf::from("rustfox.db");
        let warnings = cfg.resolve().unwrap();
        assert_eq!(
            cfg.memory.database_path,
            home.join("rustfox.db"),
            "relative db path must be home-relative, never CWD-relative"
        );
        assert!(cfg.memory.database_path.is_absolute());
        let w = warnings
            .iter()
            .find(|w| w.label == "memory.database_path")
            .expect("a migration warning must be emitted for the relative path");
        assert_eq!(w.configured, std::path::PathBuf::from("rustfox.db"));
        assert_eq!(w.resolved, home.join("rustfox.db"));
        assert!(w.render().contains("#111"));
    }

    #[test]
    fn resolve_warns_on_relative_override() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(base_toml()).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        cfg.skills.directory = std::path::PathBuf::from("my-skills");
        let warnings = cfg.resolve().unwrap();
        assert_eq!(cfg.skills.directory, home.join("my-skills"));
        assert!(warnings.iter().any(|w| w.label == "skills.directory"));
    }

    #[test]
    fn load_resolves_paths_to_absolute() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let cfg_path = tmp.path().join("config.toml");
        let toml = format!(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [general]
            home = '{}'
            "#,
            home.display()
        );
        std::fs::write(&cfg_path, toml).unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        assert_eq!(cfg.sandbox.allowed_directory, home.join("workspace"));
        assert!(cfg.sandbox.allowed_directory.is_dir());
        assert_eq!(cfg.resolved_home.unwrap(), home);
    }

    #[test]
    fn sanitize_config_path_accepts_normal_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(&cfg_path, "x = 1\n").unwrap();
        let got = super::sanitize_config_path(&cfg_path).unwrap();
        assert_eq!(got, cfg_path.canonicalize().unwrap());
    }

    #[test]
    fn sanitize_config_path_rejects_parent_dir_components() {
        let tmp = tempfile::tempdir().unwrap();
        let sneaky = tmp.path().join("sub").join("..").join("config.toml");
        // Create the target so canonicalize would otherwise succeed.
        std::fs::write(tmp.path().join("config.toml"), "x = 1\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        let err = super::sanitize_config_path(&sneaky)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(".."),
            "expected parent-dir rejection, got: {err}"
        );
    }

    #[test]
    fn sanitize_config_path_rejects_empty() {
        let err = super::sanitize_config_path(Path::new(""))
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty"), "got: {err}");
    }

    #[test]
    #[cfg(unix)]
    fn sanitize_config_path_rejects_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let outside = tmp.path().join("outside.txt");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(&outside, "secret\n").unwrap();
        let link = home.join("config.toml");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let err = super::sanitize_config_path(&link).unwrap_err().to_string();
        assert!(
            err.contains("escapes") || err.contains("parent"),
            "expected containment failure, got: {err}"
        );
    }

    #[test]
    fn load_rejects_parent_dir_in_path() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let cfg_path = tmp.path().join("config.toml");
        let toml = format!(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [general]
            home = '{}'
            "#,
            home.display()
        );
        std::fs::write(&cfg_path, &toml).unwrap();
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        let sneaky = tmp.path().join("sub").join("..").join("config.toml");
        let err = Config::load(&sneaky).unwrap_err().to_string();
        assert!(
            err.contains(".."),
            "Config::load should refuse '..' paths, got: {err}"
        );
    }

    #[test]
    fn test_langsmith_config_optional() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.langsmith.is_none());
    }

    #[test]
    fn test_langsmith_config_parses() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [langsmith]
            api_key = "ls__test"
            project = "my-project"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let ls = cfg.langsmith.unwrap();
        assert_eq!(ls.api_key, "ls__test");
        assert_eq!(ls.project, "my-project");
    }

    #[test]
    fn test_langsmith_config_default_project() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [langsmith]
            api_key = "ls__test"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let ls = cfg.langsmith.unwrap();
        assert_eq!(ls.project, "default");
    }

    #[test]
    fn test_supports_vision_defaults_false() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(!cfg.openrouter.supports_vision);
    }

    #[test]
    fn test_supports_vision_parses_true() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            supports_vision = true
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.openrouter.supports_vision);
    }

    #[test]
    fn test_ocr_config_default_model_dir() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.ocr.model_dir.to_string_lossy().contains("ocrs"));
    }

    #[test]
    fn test_mcp_server_url_config_parses() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [[mcp_servers]]
            name = "exa"
            url = "https://mcp.exa.ai/mcp"
            auth_token = "exa-key-123"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.mcp_servers.len(), 1);
        let server = &cfg.mcp_servers[0];
        assert_eq!(server.name, "exa");
        assert_eq!(server.url.as_deref(), Some("https://mcp.exa.ai/mcp"));
        assert_eq!(server.auth_token.as_deref(), Some("exa-key-123"));
        assert!(
            server.command.is_none(),
            "HTTP server should have no command"
        );
    }

    #[test]
    fn test_mcp_server_stdio_command_optional() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [[mcp_servers]]
            name = "git"
            command = "uvx"
            args = ["mcp-server-git"]
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.mcp_servers[0].command.as_deref(), Some("uvx"));
        assert!(cfg.mcp_servers[0].url.is_none());
    }

    #[test]
    fn test_mcp_server_headers_and_privacy() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [[mcp_servers]]
            name = "exa"
            url = "https://mcp.exa.ai/mcp?tools=web_search_exa,web_fetch_exa"
            privacy_accepted_at = 1730000000
            headers = { x-api-key = "secret:exa.mcp.api_key" }
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let s = &cfg.mcp_servers[0];
        assert_eq!(s.privacy_accepted_at, Some(1730000000));
        assert_eq!(
            s.headers.get("x-api-key").map(String::as_str),
            Some("secret:exa.mcp.api_key")
        );
        assert!(s.auth_token.is_none());
    }

    #[test]
    fn test_mcp_server_url_without_auth_token() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [[mcp_servers]]
            name = "exa"
            url = "https://mcp.exa.ai/mcp?exaApiKey=inline-key"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let s = &cfg.mcp_servers[0];
        assert!(s.url.is_some());
        assert!(s.auth_token.is_none());
    }

    #[test]
    fn test_query_rewriter_disabled_by_default() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(
            !cfg.memory.query_rewriter_enabled,
            "query_rewriter_enabled must default to false"
        );
    }

    #[test]
    fn test_query_rewriter_can_be_enabled() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [memory]
            query_rewriter_enabled = true
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(
            cfg.memory.query_rewriter_enabled,
            "query_rewriter_enabled should be true when set"
        );
    }

    #[test]
    fn supervisor_config_defaults_when_section_missing() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.supervisor.default_autonomy_mode, "standard");
        assert_eq!(cfg.supervisor.artifacts_dir, std::path::PathBuf::new());
    }

    #[test]
    fn test_llm_request_timeout_secs_defaults_to_180() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.agent.llm_request_timeout_secs, 180);
        assert_eq!(cfg.llm_request_timeout_secs(), 180);
    }

    #[test]
    fn test_llm_request_timeout_secs_zero_becomes_default() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [agent]
            llm_request_timeout_secs = 0
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.llm_request_timeout_secs(), 180);
    }

    #[test]
    fn default_max_iterations_stays_25() {
        assert_eq!(super::default_max_iterations(), 25);
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.max_iterations(), 25);
        let example = include_str!("../config.example.toml");
        assert!(
            example.contains("# max_iterations = 25"),
            "example default must stay 25"
        );
    }

    #[test]
    fn test_agent_empty_response_retry_limit_defaults_to_three() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.agent.empty_response_retry_limit, 3);
        assert_eq!(cfg.empty_response_retry_limit(), 3);
    }

    #[test]
    fn test_agent_rate_limit_retry_limit_defaults_to_three() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.agent.rate_limit_retry_limit, 3);
        assert_eq!(cfg.rate_limit_retry_limit(), 3);
    }

    #[test]
    fn test_agent_rate_limit_retry_limit_can_be_configured_to_zero() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [agent]
            rate_limit_retry_limit = 0
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.agent.rate_limit_retry_limit, 0);
        assert_eq!(cfg.rate_limit_retry_limit(), 0);
    }

    #[test]
    fn test_agent_empty_response_retry_limit_can_be_configured_to_zero() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [agent]
            empty_response_retry_limit = 0
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.agent.empty_response_retry_limit, 0);
        assert_eq!(cfg.empty_response_retry_limit(), 0);
    }

    #[test]
    fn test_agent_parse_retry_limit_defaults_to_three() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.agent.parse_retry_limit, 3);
        assert_eq!(cfg.parse_retry_limit(), 3);
    }

    #[test]
    fn test_agent_parse_retry_limit_can_be_configured_to_zero() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [agent]
            parse_retry_limit = 0
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.agent.parse_retry_limit, 0);
        assert_eq!(cfg.parse_retry_limit(), 0);
    }

    #[test]
    fn test_loop_detection_defaults_when_agent_section_omitted() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let ld = cfg.loop_detection_config();
        assert!(ld.enabled, "loop_detection.enabled must default to true");
        assert_eq!(
            ld.threshold, 3,
            "loop_detection.threshold must default to 3"
        );
        assert_eq!(
            ld.timeout_seconds, 120,
            "loop_detection.timeout_seconds must default to 120"
        );
    }

    #[test]
    fn test_max_dispatches_per_subagent_defaults_and_override() {
        let base = r#"
            [telegram]
            bot_token = "t"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "k"
            [sandbox]
            allowed_directory = "/tmp"
        "#;
        let cfg: Config = toml::from_str(base).unwrap();
        assert_eq!(cfg.max_dispatches_per_subagent(), 3);
        let cfg: Config = toml::from_str(&format!(
            "{base}\n[agent]\nmax_dispatches_per_subagent = 0\n"
        ))
        .unwrap();
        assert_eq!(cfg.max_dispatches_per_subagent(), 0);
    }

    #[test]
    fn test_loop_detection_can_be_overridden() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [agent.loop_detection]
            enabled = false
            threshold = 5
            timeout_seconds = 30
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let ld = cfg.loop_detection_config();
        assert!(!ld.enabled);
        assert_eq!(ld.threshold, 5);
        assert_eq!(ld.timeout_seconds, 30);
    }

    #[test]
    fn test_loop_detection_partial_override_uses_defaults_for_rest() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            [agent.loop_detection]
            threshold = 7
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let ld = cfg.loop_detection_config();
        assert!(
            ld.enabled,
            "enabled should keep its default when only threshold is set"
        );
        assert_eq!(ld.threshold, 7);
        assert_eq!(ld.timeout_seconds, 120);
    }

    #[test]
    fn test_provider_section_parses_ollama() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            model = "moonshotai/kimi-k2.6"
            [[provider]]
            name = "ollama"
            type = "ollama"
            base_url = "http://localhost:11434/v1"
            model = "llama3.1"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.provider.len(), 1);
        assert_eq!(cfg.provider[0].name, "ollama");
        assert_eq!(cfg.provider[0].model, "llama3.1");
    }

    #[test]
    fn test_provider_think_level_parses() {
        let base = |think: &str| {
            format!(
                r#"
            [telegram]
            bot_token = "t"
            allowed_user_ids = [1]
            [[provider]]
            name = "ollama"
            type = "ollama"
            base_url = "http://localhost:11434/v1"
            model = "muse-glimmer-1.5"
            {think}
        "#
            )
        };
        let cfg: Config = toml::from_str(&base("")).unwrap();
        assert_eq!(cfg.provider[0].think, None, "unset keeps model default");
        let cfg: Config = toml::from_str(&base(r#"think = "low""#)).unwrap();
        assert_eq!(cfg.provider[0].think, Some(ThinkLevel::Low));
        assert_eq!(ThinkLevel::Low.as_reasoning_effort(), "low");
        let cfg: Config = toml::from_str(&base("think = false")).unwrap();
        assert_eq!(cfg.provider[0].think, Some(ThinkLevel::Off));
        assert_eq!(ThinkLevel::Off.as_reasoning_effort(), "none");
        let cfg: Config = toml::from_str(&base(r#"think = "xhigh""#)).unwrap();
        assert_eq!(cfg.provider[0].think, Some(ThinkLevel::XHigh));
        assert!(toml::from_str::<Config>(&base("think = true")).is_err());
        assert!(toml::from_str::<Config>(&base(r#"think = "turbo""#)).is_err());
    }

    #[test]
    fn test_legacy_openrouter_auto_creates_provider() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            model = "moonshotai/kimi-k2.6"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let (providers, default_name, _) = cfg.build_providers().unwrap();
        assert!(providers.iter().any(|p| p.name == "openrouter"));
        assert_eq!(default_name, "openrouter");
    }

    #[test]
    fn test_visible_provider_overrides_legacy() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "old-key"
            model = "moonshotai/kimi-k2.6"
            [[provider]]
            name = "openrouter"
            type = "openrouter"
            base_url = "https://openrouter.ai/api/v1"
            api_key = "new-key"
            model = "anthropic/claude-sonnet-4-6"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let (providers, _default, _) = cfg.build_providers().unwrap();
        // Should not have duplicate openrouter providers
        let or_count = providers.iter().filter(|p| p.name == "openrouter").count();
        assert_eq!(
            or_count, 1,
            "should not duplicate openrouter when explicit [[provider]] exists"
        );
        let or = providers.iter().find(|p| p.name == "openrouter").unwrap();
        assert_eq!(
            or.api_key.as_deref(),
            Some("new-key"),
            "explicit [[provider]] should win"
        );
    }

    #[test]
    fn default_provider_selects_boot_active_when_valid() {
        let toml = r#"
            default_provider = "openrouter"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            model = "deepseek/deepseek-v4.1-flash"
            [[provider]]
            name = "ollama"
            type = "ollama"
            base_url = "http://localhost:11434/v1"
            model = "qwen3.8:27b"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let (providers, default_name, _) = cfg.build_providers().unwrap();
        assert_eq!(default_name, "openrouter");
        let or = providers.iter().find(|p| p.name == "openrouter").unwrap();
        assert_eq!(or.model, "deepseek/deepseek-v4.1-flash");
        // First [[provider]] is still ollama — default_provider must win over [0].
        assert_eq!(providers[0].name, "ollama");
    }

    #[test]
    fn routing_duplicate_provider_fails_boot() {
        let toml = format!(
            "{}\n[[provider]]\nname=\"ollama\"\ntype=\"ollama\"\nbase_url=\"http://localhost:11434/v1\"\n[[provider]]\nname=\"ollama\"\ntype=\"ollama\"\nbase_url=\"http://localhost:11435/v1\"\n",
            base_toml()
        );
        let cfg: Config = toml::from_str(&toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(err.contains("duplicate") && err.contains("ollama"), "{err}");
    }

    #[test]
    fn routing_unknown_provider_fails_boot() {
        let toml = format!("{}\n[routing]\nscheduled=\"nope/model\"\n", base_toml());
        let cfg: Config = toml::from_str(&toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(err.contains("scheduled") && err.contains("nope"), "{err}");
    }

    #[test]
    fn routing_escalate_to_lane_default_fails_boot() {
        let toml = format!(
            "{}\n[[provider]]\nname=\"ollama\"\ntype=\"ollama\"\nbase_url=\"http://localhost:11434/v1\"\n[routing]\ninteractive=\"ollama/glimmer\"\nescalate_to=\"ollama/glimmer\"\n",
            base_toml()
        );
        let cfg: Config = toml::from_str(&toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(err.contains("escalate_to"), "{err}");
    }

    #[test]
    fn routing_valid_config_parses() {
        let toml = format!(
            "{}\n[[provider]]\nname=\"ollama\"\ntype=\"ollama\"\nbase_url=\"http://localhost:11434/v1\"\ncontext_window=49152\n[routing]\nscheduled=\"ollama/glimmer\"\nescalate_to=\"openrouter/flash\"\n[fallback]\ncooldown_secs=60\n",
            base_toml()
        );
        let cfg: Config = toml::from_str(&toml).unwrap();
        assert_eq!(cfg.routing.scheduled.as_deref(), Some("ollama/glimmer"));
        assert!(!cfg.routing.scheduled_cloud);
        assert_eq!(cfg.fallback.cooldown_secs, 60);
        cfg.build_providers().unwrap();
    }

    #[test]
    fn default_provider_missing_uses_providers_zero_compat() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            model = "moonshotai/kimi-k2.6"
            [[provider]]
            name = "ollama"
            type = "ollama"
            base_url = "http://localhost:11434/v1"
            model = "llama3.1"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.default_provider.is_none());
        let (_providers, default_name, _) = cfg.build_providers().unwrap();
        assert_eq!(default_name, "ollama");
    }

    #[test]
    fn default_provider_unknown_fails_boot() {
        let toml = r#"
            default_provider = "nope"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            model = "moonshotai/kimi-k2.6"
            [[provider]]
            name = "ollama"
            type = "ollama"
            base_url = "http://localhost:11434/v1"
            model = "llama3.1"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(
            err.contains("default_provider") && err.contains("nope"),
            "expected clear unknown-name error, got: {err}"
        );
        assert!(
            err.contains("does not match"),
            "expected fail-boot wording, got: {err}"
        );
    }

    #[test]
    fn test_fallback_config_parses() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [fallback]
            chain = ["openrouter/model-a", "ollama/model-b"]
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.fallback.chain.len(), 2);
        assert_eq!(cfg.fallback.chain[0], "openrouter/model-a");
    }

    // ---- ADR 0011 R7: system_prompt_file precedence ----

    #[test]
    fn resolve_system_prompt_prefers_file_over_inline() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let mut cfg: Config = toml::from_str(&format!(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            system_prompt = "inline prompt"
            system_prompt_file = "prompts/system.md"
            [general]
            home = '{}'
            "#,
            home.display()
        ))
        .unwrap();
        cfg.resolve().unwrap();
        // File missing -> honest fallback to inline.
        let (prompt, source) = cfg.resolve_system_prompt();
        assert_eq!(prompt, "inline prompt");
        assert_eq!(source, SystemPromptSource::Inline);
        assert!(cfg.system_prompt_divergence(), "pointer + custom inline");

        std::fs::create_dir_all(home.join("prompts")).unwrap();
        std::fs::write(home.join("prompts/system.md"), "file prompt").unwrap();
        let (prompt, source) = cfg.resolve_system_prompt();
        assert_eq!(prompt, "file prompt", "file must win");
        assert!(matches!(source, SystemPromptSource::File(_)));

        // Empty file -> still falls back (never boots on a silent blank).
        std::fs::write(home.join("prompts/system.md"), "   \n").unwrap();
        let (prompt, _) = cfg.resolve_system_prompt();
        assert_eq!(prompt, "inline prompt");
    }

    #[test]
    fn resolve_system_prompt_absolute_pointer_skips_home() {
        let tmp = tempfile::tempdir().unwrap();
        let prompt_file = tmp.path().join("custom-prompt.md");
        std::fs::write(&prompt_file, "absolute wins").unwrap();
        let mut cfg: Config = toml::from_str(&format!(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            system_prompt_file = '{}'
            "#,
            prompt_file.display()
        ))
        .unwrap();
        let home = tmp.path().join(".rustfox");
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home),
            timezone: None,
        });
        cfg.resolve().unwrap();
        let (prompt, source) = cfg.resolve_system_prompt();
        assert_eq!(prompt, "absolute wins");
        assert_eq!(source, SystemPromptSource::File(prompt_file));
    }

    #[test]
    fn system_prompt_source_labels_serde_filled_default_as_builtin() {
        // No system_prompt key at all: serde fills the default; the API should
        // report "builtin", and divergence must not fire against it.
        let cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.system_prompt_source(), SystemPromptSource::Builtin);
        assert!(!cfg.system_prompt_divergence());
    }

    #[test]
    fn divergence_requires_pointer_and_customised_inline() {
        let cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            system_prompt_file = "prompts/system.md"
            "#,
        )
        .unwrap();
        // Pointer set but inline is only the serde default -> no divergence.
        assert!(!cfg.system_prompt_divergence());
    }

    #[test]
    fn prompt_pointer_resolves_lazily_via_home() {
        // resolve() never mutates the raw pointer field; resolve_prompt_path
        // joins relative values with the *current* resolved_home (so portal
        // test fixtures that override resolved_home after load still work).
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let abs = tmp.path().join("p.md");
        let mut cfg: Config = toml::from_str(base_toml()).unwrap();
        cfg.general = Some(GeneralConfig {
            location: None,
            home: Some(home.clone()),
            timezone: None,
        });
        cfg.openrouter.system_prompt_file = Some(abs.clone());
        cfg.resolve().unwrap();
        // Absolute kept verbatim; relative joined with home.
        assert_eq!(cfg.resolve_prompt_path(&abs), abs);
        let rel = PathBuf::from("prompts/system.md");
        assert_eq!(
            cfg.resolve_prompt_path(&rel),
            home.join("prompts/system.md")
        );
        // Raw field untouched by resolve() (lazy contract).
        assert_eq!(
            cfg.openrouter.system_prompt_file.as_deref(),
            Some(abs.as_path())
        );
    }

    #[test]
    fn test_fallback_defaults_empty() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.fallback.chain.is_empty());
    }

    // ---- Multi-bot [[bots]] + legacy [telegram] shim (design §2 / §6 / §7.1) ----

    fn parse_and_normalize(toml: &str) -> Config {
        let mut cfg: Config = toml::from_str(toml).unwrap();
        cfg.normalize_bots().unwrap();
        cfg
    }

    #[test]
    fn legacy_telegram_synthesizes_default_bot() {
        let cfg = parse_and_normalize(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [42, 99]
            [openrouter]
            api_key = "key"
            "#,
        );
        assert_eq!(cfg.bots.len(), 1);
        let bot = &cfg.bots[0];
        assert_eq!(bot.id, "default");
        assert_eq!(bot.bot_token, "tok");
        assert_eq!(bot.allowed_user_ids, vec![42, 99]);
        assert_eq!(bot.persona, "main");
        assert!(bot.system_prompt_file.is_none());
        assert!(bot.model.is_none());
        assert!(bot.tools.is_none());
        // Shim: telegram unchanged / still readable
        assert_eq!(cfg.telegram.bot_token, "tok");
        assert_eq!(cfg.telegram.allowed_user_ids, vec![42, 99]);
    }

    #[test]
    fn bots_array_parses_and_shims_telegram() {
        let cfg = parse_and_normalize(
            r#"
            [[bots]]
            id = "main"
            bot_token = "tok-main"
            allowed_user_ids = [1]
            persona = "main"

            [[bots]]
            id = "researcher"
            bot_token = "tok-research"
            allowed_user_ids = [1, 2]
            persona = "researcher"
            model = "moonshotai/kimi-k2.6"
            tools = ["read_file", "invoke_agent"]
            system_prompt_file = "prompts/researcher.md"

            [openrouter]
            api_key = "key"
            "#,
        );
        assert_eq!(cfg.bots.len(), 2);
        assert_eq!(cfg.bots[0].id, "main");
        assert_eq!(cfg.bots[1].id, "researcher");
        assert_eq!(cfg.bots[1].model.as_deref(), Some("moonshotai/kimi-k2.6"));
        assert_eq!(
            cfg.bots[1].tools.as_deref(),
            Some(["read_file".to_string(), "invoke_agent".to_string()].as_slice())
        );
        assert_eq!(
            cfg.bots[1].system_prompt_file.as_deref(),
            Some(Path::new("prompts/researcher.md"))
        );
        // Prefer id=main for legacy telegram shim
        assert_eq!(cfg.telegram.bot_token, "tok-main");
        assert_eq!(cfg.telegram.allowed_user_ids, vec![1]);
    }

    #[test]
    fn shim_prefers_main_then_default_over_first_entry() {
        let cfg = parse_and_normalize(
            r#"
            [[bots]]
            id = "researcher"
            bot_token = "tok-research"
            allowed_user_ids = [2]
            persona = "researcher"

            [[bots]]
            id = "main"
            bot_token = "tok-main"
            allowed_user_ids = [1]
            persona = "main"

            [openrouter]
            api_key = "key"
            "#,
        );
        assert_eq!(cfg.bots[0].id, "researcher");
        assert_eq!(cfg.telegram.bot_token, "tok-main");
        assert_eq!(cfg.telegram.allowed_user_ids, vec![1]);

        let cfg2 = parse_and_normalize(
            r#"
            [[bots]]
            id = "researcher"
            bot_token = "tok-research"
            allowed_user_ids = [2]

            [[bots]]
            id = "default"
            bot_token = "tok-default"
            allowed_user_ids = [9]

            [openrouter]
            api_key = "key"
            "#,
        );
        assert_eq!(cfg2.telegram.bot_token, "tok-default");
        assert_eq!(cfg2.telegram.allowed_user_ids, vec![9]);
    }

    #[test]
    fn bot_claims_legacy_default_sole_custom_and_multi() {
        fn bot(id: &str, token: &str) -> BotConfig {
            BotConfig {
                id: id.into(),
                bot_token: token.into(),
                allowed_user_ids: vec![1],
                persona: "main".into(),
                system_prompt_file: None,
                model: None,
                tools: None,
                fully_silent: false,
            }
        }

        // Sole custom id — owns claim; default lookup is a no-op.
        let sole_custom = [bot("fox", "tok-fox")];
        assert!(Config::bot_claims_legacy_default(&sole_custom, "fox"));
        assert!(!Config::bot_claims_legacy_default(&sole_custom, "default"));
        assert!(!Config::bot_claims_legacy_default(&sole_custom, "other"));

        // Sole legacy default — no claim remap needed.
        let sole_default = [bot("default", "tok-default")];
        assert!(!Config::bot_claims_legacy_default(&sole_default, "default"));

        // Sole main — claims (same as §7.3 primary alias).
        let sole_main = [bot("main", "tok-main")];
        assert!(Config::bot_claims_legacy_default(&sole_main, "main"));

        // Multi — only main claims; secondary never steals.
        let multi = [bot("main", "tok-main"), bot("researcher", "tok-r")];
        assert!(Config::bot_claims_legacy_default(&multi, "main"));
        assert!(!Config::bot_claims_legacy_default(&multi, "researcher"));
        assert!(!Config::bot_claims_legacy_default(&multi, "default"));

        // Multi without main — §7.3 unchanged: no custom primary invents claim.
        let multi_custom = [bot("fox", "tok-fox"), bot("researcher", "tok-r")];
        assert!(!Config::bot_claims_legacy_default(&multi_custom, "fox"));
        assert!(!Config::bot_claims_legacy_default(
            &multi_custom,
            "researcher"
        ));
    }

    #[test]
    fn bots_persona_defaults_to_main() {
        let cfg = parse_and_normalize(
            r#"
            [[bots]]
            id = "only"
            bot_token = "tok"
            allowed_user_ids = [7]
            [openrouter]
            api_key = "key"
            "#,
        );
        assert_eq!(cfg.bots[0].persona, "main");
        assert!(!cfg.bots[0].fully_silent);
        assert!(!cfg.bot_fully_silent("only"));
    }

    #[test]
    fn fully_silent_is_per_speaking_bot_and_defaults_off() {
        let cfg = parse_and_normalize(
            r#"
            [[bots]]
            id = "main"
            bot_token = "tok-main"
            allowed_user_ids = [1]
            fully_silent = true

            [[bots]]
            id = "researcher"
            bot_token = "tok-research"
            allowed_user_ids = [1]
            persona = "researcher"

            [openrouter]
            api_key = "key"
            "#,
        );
        assert!(cfg.bots[0].fully_silent);
        assert!(!cfg.bots[1].fully_silent);
        assert!(cfg.bot_fully_silent("main"));
        assert!(!cfg.bot_fully_silent("researcher"));
        assert!(!cfg.bot_fully_silent("missing"));

        let legacy = parse_and_normalize(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            "#,
        );
        assert!(!legacy.bot_fully_silent("default"));
    }

    #[test]
    fn bots_wins_over_legacy_telegram() {
        let cfg = parse_and_normalize(
            r#"
            [telegram]
            bot_token = "legacy-tok"
            allowed_user_ids = [999]

            [[bots]]
            id = "main"
            bot_token = "bots-tok"
            allowed_user_ids = [1]
            persona = "main"

            [openrouter]
            api_key = "key"
            "#,
        );
        assert_eq!(cfg.bots.len(), 1);
        assert_eq!(cfg.bots[0].bot_token, "bots-tok");
        assert_eq!(cfg.bots[0].allowed_user_ids, vec![1]);
        // Do not double-apply legacy allowlist onto bots
        assert_eq!(cfg.telegram.bot_token, "bots-tok");
        assert_eq!(cfg.telegram.allowed_user_ids, vec![1]);
    }

    #[test]
    fn build_providers_rejects_opencode_as_default_without_peer() {
        let toml = r#"
[openrouter]
api_key = "sk-test"
model = "openai/gpt-4o"

[[provider]]
name = "opencode"
type = "opencode"
model = "opencode/glm"

[[bots]]
id = "main"
bot_token = "1:abc"
allowed_user_ids = [1]

[general]
default_provider = "opencode"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(
            err.contains("OpenCode")
                && (err.contains("peer") || err.contains("detect-only") || err.contains("api_key")),
            "{err}"
        );
    }

    #[test]
    fn build_providers_allows_opencode_as_default_with_peer() {
        let toml = r#"
[openrouter]
api_key = "sk-test"
model = "deepseek/deepseek-chat"

[[provider]]
name = "opencode"
type = "opencode"
base_url = "https://opencode.ai/inference/go/openai/v1"
api_key = "sk-go"
model = "deepseek-v4.1-flash"

[[bots]]
id = "main"
bot_token = "1:abc"
allowed_user_ids = [1]

[general]
default_provider = "opencode"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let (providers, default, _) = cfg.build_providers().unwrap();
        assert_eq!(default, "opencode");
        let oc = providers.iter().find(|p| p.name == "opencode").unwrap();
        assert_eq!(oc.provider_type, ProviderType::OpenCode);
        assert!(!oc.base_url.is_empty());
        assert_eq!(oc.api_key.as_deref(), Some("sk-go"));
    }

    #[test]
    fn build_providers_rejects_xai_as_default_without_key() {
        let toml = r#"
[openrouter]
api_key = "sk-test"
model = "deepseek/deepseek-chat"

[[provider]]
name = "xai"
type = "xai"
api_key = ""
model = "grok-4.7"

[[bots]]
id = "main"
bot_token = "1:abc"
allowed_user_ids = [1]

[general]
default_provider = "xai"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(
            err.contains("xAI") && (err.contains("api_key") || err.contains("base_url")),
            "{err}"
        );
    }

    #[test]
    fn build_providers_allows_xai_as_default_when_configured() {
        let toml = r#"
[openrouter]
api_key = "sk-test"
model = "deepseek/deepseek-chat"

[[provider]]
name = "xai"
type = "xai"
api_key = "sk-xai-test"
model = "grok-4.7"

[[bots]]
id = "main"
bot_token = "1:abc"
allowed_user_ids = [1]

[general]
default_provider = "xai"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let (providers, default, _) = cfg.build_providers().unwrap();
        assert_eq!(default, "xai");
        let xai = providers.iter().find(|p| p.name == "xai").unwrap();
        assert_eq!(xai.provider_type, ProviderType::Xai);
        assert_eq!(xai.base_url, crate::xai::DEFAULT_BASE);
        assert_eq!(xai.model, "grok-4.7");
        assert_eq!(xai.api_key.as_deref(), Some("sk-xai-test"));
    }

    #[test]
    fn opencode_active_without_openrouter_table_boots() {
        let toml = r#"
            default_provider = "opencode"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [[provider]]
            name = "opencode"
            type = "opencode"
            base_url = "https://opencode.ai/inference/go/openai/v1"
            api_key = "sk-go"
            model = "deepseek-v4.1-flash"
        "#;
        let cfg: Config = toml::from_str(toml).expect("missing [openrouter] must parse");
        assert_eq!(cfg.default_provider.as_deref(), Some("opencode"));
        assert!(cfg.openrouter.api_key.is_empty());
        assert_eq!(cfg.openrouter.model, default_model());
        assert_eq!(cfg.openrouter.base_url, default_base_url());
        assert_eq!(cfg.openrouter.max_tokens, default_max_tokens());
        assert_eq!(cfg.system_prompt_source(), SystemPromptSource::Builtin);
        assert!(cfg.openrouter.system_prompt_file.is_none());
        let (providers, default_name, _) = cfg.build_providers().expect("opencode Active boots");
        assert_eq!(default_name, "opencode");
        assert!(
            providers.iter().all(|p| p.name != "openrouter"),
            "empty legacy key must not synthesize an unusable openrouter provider"
        );
    }

    #[test]
    fn ollama_only_without_openrouter_table_boots() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [[provider]]
            name = "ollama"
            type = "ollama"
            base_url = "http://127.0.0.1:11434/v1"
            model = "llama3.2:latest"
        "#;
        let cfg: Config = toml::from_str(toml).expect("missing [openrouter] must parse");
        assert!(cfg.default_provider.is_none());
        assert!(cfg.openrouter.api_key.is_empty());
        let (providers, default_name, _) = cfg.build_providers().expect("ollama-only boots");
        assert_eq!(default_name, "ollama");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].name, "ollama");
    }

    #[test]
    fn openrouter_active_without_api_key_names_the_key() {
        let toml = r#"
            default_provider = "openrouter"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [[provider]]
            name = "ollama"
            type = "ollama"
            base_url = "http://127.0.0.1:11434/v1"
            model = "llama3.2:latest"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(
            err.contains("[openrouter].api_key"),
            "expected the missing key to be named, got: {err}"
        );
    }

    #[test]
    fn openrouter_providers_zero_without_api_key_names_the_key() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let err = cfg.build_providers().unwrap_err().to_string();
        assert!(
            err.contains("[openrouter].api_key"),
            "providers[0] compat openrouter with no key must name it, got: {err}"
        );
    }

    #[test]
    fn existing_openrouter_table_loads_unchanged() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "sk-existing"
            model = "deepseek/deepseek-v4.1-flash"
            base_url = "https://openrouter.ai/api/v1"
            max_tokens = 2048
            system_prompt = "Stay sharp."
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.openrouter.api_key, "sk-existing");
        assert_eq!(cfg.openrouter.model, "deepseek/deepseek-v4.1-flash");
        assert_eq!(cfg.openrouter.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.openrouter.max_tokens, 2048);
        assert_eq!(cfg.openrouter.system_prompt, "Stay sharp.");
        assert_eq!(cfg.system_prompt_source(), SystemPromptSource::Inline);
        let (providers, default_name, _) = cfg.build_providers().unwrap();
        assert_eq!(default_name, "openrouter");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].name, "openrouter");
        assert_eq!(providers[0].api_key.as_deref(), Some("sk-existing"));
        assert_eq!(providers[0].model, "deepseek/deepseek-v4.1-flash");
        assert_eq!(providers[0].max_tokens, 2048);
    }

    #[test]
    fn secret_openrouter_api_key_ref_still_boots() {
        let toml = r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "secret:openrouter.api_key"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.openrouter.api_key, "secret:openrouter.api_key");
        let (providers, default_name, _) = cfg.build_providers().unwrap();
        assert_eq!(default_name, "openrouter");
        assert_eq!(
            providers[0].api_key.as_deref(),
            Some("secret:openrouter.api_key")
        );
    }

    #[test]
    fn explicit_openrouter_provider_without_legacy_table_boots() {
        let toml = r#"
            default_provider = "openrouter"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [[provider]]
            name = "openrouter"
            type = "openrouter"
            base_url = "https://openrouter.ai/api/v1"
            api_key = "sk-explicit"
            model = "openai/gpt-4o"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let (providers, default_name, _) = cfg.build_providers().unwrap();
        assert_eq!(default_name, "openrouter");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].api_key.as_deref(), Some("sk-explicit"));
        assert_eq!(providers[0].model, "openai/gpt-4o");
    }

    #[test]
    fn reject_duplicate_bot_id() {
        let mut cfg: Config = toml::from_str(
            r#"
            [[bots]]
            id = "main"
            bot_token = "tok-a"
            allowed_user_ids = [1]
            [[bots]]
            id = "main"
            bot_token = "tok-b"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        let err = cfg.normalize_bots().unwrap_err().to_string();
        assert!(
            err.contains("duplicate bots[].id"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reject_duplicate_bot_token() {
        let mut cfg: Config = toml::from_str(
            r#"
            [[bots]]
            id = "a"
            bot_token = "same-tok"
            allowed_user_ids = [1]
            [[bots]]
            id = "b"
            bot_token = "same-tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        let err = cfg.normalize_bots().unwrap_err().to_string();
        assert!(
            err.contains("duplicate bots[].bot_token"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reject_empty_bot_id() {
        let mut cfg: Config = toml::from_str(
            r#"
            [[bots]]
            id = "  "
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        let err = cfg.normalize_bots().unwrap_err().to_string();
        assert!(err.contains("id must be a non-empty"), "unexpected: {err}");
    }

    #[test]
    fn reject_missing_bots_and_telegram() {
        let mut cfg: Config = toml::from_str(
            r#"
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        let err = cfg.normalize_bots().unwrap_err().to_string();
        assert!(
            err.contains("no bots configured"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn load_normalizes_legacy_telegram() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let cfg_path = tmp.path().join("config.toml");
        let toml = format!(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [general]
            home = '{}'
            "#,
            home.display()
        );
        std::fs::write(&cfg_path, toml).unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        assert_eq!(cfg.bots.len(), 1);
        assert_eq!(cfg.bots[0].id, "default");
        assert_eq!(cfg.bots[0].persona, "main");
    }

    #[test]
    fn load_normalizes_bots_only_config() {
        let _env = isolate_home_env();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".rustfox");
        let cfg_path = tmp.path().join("config.toml");
        let toml = format!(
            r#"
            [[bots]]
            id = "main"
            bot_token = "tok-main"
            allowed_user_ids = [5]
            persona = "main"
            [openrouter]
            api_key = "key"
            [general]
            home = '{}'
            "#,
            home.display()
        );
        std::fs::write(&cfg_path, toml).unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        assert_eq!(cfg.bots[0].id, "main");
        assert_eq!(cfg.telegram.bot_token, "tok-main");
        assert_eq!(cfg.telegram.allowed_user_ids, vec![5]);
    }

    #[test]
    fn reject_empty_allowed_user_ids_on_bots() {
        let mut cfg: Config = toml::from_str(
            r#"
            [[bots]]
            id = "researcher"
            bot_token = "tok-r"
            allowed_user_ids = []
            persona = "researcher"
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        let err = cfg.normalize_bots().unwrap_err().to_string();
        assert!(
            err.contains("allowed_user_ids") && err.contains("researcher"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reject_empty_allowed_user_ids_on_legacy_telegram() {
        let mut cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = []
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        let err = cfg.normalize_bots().unwrap_err().to_string();
        assert!(
            err.contains("allowed_user_ids") && err.contains("default"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn non_empty_allowed_user_ids_still_ok() {
        let mut cfg: Config = toml::from_str(
            r#"
            [[bots]]
            id = "main"
            bot_token = "tok-a"
            allowed_user_ids = [1]
            [[bots]]
            id = "researcher"
            bot_token = "tok-b"
            allowed_user_ids = [1, 2]
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        cfg.normalize_bots()
            .expect("non-empty allowlists must pass");
        assert_eq!(cfg.bots.len(), 2);
        assert_eq!(cfg.bots[0].allowed_user_ids, vec![1]);
        assert_eq!(cfg.bots[1].allowed_user_ids, vec![1, 2]);
    }

    #[test]
    fn resolves_telegram_api_base_url() {
        assert_eq!(
            telegram_api_base_url(None),
            crate::utils::rich_sender::DEFAULT_API_BASE
        );
        assert_eq!(
            telegram_api_base_url(Some("http://127.0.0.1:8081/")),
            "http://127.0.0.1:8081"
        );
        assert_eq!(
            telegram_api_base_url(Some("  ")),
            crate::utils::rich_sender::DEFAULT_API_BASE
        );
    }

    #[test]
    fn telegram_api_base_url_survives_bots_normalize() {
        let cfg = parse_and_normalize(
            r#"
            [telegram]
            api_base_url = "http://bot-api.local:8081/"
            [[bots]]
            id = "main"
            bot_token = "tok-main"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            "#,
        );
        assert_eq!(
            cfg.telegram.api_base_url.as_deref(),
            Some("http://bot-api.local:8081/")
        );
        assert_eq!(
            telegram_api_base_url(cfg.telegram.api_base_url.as_deref()),
            "http://bot-api.local:8081"
        );
        // Shim token refreshed from bots, but api_base_url preserved.
        assert_eq!(cfg.telegram.bot_token, "tok-main");
    }

    // ── ADR-0024 scheduler.run_timeout_secs ───────────────────────────

    #[test]
    fn scheduler_run_timeout_default_is_900() {
        let cfg: Config = toml::from_str(base_toml()).unwrap();
        assert_eq!(cfg.scheduler.run_timeout_secs, 900);
        assert_eq!(cfg.scheduler_run_timeout_secs(), 900);
    }

    #[test]
    fn scheduler_run_timeout_zero_becomes_default() {
        let mut cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [scheduler]
            run_timeout_secs = 0
            "#,
        )
        .unwrap();
        cfg.scheduler.normalize().unwrap();
        assert_eq!(cfg.scheduler.run_timeout_secs, 900);
    }

    #[test]
    fn scheduler_run_timeout_rejects_below_floor() {
        for bad in [1u64, 30, 59] {
            let mut cfg = SchedulerConfig {
                run_timeout_secs: bad,
                ..SchedulerConfig::default()
            };
            let err = cfg.normalize().unwrap_err().to_string();
            assert!(
                err.contains("run_timeout_secs") && err.contains("60"),
                "bad={bad} err={err}"
            );
        }
    }

    #[test]
    fn scheduler_run_timeout_accepts_floor_and_above() {
        for ok in [60u64, 120, 900, 3600] {
            let mut cfg = SchedulerConfig {
                run_timeout_secs: ok,
                ..SchedulerConfig::default()
            };
            cfg.normalize().unwrap();
            assert_eq!(cfg.run_timeout_secs, ok);
        }
    }

    #[test]
    fn scheduler_run_timeout_loads_from_toml() {
        let mut cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [scheduler]
            run_timeout_secs = 120
            "#,
        )
        .unwrap();
        cfg.scheduler.normalize().unwrap();
        assert_eq!(cfg.scheduler_run_timeout_secs(), 120);
        assert_eq!(cfg.scheduler_lane_wait_timeout_secs(), 1800);
    }

    #[test]
    fn scheduler_lane_wait_timeout_default_is_1800() {
        let cfg: Config = toml::from_str(base_toml()).unwrap();
        assert_eq!(cfg.scheduler.lane_wait_timeout_secs, 1800);
        assert_eq!(cfg.scheduler_lane_wait_timeout_secs(), 1800);
    }

    #[test]
    fn scheduler_lane_wait_timeout_zero_becomes_default() {
        let mut cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [scheduler]
            lane_wait_timeout_secs = 0
            "#,
        )
        .unwrap();
        cfg.scheduler.normalize().unwrap();
        assert_eq!(cfg.scheduler.lane_wait_timeout_secs, 1800);
        assert_eq!(cfg.scheduler_lane_wait_timeout_secs(), 1800);
    }

    #[test]
    fn scheduler_lane_wait_timeout_loads_from_toml() {
        let mut cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [scheduler]
            lane_wait_timeout_secs = 600
            "#,
        )
        .unwrap();
        cfg.scheduler.normalize().unwrap();
        assert_eq!(cfg.scheduler_lane_wait_timeout_secs(), 600);
    }

    // ADR-0025 tests 8, 10: missing mode ⇒ trusted
    #[test]
    fn sandbox_mode_missing_is_trusted() {
        let cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandbox.mode, crate::sandbox::SandboxMode::Trusted);
    }

    #[test]
    fn sandbox_mode_explicit_sandbox() {
        let cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            allowed_directory = "/tmp"
            mode = "sandbox"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandbox.mode, crate::sandbox::SandboxMode::Sandbox);
    }

    #[test]
    fn sandbox_mode_explicit_trusted() {
        let cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            [sandbox]
            mode = "trusted"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandbox.mode, crate::sandbox::SandboxMode::Trusted);
    }

    #[test]
    fn sandbox_section_absent_mode_is_trusted() {
        let cfg: Config = toml::from_str(
            r#"
            [telegram]
            bot_token = "tok"
            allowed_user_ids = [1]
            [openrouter]
            api_key = "key"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandbox.mode, crate::sandbox::SandboxMode::Trusted);
    }
}
