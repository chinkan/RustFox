//! #231: AgenticLoop must break exact tool+args repetition (rewired LoopDetector).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rustfox::llm::{
    ChatCompletion, ChatMessage, FunctionCall, LlmClient, MessageContent, ToolCall, ToolDefinition,
};
use rustfox::loop_runner::{
    is_meta_token_filler, AgenticLoop, GuardKind, LoopConfig, LoopOutcome, MessageContainer,
    EMPTY_PROGRESS_CLARIFY,
};
use rustfox::mcp::McpManager;
use rustfox::platform::sender::{MessageFormat, PlatformMessageId, PlatformSender};
use rustfox::provider::{Provider, ProviderConfig, ProviderRegistry};
use rustfox::tool_registry::{ToolContext, ToolHandler, ToolRegistry, ToolUiMode};
use serde_json::{json, Value};

struct ScriptLlm {
    config: ProviderConfig,
    steps: Mutex<VecDeque<ChatMessage>>,
    calls: Arc<Mutex<usize>>,
}

fn client(steps: Vec<ChatMessage>, calls: Arc<Mutex<usize>>) -> LlmClient {
    let provider = Arc::new(ScriptLlm {
        config: ProviderConfig {
            name: "fixture".into(),
            provider_type: rustfox::config::ProviderType::OpenRouter,
            base_url: "http://fixture.invalid/v1".into(),
            api_key: None,
            default_model: "stub".into(),
            supports_vision: false,
            max_tokens: 64,
            discover_models: false,
            context_window: 4096,
            context_window_cache: Arc::new(tokio::sync::RwLock::new(None)),
            parse_retry_limit: 0,
            rate_limit_retry_limit: 0,
            extra_headers: vec![],
            think: None,
        },
        steps: Mutex::new(VecDeque::from(steps)),
        calls,
    });
    let mut providers = HashMap::new();
    providers.insert("fixture".to_string(), provider as Arc<dyn Provider>);
    LlmClient::new(Arc::new(ProviderRegistry::new(providers, "fixture".into())))
}

#[async_trait]
impl Provider for ScriptLlm {
    fn name(&self) -> &str {
        &self.config.name
    }
    fn default_model(&self) -> &str {
        &self.config.default_model
    }
    fn supports_vision(&self) -> bool {
        false
    }
    fn config(&self) -> &ProviderConfig {
        &self.config
    }
    async fn chat_completion(
        &self,
        _client: &reqwest::Client,
        _messages: &[ChatMessage],
        _tools: &[ToolDefinition],
        model: &str,
        _max_tokens: u32,
    ) -> anyhow::Result<ChatCompletion> {
        *self.calls.lock().unwrap() += 1;
        let message = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ChatMessage {
                role: "assistant".into(),
                content: Some(MessageContent::from_text("fallback-text")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        Ok(ChatCompletion {
            message,
            finish_reason: Some("stop".into()),
            model: model.to_string(),
        })
    }
    async fn list_models(&self, _client: &reqwest::Client) -> anyhow::Result<Vec<String>> {
        Ok(vec!["stub".into()])
    }
}

fn same_tool_step(id: &str) -> ChatMessage {
    ChatMessage {
        role: "assistant".into(),
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "spin_tool".into(),
                arguments: r#"{"x":1}"#.into(),
            },
        }]),
        tool_call_id: None,
        reasoning_content: None,
    }
}

struct SpinTool {
    execs: Arc<Mutex<usize>>,
}

#[async_trait]
impl ToolHandler for SpinTool {
    fn define(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            tool_type: "function".into(),
            function: rustfox::llm::FunctionDefinition {
                name: "spin_tool".into(),
                description: "repeats".into(),
                parameters: json!({"type": "object", "properties": {"x": {"type": "integer"}}}),
            },
        }]
    }
    async fn execute(&self, _: &str, _: Value, _: ToolContext) -> anyhow::Result<String> {
        *self.execs.lock().unwrap() += 1;
        Ok("same".into())
    }
}

struct NullSender;

