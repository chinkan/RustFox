//! Automatic tool retrieval ("tool RAG") for small-context models.
//!
//! Sending every builtin + MCP tool schema on every turn can consume most of
//! a local model's context window before the conversation even starts. This
//! module keeps a small resident core, retrieves the most relevant remaining
//! tools for the current request with a dependency-free lexical (BM25-style)
//! scorer, and exposes `search_tools` so the model can load anything the
//! automatic retrieval missed. Large-context models are untouched: routing
//! only activates when the estimated schema tokens exceed a fraction of the
//! target model's context window.
//!
//! The scorer is intentionally lexical rather than embedding-based: it needs
//! no extra model, no index files, and works for any MCP server the moment it
//! connects. Embeddings can replace `score_tools` later without changing the
//! routing contract.

use std::collections::{HashMap, HashSet};

use crate::llm::{ChatMessage, FunctionDefinition, ToolDefinition};

/// Name of the meta-tool the model can call to load more tools.
pub const SEARCH_TOOLS_NAME: &str = "search_tools";

/// Gate-required tools, selected before core/pinned/retrieved and exempt
/// from the pinned cap: `search_tools` is the escape hatch, and
/// `invoke_agent` is demanded by the work-verification gate, so no routed
/// set (primary or fallback reroute) may omit it when the catalog has it.
pub const REQUIRED_TOOLS: &[&str] = &[SEARCH_TOOLS_NAME, "invoke_agent"];

/// Tools that are always resident when routing is active. Deliberately small
/// and general: file access, command execution, memory, skills, and plans.
/// Large or specialised schemas (scheduling, soul editing, MCP) are
/// retrieved on demand instead.
pub const CORE_TOOLS: &[&str] = &[
    SEARCH_TOOLS_NAME,
    "read_file",
    "write_file",
    "list_files",
    "execute_command",
    "send_file",
    "remember",
    "recall",
    "search_memory",
    "read_skill_file",
    "plan_view",
    "plan_update",
];

/// Route only when all schemas together exceed this fraction of the window.
const ROUTE_TRIGGER_FRACTION: f64 = 0.25;
/// Never route a catalog this small in absolute terms, whatever the window:
/// retrieval overhead and missed-tool risk outweigh the saving.
const ROUTE_MIN_SCHEMA_TOKENS: usize = 8_192;
/// Target ceiling for the routed schema set, as a fraction of the window.
const ROUTED_BUDGET_FRACTION: f64 = 0.20;
/// Hard cap on automatically retrieved (non-core, non-pinned) tools.
const MAX_RETRIEVED: usize = 12;
/// Hard cap on pinned (sticky / explicitly loaded) non-core tools.
const MAX_PINNED: usize = 16;

/// Outcome of a routing decision, for logging and tests.
#[derive(Debug, Clone)]
pub struct RoutedTools {
    pub tools: Vec<ToolDefinition>,
    /// True when retrieval reduced the set; false = sent unchanged.
    pub routed: bool,
    pub total_tools: usize,
    pub total_schema_tokens: usize,
    pub sent_schema_tokens: usize,
}

/// Rough schema token estimate: serialized JSON chars / 3. JSON schemas
/// are punctuation- and identifier-dense and tokenize well under the
/// prose chars-per-token rate; /4 understated schema cost by roughly a
/// third and let message budgets assume space the schemas had already
/// taken. Conservative is the safe direction for a routing/budget gate.
pub fn estimate_schema_tokens(tools: &[ToolDefinition]) -> usize {
    tools.iter().map(estimate_one_schema_tokens).sum()
}

fn estimate_one_schema_tokens(tool: &ToolDefinition) -> usize {
    let json_len = serde_json::to_string(tool)
        .map(|s| s.chars().count())
        .unwrap_or(0);
    json_len.div_ceil(3)
}

/// Definition of the `search_tools` meta-tool injected while routing.
pub fn search_tools_definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDefinition {
            name: SEARCH_TOOLS_NAME.to_string(),
            description: "Search the full tool catalog and load matching tools for the next step. \
                          Use this when no currently available tool fits the task. \
                          Provide `query` (keywords describing the capability you need) \
                          and/or `names` (exact tool names). Loaded tools become callable \
                          on the next step."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords describing the capability needed, e.g. \"gmail search email\" or \"calendar create event\""
                    },
                    "names": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Exact tool names to load, if known"
                    }
                }
            }),
        },
    }
}

