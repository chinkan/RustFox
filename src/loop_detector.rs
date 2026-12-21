use std::collections::VecDeque;

use crate::llm::ToolCall;

/// A recorded tool call in the rolling window.
#[derive(Debug, Clone)]
pub struct ToolCallRecord {
    pub tool_name: String,
    /// Hash of (tool_name + repetition key). For most tools the key is the
    /// normalized JSON arguments; for delegation tools it is the agent
    /// identity only (#469).
    pub args_hash: u64,
    /// Iteration index when this call was made.
    pub iteration: usize,
}

/// Information returned when a loop is detected.
#[derive(Debug, Clone)]
pub struct LoopInfo {
    pub tool_name: String,
    pub call_count: usize,
}

/// Detects exact-repetition loops in tool call sequences.
///
/// Maintains a rolling FIFO window of recent tool calls. A loop is declared
/// when the last N entries all have the same (tool_name, args_hash).
/// When `enabled` is false, `record` and `detect_loop` are no-ops and no
/// memory is allocated for the window.
pub struct LoopDetector {
    window: VecDeque<ToolCallRecord>,
    threshold: usize,
    enabled: bool,
}

impl LoopDetector {
    pub fn new(threshold: usize, enabled: bool) -> Self {
        let capacity = if enabled { threshold + 1 } else { 0 };
        Self {
            window: VecDeque::with_capacity(capacity),
            threshold,
            enabled,
        }
    }

    /// Normalize and hash tool call arguments for comparison.
    ///
    /// Sorts JSON keys alphabetically, trims whitespace, then computes a
    /// non-cryptographic hash of (tool_name + "|" + normalized_args).
    ///
    /// Delegation tools (`invoke_agent`, `spawn_agents`) are the exception
    /// (#469): only the dispatched agent identity is hashed, not the brief.
    /// A run that re-dispatches the same subagent with a differently worded
    /// prompt each time is still repeating itself, and hashing the full
    /// arguments made that pattern invisible to the detector. When no agent
    /// identity can be extracted (malformed arguments), this falls back to
    /// hashing the full arguments like any other tool.
    pub fn compute_hash(name: &str, arguments: &str) -> u64 {
        use std::hash::{Hash, Hasher};

        let parsed = serde_json::from_str::<serde_json::Value>(arguments).ok();
        let normalized = parsed
            .as_ref()
            .and_then(|value| delegation_identity(name, value))
            .unwrap_or_else(|| {
                parsed
                    .map(normalize_json_value)
                    .unwrap_or_else(|| arguments.trim().to_string())
            });

        let mut hasher = rustc_hash::FxHasher::default();
        name.hash(&mut hasher);
        "|".hash(&mut hasher);
        normalized.hash(&mut hasher);
        hasher.finish()
    }

    /// Record a batch of tool calls from one iteration.
    pub fn record(&mut self, tool_calls: &[ToolCall], iteration: usize) {
        if !self.enabled {
            return;
        }
        for tc in tool_calls {
            let hash = Self::compute_hash(&tc.function.name, &tc.function.arguments);
            self.window.push_back(ToolCallRecord {
                tool_name: tc.function.name.clone(),
                args_hash: hash,
                iteration,
            });
            while self.window.len() > self.threshold {
                self.window.pop_front();
            }
        }
    }

    /// Check whether a loop is currently detected.
    ///
    /// Returns `Some(LoopInfo)` when the last N entries all share the same
    /// (tool_name, args_hash), where N == threshold.
    pub fn detect_loop(&self) -> Option<LoopInfo> {
        if !self.enabled || self.window.len() < self.threshold {
            return None;
        }

        let first = self.window.front()?;
        let all_same = self.window.iter().all(|r| r.args_hash == first.args_hash);

        if all_same {
            Some(LoopInfo {
                tool_name: first.tool_name.clone(),
                call_count: self.window.len(),
            })
        } else {
            None
        }
    }