#[async_trait]
impl PlatformSender for NullSender {
    async fn send_message(
        &self,
        _: &str,
        _: &str,
        _: MessageFormat,
    ) -> anyhow::Result<PlatformMessageId> {
        Ok("0".into())
    }
    async fn send_file(
        &self,
        _: &str,
        _: &std::path::Path,
        _: Option<&str>,
    ) -> anyhow::Result<PlatformMessageId> {
        Ok("0".into())
    }
    async fn show_cancel_button(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> anyhow::Result<PlatformMessageId> {
        Ok("0".into())
    }
    async fn edit_message(&self, _: &str, _: &PlatformMessageId, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_message(&self, _: &str, _: &PlatformMessageId) -> anyhow::Result<()> {
        Ok(())
    }
    async fn notify_shutdown(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn repeated_identical_tool_calls_stop_after_recoveries() {
    // threshold=3 → detect on 3rd identical record. Then nudge (no exec), clear.
    // After 2 recoveries, 3rd detection → FinalResponse stop.
    // Script enough identical tool steps to exceed recoveries without answering.
    let steps: Vec<_> = (0..12).map(|i| same_tool_step(&format!("t{i}"))).collect();
    let calls = Arc::new(Mutex::new(0usize));
    let execs = Arc::new(Mutex::new(0usize));
    let llm = client(steps, calls.clone());
    let mut tools = ToolRegistry::new();
    tools.register(Box::new(SpinTool {
        execs: execs.clone(),
    }));
    let mcp = McpManager::new();
    let cfg = LoopConfig {
        max_iterations: 40,
        empty_response_retry_limit: 1,
        context_window: 4096,
        loop_detection_enabled: true,
        loop_detection_threshold: 3,
        max_dispatches_per_subagent: 3,
        interactive_loop_callback: false,
        allowed_tools: None,
        langsmith_project: None,
        model: None,
        tool_event_tx: None,
        stream_token_tx: None,
        recovery_nudge: None,
        session_key: None,
        auto_continue_segments: 0,
    };
    let sender = NullSender;
    let loop_runner = AgenticLoop::new(
        &llm,
        &tools,
        &mcp,
        &cfg,
        None,
        None,
        None,
        &sender,
        Box::new(|uid, cid| ToolContext {
            sandbox_dir: std::path::PathBuf::from("/tmp"),
            home_dir: None,
            sender: Arc::new(NullSender),
            cancel_registry: Arc::new(rustfox::cancel_registry::CancelRegistry::new()),
            user_id: uid.into(),
            chat_id: cid.into(),
            bot_id: "main".into(),
            tool_ui_mode: ToolUiMode::Silent,
        }),
        None,
    );
    let mut msgs = MessageContainer::Plain(vec![ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::from_text("spin")),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }]);
    let outcome = loop_runner
        .run(&mut msgs, "u", "c")
        .await
        .expect("loop should return Ok");
    match outcome {
        LoopOutcome::FinalResponse {
            text,
            iterations,
            rewritten_by_guard,
            ..
        } => {
            assert!(rewritten_by_guard.is_none());
            assert!(
                text.contains("repeatedly") || text.contains("stopped"),
                "expected loop-stop message, got: {text}"
            );
            assert!(
                iterations < 40,
                "must stop before burning max_iterations; got {iterations}"
            );
        }
        other => panic!("expected FinalResponse stop, got {other:?}"),
    }
    let n_exec = *execs.lock().unwrap();
    let n_llm = *calls.lock().unwrap();
    // Executions happen only before each detection window fills; recoveries skip exec.
    assert!(
        n_exec < 20,
        "duplicate tools must not keep executing unbound; execs={n_exec} llm={n_llm}"
    );
    assert!(n_llm < 40, "LLM rounds must be bounded; llm={n_llm}");
}

/// ADR-0045 (B): N consecutive empty-progress iterations with loop_detection
/// enabled → clarify FinalResponse (bounded llm_call; no silent empty).
#[tokio::test]
async fn empty_progress_streak_forces_clarify_final_response() {
    // threshold=3 → clarify on 3rd consecutive empty (no tool calls / no text).
    // Script more empties than threshold so unbounded llm_call would be visible.
    let empty = ChatMessage {
        role: "assistant".into(),
        content: None,
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    };
    let steps: Vec<_> = (0..12).map(|_| empty.clone()).collect();
    let calls = Arc::new(Mutex::new(0usize));
    let llm = client(steps, calls.clone());
    let tools = ToolRegistry::new();
    let mcp = McpManager::new();
    let cfg = LoopConfig {
        max_iterations: 40,
        // High so empty_response_retry_limit does not preempt ADR-0045 (B).
        empty_response_retry_limit: 100,
        context_window: 4096,
        loop_detection_enabled: true,
        loop_detection_threshold: 3,
        max_dispatches_per_subagent: 3,
        interactive_loop_callback: false,
        allowed_tools: None,
        langsmith_project: None,
        model: None,
        tool_event_tx: None,
        stream_token_tx: None,
        recovery_nudge: None,
        session_key: None,
        auto_continue_segments: 0,
    };
    let sender = NullSender;
    let loop_runner = AgenticLoop::new(
        &llm,
        &tools,
        &mcp,
        &cfg,
        None,
        None,
        None,
        &sender,
        Box::new(|uid, cid| ToolContext {
            sandbox_dir: std::path::PathBuf::from("/tmp"),
            home_dir: None,
            sender: Arc::new(NullSender),
            cancel_registry: Arc::new(rustfox::cancel_registry::CancelRegistry::new()),
            user_id: uid.into(),
            chat_id: cid.into(),
            bot_id: "main".into(),
            tool_ui_mode: ToolUiMode::Silent,
        }),
        None,
    );
    let mut msgs = MessageContainer::Plain(vec![ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::from_text("resume")),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }]);
    let outcome = loop_runner
        .run(&mut msgs, "u", "c")
        .await
        .expect("loop should return Ok");
    match outcome {
        LoopOutcome::FinalResponse {
            text,
            iterations,
            rewritten_by_guard,
            ..
        } => {
            assert!(
                rewritten_by_guard.is_none(),
                "empty-progress force-clarify is not a guard rewrite"
            );
            assert!(
                text.contains("clarify") || text.contains("progress"),
                "expected empty-progress clarify FinalResponse, got: {text}"
            );
            assert!(
                !text.to_lowercase().contains("mcp") && !text.to_lowercase().contains("duplicate"),
                "clarify must not mention MCP/duplicate internals: {text}"
            );
            // threshold arms + nudges once (#315); still-empty on the next
            // iteration ships the fixed clarify (ADR-0045 B).
            assert_eq!(
                iterations, 4,
                "must stop after threshold arm+nudge then still-empty; got {iterations}"
            );
        }
        other => panic!("expected FinalResponse clarify, got {other:?}"),
    }
    let n_llm = *calls.lock().unwrap();
    assert!(
        n_llm <= 4,
        "llm_call must be bounded by threshold+nudge; llm={n_llm}"
    );
}