/// Build the retrieval query from recent conversation: the latest user turns
/// (which include scheduled-task text) plus names of tools already called.
/// System prompt is excluded — it mentions everything and would drown the
/// signal.
pub fn query_from_messages(messages: &[ChatMessage]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut user_turns = 0;
    for msg in messages.iter().rev() {
        match msg.role.as_str() {
            "user" if user_turns < 3 => {
                if let Some(content) = &msg.content {
                    let text = content.as_text();
                    if !text.trim().is_empty() {
                        parts.push(text);
                        user_turns += 1;
                    }
                }
            }
            "assistant" => {
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        parts.push(call.function.name.clone());
                    }
                }
            }
            _ => {}
        }
        if user_turns >= 3 && parts.len() > 8 {
            break;
        }
    }
    parts.reverse();
    parts.join("\n")
}

/// Decide which tools to send to a model with `context_window` tokens.
///
/// `pinned` names (tools already used this run, or loaded via `search_tools`)
/// stay resident. When the full set fits comfortably the input is returned
/// unchanged and no `search_tools` is injected.
pub fn route_tools(
    all: &[ToolDefinition],
    query: &str,
    context_window: usize,
    pinned: &HashSet<String>,
) -> RoutedTools {
    let total_schema_tokens = estimate_schema_tokens(all);
    let trigger = (context_window as f64 * ROUTE_TRIGGER_FRACTION) as usize;
    if context_window == 0 || total_schema_tokens <= trigger.max(ROUTE_MIN_SCHEMA_TOKENS) {
        return RoutedTools {
            tools: all.to_vec(),
            routed: false,
            total_tools: all.len(),
            total_schema_tokens,
            sent_schema_tokens: total_schema_tokens,
        };
    }

    let budget = ((context_window as f64 * ROUTED_BUDGET_FRACTION) as usize).max(1_024);
    let mut selected: Vec<ToolDefinition> = Vec::new();
    let mut selected_names: HashSet<String> = HashSet::new();
    let mut used_tokens = 0usize;

    let push = |tool: &ToolDefinition,
                selected: &mut Vec<ToolDefinition>,
                selected_names: &mut HashSet<String>,
                used_tokens: &mut usize| {
        if selected_names.insert(tool.function.name.clone()) {
            *used_tokens += estimate_one_schema_tokens(tool);
            selected.push(tool.clone());
        }
    };

    // 1. Gate-required tools first (search_tools escape hatch, then
    //    invoke_agent for the verification gate), exempt from the pinned
    //    cap and retrieval budget. Then resident core.
    push(
        &search_tools_definition(),
        &mut selected,
        &mut selected_names,
        &mut used_tokens,
    );
    for name in REQUIRED_TOOLS.iter().skip(1) {
        if let Some(tool) = all.iter().find(|t| &t.function.name == name) {
            push(tool, &mut selected, &mut selected_names, &mut used_tokens);
        }
    }
    for name in CORE_TOOLS.iter().skip(1) {
        if let Some(tool) = all.iter().find(|t| &t.function.name == name) {
            push(tool, &mut selected, &mut selected_names, &mut used_tokens);
        }
    }

    // 2. Pinned tools (sticky / explicitly loaded), most recent last in the
    //    caller's set ordering is unknown, so keep catalog order, capped.
    let mut pinned_count = 0;
    for tool in all {
        if pinned_count >= MAX_PINNED {
            break;
        }
        if pinned.contains(&tool.function.name) && !selected_names.contains(&tool.function.name) {
            push(tool, &mut selected, &mut selected_names, &mut used_tokens);
            pinned_count += 1;
        }
    }

    // 3. Retrieved tools by relevance, within count and token budgets.
    //    Core/pinned may already exceed the budget on tiny windows; they are
    //    kept regardless (reachability beats the soft budget), retrieval
    //    simply adds nothing more.
    let scored = score_tools(all, query);
    let mut retrieved = 0;
    for (idx, score) in scored {
        if retrieved >= MAX_RETRIEVED || used_tokens >= budget {
            break;
        }
        if score <= 0.0 {
            break;
        }
        let tool = &all[idx];
        if selected_names.contains(&tool.function.name) {
            continue;
        }
        let cost = estimate_one_schema_tokens(tool);
        if used_tokens + cost > budget && retrieved > 0 {
            continue;
        }
        push(tool, &mut selected, &mut selected_names, &mut used_tokens);
        retrieved += 1;
    }

    RoutedTools {
        sent_schema_tokens: used_tokens,
        tools: selected,
        routed: true,
        total_tools: all.len(),
        total_schema_tokens,
    }
}