    /// Clear the window — used after user approves continuation.
    pub fn clear(&mut self) {
        self.window.clear();
    }
}

/// Repetition key for delegation tools: who is being dispatched, not what
/// they were asked (#469). `None` for other tools, or when the arguments do
/// not carry a usable agent identity, so the caller hashes the full args.
fn delegation_identity(name: &str, args: &serde_json::Value) -> Option<String> {
    let mut names: Vec<String> = delegation_dispatch_names(name, args)?
        .into_iter()
        .map(|name| {
            if name == AD_HOC_AGENT {
                name
            } else {
                format!("agent:{name}")
            }
        })
        .collect();
    // Sorted multiset: task order does not matter, but spawning the same
    // agent twice in one call differs from spawning it once.
    names.sort();
    if name == "invoke_agent" {
        names.into_iter().next()
    } else {
        serde_json::to_string(&names).ok()
    }
}

/// Marker identity shared by ad-hoc spawns (no agent/name).
pub(crate) const AD_HOC_AGENT: &str = "_ad_hoc_";

/// Agent names one delegation call dispatches, one entry per child (#468).
/// `None` for other tools, or when the arguments carry no usable identity
/// (the handler will error on those anyway, so they are not counted).
pub(crate) fn delegation_dispatch_names(
    name: &str,
    args: &serde_json::Value,
) -> Option<Vec<String>> {
    match name {
        // Mirror handle_invoke_agent_tool: bot wins over agent, agent over
        // skill; a blank winner is a missing name, not a fall-through.
        "invoke_agent" => {
            let agent = ["bot", "agent", "skill"]
                .iter()
                .find_map(|key| args.get(key).and_then(serde_json::Value::as_str))?
                .trim();
            if agent.is_empty() {
                return None;
            }
            Some(vec![agent.to_string()])
        }
        // Mirror spawn_plan::parse_spawn_tasks: a non-empty tasks array is
        // the batch, anything else is the single-task shorthand.
        "spawn_agents" => match args.get("tasks").and_then(|t| t.as_array()) {
            Some(tasks) if !tasks.is_empty() => Some(tasks.iter().map(spawn_task_name).collect()),
            Some(_) => None,
            None => Some(vec![spawn_task_name(args)]),
        },
        _ => None,
    }
}

/// One `spawn_agents` task's agent name. Mirrors spawn_plan::spawn_agent_name:
/// `agent` wins over `name`, blank strings mean an ad-hoc spawn.
fn spawn_task_name(task: &serde_json::Value) -> String {
    task.get("agent")
        .and_then(serde_json::Value::as_str)
        .or_else(|| task.get("name").and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| AD_HOC_AGENT.to_string())
}