fn text_step(s: &str) -> ChatMessage {
    ChatMessage {
        role: "assistant".into(),
        content: Some(MessageContent::from_text(s)),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

fn base_loop_cfg() -> LoopConfig {
    LoopConfig {
        max_iterations: 10,
        empty_response_retry_limit: 100,
        context_window: 4096,
        loop_detection_enabled: true,
        loop_detection_threshold: 3,
        max_dispatches_per_subagent: 3,
        interactive_loop_callback: false,
        allowed_tools: None,
        langsmith_project: None,
        model: None,
        tool_event_tx: None,
        stream_token_tx: None,
        recovery_nudge: None,
        session_key: None,
        auto_continue_segments: 0,
    }
}

/// ADR-0045 / #298: single allowlist stub FinalResponse → abort→clarify.
#[tokio::test]
async fn meta_token_stub_forces_clarify_final_response() {
    let calls = Arc::new(Mutex::new(0usize));
    let llm = client(vec![text_step("Write.")], calls.clone());
    let tools = ToolRegistry::new();
    let mcp = McpManager::new();
    let cfg = base_loop_cfg();
    let sender = NullSender;
    let loop_runner = AgenticLoop::new(
        &llm,
        &tools,
        &mcp,
        &cfg,
        None,
        None,
        None,
        &sender,
        Box::new(|uid, cid| ToolContext {
            sandbox_dir: std::path::PathBuf::from("/tmp"),
            home_dir: None,
            sender: Arc::new(NullSender),
            cancel_registry: Arc::new(rustfox::cancel_registry::CancelRegistry::new()),
            user_id: uid.into(),
            chat_id: cid.into(),
            bot_id: "main".into(),
            tool_ui_mode: ToolUiMode::Silent,
        }),
        None,
    );
    let mut msgs = MessageContainer::Plain(vec![ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::from_text("do the thing")),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }]);
    let outcome = loop_runner
        .run(&mut msgs, "u", "c")
        .await
        .expect("loop should return Ok");
    match outcome {
        LoopOutcome::FinalResponse {
            text,
            iterations,
            rewritten_by_guard,
            ..
        } => {
            assert_eq!(rewritten_by_guard, Some(GuardKind::MetaFillerAbort));
            assert_eq!(text, EMPTY_PROGRESS_CLARIFY);
            assert!(
                !text.to_lowercase().contains("mcp")
                    && !text.to_lowercase().contains("deepseek")
                    && !text.to_lowercase().contains("opencode"),
                "clarify must not mention MCP/DeepSeek/internals: {text}"
            );
            assert_eq!(iterations, 1);
        }
        other => panic!("expected clarify FinalResponse, got {other:?}"),
    }
    assert_eq!(*calls.lock().unwrap(), 1);
}