/// Resolve a `search_tools` call against the full catalog: exact `names`
/// first, then top lexical matches for `query`. Returns matched tool names.
pub fn search_catalog(
    all: &[ToolDefinition],
    query: Option<&str>,
    names: &[String],
    limit: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for name in names {
        if all.iter().any(|t| &t.function.name == name) && seen.insert(name.clone()) {
            out.push(name.clone());
        }
    }
    if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
        for (idx, score) in score_tools(all, q) {
            if out.len() >= limit || score <= 0.0 {
                break;
            }
            let name = all[idx].function.name.clone();
            if name != SEARCH_TOOLS_NAME && seen.insert(name.clone()) {
                out.push(name);
            }
        }
    }
    out
}

/// Score every tool against `query`; returns (index, score) sorted desc.
/// BM25-flavoured: term frequency saturation + inverse document frequency,
/// with name tokens weighted above description/parameter tokens, plus an
/// exact-name boost so a query naming a tool always surfaces it.
fn score_tools(all: &[ToolDefinition], query: &str) -> Vec<(usize, f64)> {
    let query_terms = tokenize(query);
    if query_terms.is_empty() || all.is_empty() {
        return Vec::new();
    }
    let docs: Vec<HashMap<String, f64>> = all.iter().map(tool_term_weights).collect();
    let n = all.len() as f64;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for doc in &docs {
        for term in doc.keys() {
            *df.entry(term.as_str()).or_insert(0) += 1;
        }
    }

    let query_lower = query.to_lowercase();
    let mut scored: Vec<(usize, f64)> = docs
        .iter()
        .enumerate()
        .map(|(idx, doc)| {
            let mut score = 0.0;
            for term in &query_terms {
                if let Some(&weight) = doc.get(term) {
                    let docs_with = *df.get(term.as_str()).unwrap_or(&0) as f64;
                    let idf = ((n - docs_with + 0.5) / (docs_with + 0.5) + 1.0)
                        .ln()
                        .max(0.05);
                    // Saturating tf: repeated mentions help, with diminishing returns.
                    score += idf * (weight / (weight + 1.5));
                }
            }
            let name = &all[idx].function.name;
            if query_lower.contains(&name.to_lowercase()) {
                score += 10.0;
            }
            (idx, score)
        })
        .filter(|(_, s)| *s > 0.0)
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored
}

/// Weighted term map for one tool: name tokens count most, then parameter
/// names, then description text. MCP prefix segments (`mcp`, server name)
/// are included so "gmail …" matches `mcp_google-workspace_gmail_search`.
fn tool_term_weights(tool: &ToolDefinition) -> HashMap<String, f64> {
    let mut weights: HashMap<String, f64> = HashMap::new();
    let add = |text: &str, weight: f64, weights: &mut HashMap<String, f64>| {
        for term in tokenize(text) {
            *weights.entry(term).or_insert(0.0) += weight;
        }
    };
    add(&tool.function.name, 4.0, &mut weights);
    add(&tool.function.description, 1.0, &mut weights);
    collect_parameter_text(&tool.function.parameters, &mut |text| {
        add(text, 2.0, &mut weights);
    });
    weights
}

/// Walk a JSON-schema value collecting property names and descriptions.
fn collect_parameter_text(value: &serde_json::Value, sink: &mut impl FnMut(&str)) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                if key == "properties" {
                    if let serde_json::Value::Object(props) = val {
                        for prop_name in props.keys() {
                            sink(prop_name);
                        }
                    }
                }
                if key == "description" {
                    if let serde_json::Value::String(s) = val {
                        sink(s);
                    }
                }
                collect_parameter_text(val, sink);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_parameter_text(item, sink);
            }
        }
        _ => {}
    }
}