/// Recursively sort all JSON object keys for deterministic comparison.
fn normalize_json_value(value: serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(String, String)> = map
                .into_iter()
                .map(|(k, v)| (k, normalize_json_value(v)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let inner: Vec<String> = entries
                .into_iter()
                .map(|(k, v)| format!("\"{}\":{}", k, v))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        serde_json::Value::Array(arr) => {
            let items: Vec<String> = arr.into_iter().map(normalize_json_value).collect();
            format!("[{}]", items.join(","))
        }
        serde_json::Value::String(s) => format!("\"{}\"", s.trim()),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, ToolCall};

    fn make_tool_call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: "test_id".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    #[test]
    fn test_compute_hash_same_args_same_hash() {
        let a = LoopDetector::compute_hash("read_file", r#"{"path": "foo.txt"}"#);
        let b = LoopDetector::compute_hash("read_file", r#"{"path": "foo.txt"}"#);
        assert_eq!(a, b);
    }

    #[test]
    fn test_compute_hash_different_args_different_hash() {
        let a = LoopDetector::compute_hash("read_file", r#"{"path": "a.txt"}"#);
        let b = LoopDetector::compute_hash("read_file", r#"{"path": "b.txt"}"#);
        assert_ne!(a, b);
    }

    #[test]
    fn test_compute_hash_key_order_invariance() {
        let a = LoopDetector::compute_hash("write_file", r#"{"content": "x", "path": "f.txt"}"#);
        let b = LoopDetector::compute_hash("write_file", r#"{"path": "f.txt", "content": "x"}"#);
        assert_eq!(a, b);
    }

    #[test]
    fn test_compute_hash_whitespace_invariance() {
        let a = LoopDetector::compute_hash("read_file", r#"{"path":"x"}"#);
        let b = LoopDetector::compute_hash("read_file", r#"{"path": "x"}"#);
        assert_eq!(a, b);
    }

    #[test]
    fn test_disabled_never_detects() {
        let mut d = LoopDetector::new(3, false);
        let tc = make_tool_call("read", r#"{"path":"x"}"#);
        d.record(std::slice::from_ref(&tc), 0);
        d.record(std::slice::from_ref(&tc), 1);
        d.record(std::slice::from_ref(&tc), 2);
        assert!(
            d.detect_loop().is_none(),
            "disabled detector should not detect"
        );
    }

    #[test]
    fn test_detect_below_threshold_returns_none() {
        let mut d = LoopDetector::new(3, true);
        d.record(&[make_tool_call("read", r#"{"path":"x"}"#)], 0);
        assert!(d.detect_loop().is_none());
    }

    #[test]
    fn test_detect_exact_threshold_detects() {
        let mut d = LoopDetector::new(3, true);
        let tc = make_tool_call("read", r#"{"path":"x"}"#);
        d.record(std::slice::from_ref(&tc), 0);
        d.record(std::slice::from_ref(&tc), 1);
        d.record(std::slice::from_ref(&tc), 2);
        let info = d.detect_loop().expect("loop should be detected");
        assert_eq!(info.tool_name, "read");
        assert_eq!(info.call_count, 3);
    }

    #[test]
    fn test_detect_three_different_returns_none() {
        let mut d = LoopDetector::new(3, true);
        d.record(&[make_tool_call("a", r#"{"path":"x"}"#)], 0);
        d.record(&[make_tool_call("b", r#"{"path":"x"}"#)], 1);
        d.record(&[make_tool_call("c", r#"{"path":"x"}"#)], 2);
        assert!(d.detect_loop().is_none());
    }

    #[test]
    fn test_clear_resets_detection() {
        let mut d = LoopDetector::new(3, true);
        let tc = make_tool_call("read", r#"{"path":"x"}"#);
        d.record(std::slice::from_ref(&tc), 0);
        d.record(std::slice::from_ref(&tc), 1);
        d.record(std::slice::from_ref(&tc), 2);
        assert!(d.detect_loop().is_some());
        d.clear();
        assert!(d.detect_loop().is_none());
    }

    #[test]
    fn test_detects_across_multiple_calls_per_iteration() {
        let mut d = LoopDetector::new(3, true);
        let tc = make_tool_call("read", r#"{"path":"x"}"#);
        // Two identical calls in iteration 0, one in iteration 1 = 3 total
        d.record(&[tc.clone(), tc.clone()], 0);
        d.record(std::slice::from_ref(&tc), 1);
        let info = d.detect_loop().expect("cross-turn loop detected");
        assert_eq!(info.tool_name, "read");
    }

    #[test]
    fn test_diff_tool_same_args_not_detected() {
        let mut d = LoopDetector::new(3, true);
        let tc_a = make_tool_call("read", r#"{"path":"x"}"#);
        let tc_b = make_tool_call("write", r#"{"path":"x"}"#);
        d.record(&[tc_a], 0);
        d.record(&[tc_b], 1);
        d.record(&[make_tool_call("read", r#"{"path":"x"}"#)], 2);
        assert!(d.detect_loop().is_none());
    }

    // #469: delegation tools hash the agent identity, not the brief.

    #[test]
    fn test_invoke_agent_same_name_different_prompts_detected() {
        let mut d = LoopDetector::new(3, true);
        for (i, prompt) in ["check the diff", "verify again", "one more pass"]
            .iter()
            .enumerate()
        {
            let args = format!(r#"{{"agent":"verifier","prompt":"{prompt}"}}"#);
            d.record(&[make_tool_call("invoke_agent", &args)], i);
        }
        let info = d.detect_loop().expect("re-dispatch loop detected");
        assert_eq!(info.tool_name, "invoke_agent");
        assert_eq!(info.call_count, 3);
    }

    #[test]
    fn test_invoke_agent_different_names_not_detected() {
        let mut d = LoopDetector::new(3, true);
        for (i, agent) in ["verifier", "researcher", "verifier"].iter().enumerate() {
            let args = format!(r#"{{"agent":"{agent}","prompt":"same brief"}}"#);
            d.record(&[make_tool_call("invoke_agent", &args)], i);
        }
        assert!(d.detect_loop().is_none());
    }

    #[test]
    fn test_invoke_agent_bot_synonym_matches_agent_name() {
        // bot= and agent= naming the same target are the same dispatch.
        let a = LoopDetector::compute_hash(
            "invoke_agent",
            r#"{"bot":"researcher","prompt":"look into X"}"#,
        );
        let b = LoopDetector::compute_hash(
            "invoke_agent",
            r#"{"agent":"researcher","prompt":"different brief","model":"ollama/qwen3"}"#,
        );
        assert_eq!(a, b);
    }

    #[test]
    fn test_invoke_agent_missing_name_falls_back_to_args() {
        let a = LoopDetector::compute_hash("invoke_agent", r#"{"prompt":"one"}"#);
        let b = LoopDetector::compute_hash("invoke_agent", r#"{"prompt":"two"}"#);
        assert_ne!(a, b);
    }

    #[test]
    fn test_spawn_agents_same_names_different_prompts_detected() {
        let mut d = LoopDetector::new(3, true);
        let batches = [
            r#"{"tasks":[{"agent":"verifier","prompt":"a"},{"name":"researcher","prompt":"b"}]}"#,
            // Same agents, swapped order, new briefs: still the same dispatch.
            r#"{"tasks":[{"agent":"researcher","prompt":"c"},{"agent":"verifier","prompt":"d"}]}"#,
            r#"{"tasks":[{"agent":"verifier","prompt":"e"},{"agent":"researcher","prompt":"f"}]}"#,
        ];
        for (i, args) in batches.iter().enumerate() {
            d.record(&[make_tool_call("spawn_agents", args)], i);
        }
        let info = d.detect_loop().expect("spawn re-dispatch loop detected");
        assert_eq!(info.tool_name, "spawn_agents");
    }

    #[test]
    fn test_spawn_agents_duplicate_name_differs_from_single() {
        let twice = LoopDetector::compute_hash(
            "spawn_agents",
            r#"{"tasks":[{"agent":"verifier","prompt":"a"},{"agent":"verifier","prompt":"b"}]}"#,
        );
        let once =
            LoopDetector::compute_hash("spawn_agents", r#"{"agent":"verifier","prompt":"a"}"#);
        assert_ne!(twice, once);
    }

    #[test]
    fn test_spawn_agents_adhoc_repeated_detected() {
        let mut d = LoopDetector::new(3, true);
        for (i, prompt) in ["draft one", "draft two", "draft three"].iter().enumerate() {
            let args = format!(r#"{{"system_prompt":"you are a writer","prompt":"{prompt}"}}"#);
            d.record(&[make_tool_call("spawn_agents", &args)], i);
        }
        assert!(d.detect_loop().is_some());
    }

    #[test]
    fn test_other_tools_still_hash_full_args() {
        // Differing args still mean differing work outside delegation tools.
        let a =
            LoopDetector::compute_hash("execute_command", r#"{"agent":"verifier","command":"ls"}"#);
        let b = LoopDetector::compute_hash(
            "execute_command",
            r#"{"agent":"verifier","command":"pwd"}"#,
        );
        assert_ne!(a, b);
    }
}