/// ADR-0045 / #298: ≥3-line alternating stub streak → abort→clarify.
#[tokio::test]
async fn meta_token_streak_forces_clarify_final_response() {
    let calls = Arc::new(Mutex::new(0usize));
    let llm = client(vec![text_step("Emit.\nWrite.\nOk.")], calls.clone());
    let tools = ToolRegistry::new();
    let mcp = McpManager::new();
    let cfg = base_loop_cfg();
    let sender = NullSender;
    let loop_runner = AgenticLoop::new(
        &llm,
        &tools,
        &mcp,
        &cfg,
        None,
        None,
        None,
        &sender,
        Box::new(|uid, cid| ToolContext {
            sandbox_dir: std::path::PathBuf::from("/tmp"),
            home_dir: None,
            sender: Arc::new(NullSender),
            cancel_registry: Arc::new(rustfox::cancel_registry::CancelRegistry::new()),
            user_id: uid.into(),
            chat_id: cid.into(),
            bot_id: "main".into(),
            tool_ui_mode: ToolUiMode::Silent,
        }),
        None,
    );
    let mut msgs = MessageContainer::Plain(vec![ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::from_text("continue")),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }]);
    let outcome = loop_runner
        .run(&mut msgs, "u", "c")
        .await
        .expect("loop should return Ok");
    match outcome {
        LoopOutcome::FinalResponse {
            text,
            rewritten_by_guard,
            ..
        } => {
            assert_eq!(rewritten_by_guard, Some(GuardKind::MetaFillerAbort));
            assert_eq!(text, EMPTY_PROGRESS_CLARIFY);
        }
        other => panic!("expected clarify FinalResponse, got {other:?}"),
    }
}

/// ADR-0045 / #298: benign short substantive answer still FinalResponse.
#[tokio::test]
async fn benign_short_substantive_still_final_response() {
    let calls = Arc::new(Mutex::new(0usize));
    let llm = client(vec![text_step("Ok, I'll schedule that.")], calls.clone());
    let tools = ToolRegistry::new();
    let mcp = McpManager::new();
    let cfg = base_loop_cfg();
    let sender = NullSender;
    let loop_runner = AgenticLoop::new(
        &llm,
        &tools,
        &mcp,
        &cfg,
        None,
        None,
        None,
        &sender,
        Box::new(|uid, cid| ToolContext {
            sandbox_dir: std::path::PathBuf::from("/tmp"),
            home_dir: None,
            sender: Arc::new(NullSender),
            cancel_registry: Arc::new(rustfox::cancel_registry::CancelRegistry::new()),
            user_id: uid.into(),
            chat_id: cid.into(),
            bot_id: "main".into(),
            tool_ui_mode: ToolUiMode::Silent,
        }),
        None,
    );
    let mut msgs = MessageContainer::Plain(vec![ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::from_text("schedule it")),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }]);
    let outcome = loop_runner
        .run(&mut msgs, "u", "c")
        .await
        .expect("loop should return Ok");
    match outcome {
        LoopOutcome::FinalResponse {
            text,
            iterations,
            rewritten_by_guard,
            ..
        } => {
            assert!(rewritten_by_guard.is_none());
            assert_eq!(text, "Ok, I'll schedule that.");
            assert_ne!(text, EMPTY_PROGRESS_CLARIFY);
            assert_eq!(iterations, 1);
        }
        other => panic!("expected substantive FinalResponse, got {other:?}"),
    }
    assert!(!is_meta_token_filler("Ok, I'll schedule that."));
}

/// ADR-0045 / #298: "done" / "Done." are NOT allowlist stubs (Done omitted).
#[tokio::test]
async fn benign_done_still_final_response() {
    assert!(!is_meta_token_filler("done"));
    assert!(!is_meta_token_filler("Done"));
    assert!(!is_meta_token_filler("Done."));

    let calls = Arc::new(Mutex::new(0usize));
    let llm = client(vec![text_step("done")], calls.clone());
    let tools = ToolRegistry::new();
    let mcp = McpManager::new();
    let cfg = base_loop_cfg();
    let sender = NullSender;
    let loop_runner = AgenticLoop::new(
        &llm,
        &tools,
        &mcp,
        &cfg,
        None,
        None,
        None,
        &sender,
        Box::new(|uid, cid| ToolContext {
            sandbox_dir: std::path::PathBuf::from("/tmp"),
            home_dir: None,
            sender: Arc::new(NullSender),
            cancel_registry: Arc::new(rustfox::cancel_registry::CancelRegistry::new()),
            user_id: uid.into(),
            chat_id: cid.into(),
            bot_id: "main".into(),
            tool_ui_mode: ToolUiMode::Silent,
        }),
        None,
    );
    let mut msgs = MessageContainer::Plain(vec![ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::from_text("finish")),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }]);
    let outcome = loop_runner
        .run(&mut msgs, "u", "c")
        .await
        .expect("loop should return Ok");
    match outcome {
        LoopOutcome::FinalResponse {
            text,
            iterations,
            rewritten_by_guard,
            ..
        } => {
            assert!(rewritten_by_guard.is_none());
            assert_eq!(text, "done");
            assert_ne!(text, EMPTY_PROGRESS_CLARIFY);
            assert_eq!(iterations, 1);
        }
        other => panic!("expected FinalResponse done, got {other:?}"),
    }
}