/// Tokenize for retrieval: lowercase, split snake_case / kebab / camelCase /
/// punctuation, drop 1-char latin tokens, and emit CJK bigrams so Chinese
/// queries match Chinese descriptions without a segmenter.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_was_lower = false;
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_word = |current: &mut String, tokens: &mut Vec<String>| {
        if current.chars().count() >= 2 {
            tokens.push(std::mem::take(current));
        } else {
            current.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, tokens: &mut Vec<String>| {
        if run.len() == 1 {
            tokens.push(run[0].to_string());
        } else {
            for pair in run.windows(2) {
                tokens.push(pair.iter().collect());
            }
        }
        run.clear();
    };

    for ch in text.chars() {
        if is_cjk(ch) {
            flush_word(&mut current, &mut tokens);
            cjk_run.push(ch);
            prev_was_lower = false;
        } else if ch.is_alphanumeric() {
            if !cjk_run.is_empty() {
                flush_cjk(&mut cjk_run, &mut tokens);
            }
            if ch.is_uppercase() && prev_was_lower {
                flush_word(&mut current, &mut tokens);
            }
            prev_was_lower = ch.is_lowercase() || ch.is_numeric();
            current.extend(ch.to_lowercase());
        } else {
            if !cjk_run.is_empty() {
                flush_cjk(&mut cjk_run, &mut tokens);
            }
            flush_word(&mut current, &mut tokens);
            prev_was_lower = false;
        }
    }
    if !cjk_run.is_empty() {
        flush_cjk(&mut cjk_run, &mut tokens);
    }
    flush_word(&mut current, &mut tokens);
    tokens
}

fn is_cjk(ch: char) -> bool {
    matches!(ch,
        '\u{4e00}'..='\u{9fff}'   // CJK unified
        | '\u{3400}'..='\u{4dbf}' // extension A
        | '\u{3040}'..='\u{30ff}' // hiragana + katakana
        | '\u{ac00}'..='\u{d7af}' // hangul
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: name.to_string(),
                description: description.to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "query": { "type": "string", "description": "search query" } }
                }),
            },
        }
    }

    /// 171 synthetic tools resembling Kan's builtin + MCP mix, each with a
    /// realistically sized description so schema tokens are non-trivial.
    fn synthetic_catalog() -> Vec<ToolDefinition> {
        let mut tools = vec![
            tool("read_file", "Read a file from the sandbox directory"),
            tool("write_file", "Write content to a file"),
            tool("list_files", "List files in a directory"),
            tool("execute_command", "Run a shell command in the sandbox"),
            tool("send_file", "Send a file to the user"),
            tool("remember", "Store a fact in long-term memory"),
            tool("recall", "Recall facts from memory"),
            tool("search_memory", "Search memory by keyword"),
            tool("read_skill_file", "Read a skill instruction file"),
            tool("plan_view", "View the current plan"),
            tool("plan_update", "Update the current plan"),
            tool(
                "schedule_task",
                "Schedule a recurring task with cron expression",
            ),
            tool("spawn_agents", "Spawn specialist subagents in parallel"),
            tool(
                "mcp_google-workspace_gmail_search",
                "Search Gmail messages by query, sender, subject",
            ),
            tool("mcp_google-workspace_gmail_send", "Send an email via Gmail"),
            tool(
                "mcp_google-workspace_calendar_list_events",
                "List Google Calendar events in a date range",
            ),
            tool(
                "mcp_google-workspace_calendar_create_event",
                "Create a Google Calendar event",
            ),
            tool(
                "mcp_google-workspace_drive_search",
                "Search Google Drive files by name",
            ),
            tool(
                "mcp_threads_search_posts",
                "Search Threads posts by keyword",
            ),
            tool("mcp_threads_publish_post", "Publish a post to Threads"),
        ];
        for i in 0..151 {
            tools.push(tool(
                &format!("mcp_misc_server_tool_{i}"),
                &format!(
                    "Miscellaneous capability number {i} for handling specialised \
                     workflow step {i} with configurable options and detailed \
                     behaviour descriptions that make the schema realistically long"
                ),
            ));
        }
        tools
    }

    fn names(routed: &RoutedTools) -> Vec<&str> {
        routed
            .tools
            .iter()
            .map(|t| t.function.name.as_str())
            .collect()
    }

    #[test]
    fn large_window_sends_all_unchanged() {
        let catalog = synthetic_catalog();
        let routed = route_tools(&catalog, "search gmail", 512_000, &HashSet::new());
        assert!(!routed.routed);
        assert_eq!(routed.tools.len(), catalog.len());
        assert!(!names(&routed).contains(&SEARCH_TOOLS_NAME));
    }

    #[test]
    fn small_window_routes_and_keeps_core() {
        let catalog = synthetic_catalog();
        let routed = route_tools(
            &catalog,
            "search my gmail for invoices",
            49_152,
            &HashSet::new(),
        );
        assert!(routed.routed);
        let sent = names(&routed);
        assert!(sent.contains(&SEARCH_TOOLS_NAME));
        assert!(sent.contains(&"read_file"));
        assert!(sent.contains(&"execute_command"));
        assert!(sent.contains(&"mcp_google-workspace_gmail_search"));
        assert!(routed.tools.len() < 30, "sent {}", routed.tools.len());
        assert!(routed.sent_schema_tokens < routed.total_schema_tokens / 3);
    }

    #[test]
    fn retrieval_matches_task_domain() {
        let catalog = synthetic_catalog();
        let cal = route_tools(
            &catalog,
            "create a calendar event tomorrow",
            49_152,
            &HashSet::new(),
        );
        assert!(names(&cal).contains(&"mcp_google-workspace_calendar_create_event"));
        let threads = route_tools(
            &catalog,
            "publish a post to threads",
            49_152,
            &HashSet::new(),
        );
        assert!(names(&threads).contains(&"mcp_threads_publish_post"));
        let drive = route_tools(
            &catalog,
            "find the file in google drive",
            49_152,
            &HashSet::new(),
        );
        assert!(names(&drive).contains(&"mcp_google-workspace_drive_search"));
    }

    #[test]
    fn pinned_tools_stay_resident() {
        let catalog = synthetic_catalog();
        let pinned: HashSet<String> = ["mcp_threads_publish_post".to_string()]
            .into_iter()
            .collect();
        let routed = route_tools(&catalog, "search gmail", 49_152, &pinned);
        assert!(names(&routed).contains(&"mcp_threads_publish_post"));
    }

    #[test]
    fn exact_name_query_surfaces_tool() {
        let catalog = synthetic_catalog();
        let found = search_catalog(&catalog, Some("schedule_task"), &[], 8);
        assert_eq!(found.first().map(String::as_str), Some("schedule_task"));
        let by_name = search_catalog(
            &catalog,
            None,
            &["spawn_agents".to_string(), "no_such_tool".to_string()],
            8,
        );
        assert_eq!(by_name, vec!["spawn_agents".to_string()]);
    }

    #[test]
    fn cjk_query_matches_cjk_description() {
        let mut catalog = synthetic_catalog();
        catalog.push(tool("mcp_weather_forecast", "查詢香港天氣預報同溫度"));
        let routed = route_tools(&catalog, "幫我查天氣預報", 49_152, &HashSet::new());
        assert!(names(&routed).contains(&"mcp_weather_forecast"));
        assert_eq!(tokenize("天氣預報"), vec!["天氣", "氣預", "預報"]);
    }

    #[test]
    fn tokenize_splits_snake_kebab_camel() {
        assert_eq!(
            tokenize("mcp_google-workspace_gmailSearch"),
            vec!["mcp", "google", "workspace", "gmail", "search"]
        );
    }

    #[test]
    fn query_from_messages_uses_user_turns_and_tool_names() {
        let msg = |role: &str, text: &str| ChatMessage {
            role: role.to_string(),
            content: Some(crate::llm::MessageContent::from_text(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        let messages = vec![
            msg(
                "system",
                "You can use gmail calendar drive threads everything",
            ),
            msg("user", "check my calendar"),
        ];
        let q = query_from_messages(&messages);
        assert!(q.contains("calendar"));
        assert!(!q.contains("everything"));
    }
    #[test]
    fn required_tools_survive_pinned_cap_and_fallback_reroute() {
        // >16 pinned tools ahead of invoke_agent in catalog order must not
        // evict the gate-required tool (or search_tools).
        let mut catalog = synthetic_catalog();
        catalog.push(tool(
            "invoke_agent",
            "Invoke a specialist agent such as verifier",
        ));
        let pinned: HashSet<String> = (0..40)
            .map(|i| format!("mcp_misc_server_tool_{i}"))
            .collect();
        let routed = route_tools(&catalog, "check schedule jobs", 49_152, &pinned);
        assert!(routed.routed);
        assert!(names(&routed).contains(&SEARCH_TOOLS_NAME));
        assert!(names(&routed).contains(&"invoke_agent"));

        // Fallback reroute: full set prepared for a large primary, then
        // re-routed for a small candidate with only transcript tools pinned
        // (invoke_agent not yet called) must still retain it.
        let primary = route_tools(&catalog, "check schedule jobs", 512_000, &HashSet::new());
        assert!(!primary.routed);
        let fallback = route_tools(
            &primary.tools,
            "check schedule jobs",
            49_152,
            &HashSet::new(),
        );
        assert!(fallback.routed);
        assert!(names(&fallback).contains(&SEARCH_TOOLS_NAME));
        assert!(names(&fallback).contains(&"invoke_agent"));

        // Rerouting an already-routed set to an even smaller window too.
        let smaller = route_tools(&routed.tools, "check schedule jobs", 16_384, &pinned);
        assert!(names(&smaller).contains(&"invoke_agent"));
    }

    #[test]
    fn pinned_invoke_agent_survives_routing_for_verification_gate() {
        let mut catalog = synthetic_catalog();
        catalog.push(tool(
            "invoke_agent",
            "Invoke a specialist agent such as verifier",
        ));
        let pinned: HashSet<String> = ["invoke_agent".to_string()].into_iter().collect();
        let routed = route_tools(&catalog, "check schedule jobs", 49_152, &pinned);
        assert!(routed.routed);
        assert!(names(&routed).contains(&"invoke_agent"));
    }
}
