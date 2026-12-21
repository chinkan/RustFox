//! ADR-0077 start-of-turn residual judgement and P3 boundary rules.
//!
//! Host tables in [`crate::background`] still decide with no model call.
//! A residual turn asks the already-configured local chat model for Short or
//! Long. The call uses that model's existing HTTP client timeout
//! (`[agent] llm_request_timeout_secs`). There is no separate residual budget.

use crate::background::TurnLength;
use crate::llm::{is_tool_weak_provider, ChatMessage, LlmClient, MessageContent};
use crate::provider::ProviderRegistry;
use crate::scheduler::checkpoint::{
    find_dangling_tool_ids, CheckpointStopKind, TranscriptCheckpoint,
};

pub const DETACH_TOOL: &str = "detach_remaining_to_background";

/// P3 jobs are not resume-after-restart. The tool cannot set the flag.
pub fn detach_restart_resumable() -> bool {
    false
}

const RESIDUAL_SYSTEM: &str = "\
Classify the next user utterance as Short or Long. \
Reply with exactly one word: Short or Long. \
Long means the utterance should produce a deliverable and should not block the next short question. \
Short means it should stay on the interactive lane. \
The utterance may be Cantonese, Traditional Chinese, or English. \
Do not explain. Do not call tools.";

/// Messages for one residual call. The user message is the utterance only.
pub fn residual_messages(utterance: &str) -> Vec<ChatMessage> {
    vec![
        ChatMessage {
            role: "system".to_string(),
            content: Some(MessageContent::from_text(RESIDUAL_SYSTEM)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        },
        ChatMessage {
            role: "user".to_string(),
            content: Some(MessageContent::from_text(utterance)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        },
    ]
}

/// Accept only Short or Long. Anything else, including uncertainty, is `None`
/// so the caller fails closed to Short.
pub fn parse_residual_label(raw: &str) -> Option<TurnLength> {
    let cleaned = strip_think(raw);
    let label = cleaned
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '`')
        .trim();
    if label.eq_ignore_ascii_case("short") {
        Some(TurnLength::Short)
    } else if label.eq_ignore_ascii_case("long") {
        Some(TurnLength::Long)
    } else {
        None
    }
}

fn strip_think(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "<think>".len()..];
        if let Some(end) = after.find("</think>") {
            rest = &after[end + "</think>".len()..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// Qualified id of the already-configured local chat / Ollama model.
///
/// Prefers the active model when that provider is local. Otherwise the first
/// configured local provider's default model. Cloud-only registries return
/// `None` (fail closed, no call, no new model slot).
pub fn local_chat_model(registry: &ProviderRegistry, active_model: &str) -> Option<String> {
    let (active, rest) = registry.resolve_model(active_model);
    if is_tool_weak_provider(active.config()) {
        let model = if rest.is_empty() {
            active.default_model()
        } else {
            rest
        };
        return Some(format!("{}/{}", active.name(), model));
    }
    let mut names = registry.provider_names();
    names.sort();
    for name in names {
        let provider = registry.get_provider(&name)?;
        if is_tool_weak_provider(provider.config()) {
            return Some(format!("{}/{}", provider.name(), provider.default_model()));
        }
    }
    None
}

/// One residual judgement. Missing model, error, timeout, and non-labels are Short.
///
/// The HTTP deadline is the client's existing request timeout. This function
/// does not add a millisecond budget and does not walk the fallback chain.
pub async fn judge_residual_turn(
    llm: &LlmClient,
    registry: &ProviderRegistry,
    active_model: &str,
    utterance: &str,
) -> TurnLength {
    let Some(model) = local_chat_model(registry, active_model) else {
        return TurnLength::Short;
    };
    match llm
        .complete_text_no_fallback(&residual_messages(utterance), &model)
        .await
    {
        Ok(text) => parse_residual_label(&text).unwrap_or(TurnLength::Short),
        Err(err) => {
            tracing::warn!(error = %err, "residual judgement failed closed to Short");
            TurnLength::Short
        }
    }
}

#[derive(Debug, Clone)]
pub struct P3Boundary {
    pub interactive: bool,
    pub completed_tools: u32,
    pub tool_in_flight: bool,
    pub llm_stream: bool,
    pub already_detached: bool,
    pub objective: String,
}

pub fn remaining_objective(args: &serde_json::Value) -> String {
    for key in ["remaining_objective", "remaining-objective"] {
        if let Some(text) = args.get(key).and_then(|value| value.as_str()) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

/// `None` means the host may hand the snapshot to Hub.
pub fn p3_reject(boundary: &P3Boundary) -> Option<&'static str> {
    if !boundary.interactive {
        return Some("detach_remaining_to_background is only available on an interactive turn");
    }
    if boundary.llm_stream {
        return Some("detach_remaining_to_background was rejected during an LLM stream");
    }
    if boundary.tool_in_flight {
        return Some(
            "detach_remaining_to_background was rejected because a tool is still in flight",
        );
    }
    if boundary.already_detached {
        return Some("detach_remaining_to_background already succeeded for this turn");
    }
    if boundary.completed_tools == 0 {
        return Some(
            "detach_remaining_to_background requires a completed tool in this interactive turn",
        );
    }
    if boundary.objective.trim().is_empty() {
        return Some("detach_remaining_to_background requires remaining_objective");
    }
    None
}

/// In-memory transcript at the completed-tool boundary, plus the model's
/// remaining objective. Does not read or require a durable checkpoint.
pub fn p3_seed(transcript: &[ChatMessage], objective: &str) -> TranscriptCheckpoint {
    let mut messages = transcript.to_vec();
    for id in find_dangling_tool_ids(&messages) {
        messages.push(ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::from_text(
                "Detached to a background job. Continue the remaining objective.",
            )),
            tool_calls: None,
            tool_call_id: Some(id),
            reasoning_content: None,
        });
    }
    messages.push(ChatMessage {
        role: "user".to_string(),
        content: Some(MessageContent::from_text(objective)),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    });
    TranscriptCheckpoint::from_messages(messages, 0, CheckpointStopKind::Other)
}

pub const DIRECT_EXECUTE_REJECT: &str =
    "detach_remaining_to_background is only accepted by the host at a completed-tool boundary";

pub const RESIDUAL_BUSY: &str = "residual judgement in flight";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderType;
    use crate::provider::{OllamaProvider, OpenRouterProvider, ProviderConfig};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn cfg(name: &str, kind: ProviderType, url: &str, model: &str) -> ProviderConfig {
        ProviderConfig {
            name: name.to_string(),
            provider_type: kind,
            base_url: url.to_string(),
            api_key: Some("k".into()),
            default_model: model.to_string(),
            supports_vision: false,
            max_tokens: 32,
            discover_models: false,
            context_window: 1024,
            context_window_cache: Arc::new(RwLock::new(None)),
            parse_retry_limit: 0,
            rate_limit_retry_limit: 0,
            extra_headers: vec![],
            think: None,
        }
    }

    fn registry(ollama: bool, url: &str) -> Arc<ProviderRegistry> {
        let mut providers: HashMap<String, Arc<dyn crate::provider::Provider>> = HashMap::new();
        let cloud = Arc::new(OpenRouterProvider::new(cfg(
            "openrouter",
            ProviderType::OpenRouter,
            url,
            "cloud",
        )));
        providers.insert("openrouter".into(), cloud);
        let default = if ollama {
            let local = Arc::new(OllamaProvider::new(cfg(
                "ollama",
                ProviderType::Ollama,
                url,
                "qwen",
            )));
            providers.insert("ollama".into(), local);
            "ollama".to_string()
        } else {
            "openrouter".to_string()
        };
        Arc::new(ProviderRegistry::new(providers, default))
    }

    fn boundary(objective: &str) -> P3Boundary {
        P3Boundary {
            interactive: true,
            completed_tools: 1,
            tool_in_flight: false,
            llm_stream: false,
            already_detached: false,
            objective: objective.to_string(),
        }
    }

    #[test]
    fn label_accepts_only_short_or_long() {
        assert_eq!(parse_residual_label("Long"), Some(TurnLength::Long));
        assert_eq!(parse_residual_label("  short \n"), Some(TurnLength::Short));
        assert_eq!(parse_residual_label("LONG"), Some(TurnLength::Long));
        assert_eq!(parse_residual_label("\"Short\""), Some(TurnLength::Short));
        assert_eq!(
            parse_residual_label("<think>hmm</think>\nLong"),
            Some(TurnLength::Long)
        );
        assert_eq!(parse_residual_label("maybe Long"), None);
        assert_eq!(parse_residual_label("Long."), None);
        assert_eq!(parse_residual_label("unsure"), None);
        assert_eq!(parse_residual_label(""), None);
        assert_eq!(parse_residual_label("garbage"), None);
    }

    #[test]
    fn residual_messages_are_the_utterance_only() {
        let utterance = "幫我研究下把天氣預報變成 visualize 可閱讀性高嘅圖或其他顯示方法";
        let messages = residual_messages(utterance);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert!(messages[0]
            .content
            .as_ref()
            .unwrap()
            .as_text()
            .contains("Short or Long"));
        assert!(messages[0]
            .content
            .as_ref()
            .unwrap()
            .as_text()
            .contains("Cantonese"));
        assert!(!messages[0]
            .content
            .as_ref()
            .unwrap()
            .as_text()
            .contains(utterance));
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].content.as_ref().unwrap().as_text(), utterance);
        assert!(messages.iter().all(|m| m.tool_calls.is_none()));
    }

    #[test]
    fn local_model_prefers_active_ollama_and_fails_closed_without_one() {
        let reg = registry(true, "http://127.0.0.1:9");
        assert_eq!(
            local_chat_model(&reg, "ollama/qwen3:8b").as_deref(),
            Some("ollama/qwen3:8b")
        );
        assert_eq!(
            local_chat_model(&reg, "openrouter/cloud").as_deref(),
            Some("ollama/qwen")
        );
        let cloud = registry(false, "http://127.0.0.1:9");
        assert!(local_chat_model(&cloud, "openrouter/cloud").is_none());
    }

    #[test]
    fn p3_boundary_rejects_early_inflight_and_stream() {
        let mut early = boundary("finish the chart");
        early.completed_tools = 0;
        assert!(p3_reject(&early).unwrap().contains("completed tool"));

        let mut inflight = boundary("finish the chart");
        inflight.tool_in_flight = true;
        assert!(p3_reject(&inflight).unwrap().contains("in flight"));

        let mut stream = boundary("finish the chart");
        stream.llm_stream = true;
        assert!(p3_reject(&stream).unwrap().contains("LLM stream"));

        let mut again = boundary("finish the chart");
        again.already_detached = true;
        assert!(p3_reject(&again).unwrap().contains("already succeeded"));

        let mut quiet = boundary("  ");
        assert!(p3_reject(&quiet).unwrap().contains("remaining_objective"));
        quiet.objective = "write the chart".into();
        assert!(p3_reject(&quiet).is_none());

        let mut background = boundary("write the chart");
        background.interactive = false;
        assert!(p3_reject(&background).unwrap().contains("interactive turn"));
    }

    #[test]
    fn p3_seed_keeps_the_transcript_and_objective_without_a_store() {
        let transcript = vec![
            ChatMessage {
                role: "user".into(),
                content: Some(MessageContent::from_text("research the weather display")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "tool".into(),
                content: Some(MessageContent::from_text("fetched the forecast")),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                reasoning_content: None,
            },
        ];
        let seed = p3_seed(&transcript, "draw the readable chart");
        let texts: Vec<_> = seed
            .messages
            .iter()
            .map(|m| m.content.as_ref().unwrap().as_text())
            .collect();
        assert!(texts.iter().any(|t| t.contains("fetched the forecast")));
        assert_eq!(texts.last().unwrap(), "draw the readable chart");
        assert!(seed.dangling_tool_ids.is_empty());
        assert!(!detach_restart_resumable());
    }

    #[test]
    fn remaining_objective_reads_either_key() {
        let snake = serde_json::json!({"remaining_objective": " draw it "});
        assert_eq!(remaining_objective(&snake), "draw it");
        let hyphen = serde_json::json!({"remaining-objective": "draw it"});
        assert_eq!(remaining_objective(&hyphen), "draw it");
        assert!(remaining_objective(&serde_json::json!({})).is_empty());
    }

    fn choice_body(content: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop"
            }]
        })
        .to_string()
    }

    #[tokio::test]
    async fn residual_call_sends_the_utterance_and_accepts_long() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(choice_body("Long")))
            .mount(&server)
            .await;
        let reg = registry(true, &server.uri());
        let llm = LlmClient::with_request_timeout_secs(Arc::clone(&reg), 5)
            .with_fallback_chain(vec!["openrouter/cloud".into()]);
        let utterance = "research a readable weather chart";
        let verdict = judge_residual_turn(&llm, &reg, "ollama/qwen", utterance).await;
        assert_eq!(verdict, TurnLength::Long);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert!(body.get("tools").is_none());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1]["content"], utterance);
        assert!(messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("Short or Long"));
    }

    #[tokio::test]
    async fn residual_garbage_error_and_missing_model_are_short() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(choice_body("maybe long")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        let reg = registry(true, &server.uri());
        let llm = LlmClient::with_request_timeout_secs(Arc::clone(&reg), 5)
            .with_fallback_chain(vec!["openrouter/cloud".into()]);
        assert_eq!(
            judge_residual_turn(&llm, &reg, "ollama/qwen", "draw a chart").await,
            TurnLength::Short
        );
        assert_eq!(
            judge_residual_turn(&llm, &reg, "ollama/qwen", "draw a chart").await,
            TurnLength::Short
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "errors must not walk the cloud fallback");

        let cloud_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(choice_body("Long")))
            .expect(0)
            .mount(&cloud_server)
            .await;
        let cloud = registry(false, &cloud_server.uri());
        let cloud_llm = LlmClient::with_request_timeout_secs(Arc::clone(&cloud), 5);
        assert_eq!(
            judge_residual_turn(&cloud_llm, &cloud, "openrouter/cloud", "draw a chart").await,
            TurnLength::Short
        );
    }

    #[tokio::test]
    async fn residual_waits_past_300ms_for_long() {
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(400))
                    .set_body_string(choice_body("Long")),
            )
            .mount(&server)
            .await;
        let reg = registry(true, &server.uri());
        let llm = LlmClient::with_request_timeout_secs(Arc::clone(&reg), 5);
        let verdict = judge_residual_turn(&llm, &reg, "ollama/qwen", "draw a chart").await;
        assert_eq!(verdict, TurnLength::Long);
    }

    #[tokio::test(start_paused = true)]
    async fn residual_existing_request_timeout_is_short() {
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(60))
                    .set_body_string(choice_body("Long")),
            )
            .mount(&server)
            .await;
        let reg = registry(true, &server.uri());
        let llm = LlmClient::with_request_timeout_secs(Arc::clone(&reg), 1);
        let verdict = judge_residual_turn(&llm, &reg, "ollama/qwen", "draw a chart").await;
        assert_eq!(verdict, TurnLength::Short);
    }
}
