//! Scheduled-job subtasks (v1.1.0 first cut, ADR-0081).
//!
//! A scheduled prompt may embed one fenced plan:
//!
//! ````text
//! Shared intro for every step (optional).
//!
//! ```rustfox-subtasks
//! {"steps": [
//!   {"name": "collect", "prompt": "Collect today's items into workspace/items.md"},
//!   {"name": "write", "prompt": "Write the digest from workspace/items.md",
//!    "max_iterations": 10, "tools": ["read_file", "write_file"]}
//! ], "on_error": "continue", "digest_chars": 2000}
//! ```
//! ````
//!
//! Each step is dispatched as its own subagent: fresh messages (its own
//! context) and its own `max_iterations` budget, counted separately from
//! every other step. The parent is deterministic host code, not an LLM
//! loop, so the parent spends **zero** iterations and only ever receives
//! a capped digest per step. That is the whole point: a long scheduled
//! job no longer has to fit one context window or one iteration cap.
//!
//! A prompt without the fence is a legacy job and is untouched
//! ([`parse_plan`] returns `None`). A prompt with the fence but an
//! invalid plan fails closed ([`parse_plan`] returns `Some(Err(_))`):
//! silently falling back to one giant parent loop is exactly the
//! context blow-up the plan exists to avoid.
//!
//! Steps run sequentially, not in parallel: the local-first deployment
//! has one local model, and parallel children would thrash it. A later
//! step receives only the capped digests of earlier steps, never their
//! raw transcripts.

use serde::Deserialize;
use std::future::Future;

/// Fence language that marks a subtask plan inside a scheduled prompt.
pub const PLAN_FENCE: &str = "rustfox-subtasks";
/// Hard cap on steps per plan. Bounds total work per scheduled fire.
pub const MAX_STEPS: usize = 32;
/// Default per-step digest cap (chars) handed back to the parent.
pub const DEFAULT_DIGEST_CHARS: usize = 2_000;
/// Hard cap on a step's digest, however large the plan asks for.
pub const MAX_DIGEST_CHARS: usize = 8_000;
/// Hard cap on the assembled parent report (chars).
pub const MAX_TOTAL_DIGEST_CHARS: usize = 24_000;
/// Cap on the shared intro copied into each step's prompt (chars).
pub const MAX_INTRO_CHARS: usize = 4_000;
/// Cap on the prior-digests section copied into a step's prompt (chars).
pub const MAX_PRIOR_DIGEST_CHARS: usize = 8_000;

/// What to do when a step fails (error / cancelled / budget exhausted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// Record the failure in the digest and run the remaining steps.
    #[default]
    Continue,
    /// Record the failure and skip the remaining steps.
    Stop,
}

/// One subtask step as authored in the plan JSON.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SubtaskStep {
    /// Short label for the digest. Defaults to `step N` when omitted.
    #[serde(default)]
    pub name: Option<String>,
    /// The step's own instruction. Required, non-empty.
    pub prompt: String,
    /// Named agent/skill/bot persona to run (same resolution as
    /// `invoke_agent`). Omit for an ad-hoc subagent.
    #[serde(default)]
    pub agent: Option<String>,
    /// Ad-hoc subagent system prompt. Ignored for a named `agent`
    /// (the pack supplies its own), mirroring `spawn_agents`.
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Model override for this step only.
    #[serde(default)]
    pub model: Option<String>,
    /// Tool whitelist override for this step only. Still intersected
    /// with the parent bot's tools by the subagent tool cap.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// This step's own iteration budget. Counted separately from the
    /// parent (which spends none) and from every other step. Clamped
    /// to `1..=config max_iterations` at dispatch, the same ceiling a
    /// named skill's `max_iterations` already obeys; the *sum* over
    /// steps may therefore exceed one parent cap.
    #[serde(default)]
    pub max_iterations: Option<u32>,
    /// Per-step digest cap override (chars), clamped to
    /// [`MAX_DIGEST_CHARS`].
    #[serde(default)]
    pub digest_chars: Option<usize>,
}

impl SubtaskStep {
    /// Display label: authored name, else `step {index+1}`.
    pub fn label(&self, index: usize) -> String {
        match self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            Some(name) => name.to_string(),
            None => format!("step {}", index + 1),
        }
    }
}

/// A parsed subtask plan plus the shared intro outside the fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtaskPlan {
    /// Prompt text outside the fence (schedule marker stripped by the
    /// caller is not required; the marker line is dropped here).
    /// Copied, capped, into every step.
    pub intro: String,
    pub steps: Vec<SubtaskStep>,
    pub on_error: OnError,
    /// Plan-level digest cap (chars) when a step does not override it.
    pub digest_chars: usize,
}

#[derive(Debug, Deserialize)]
struct PlanJson {
    steps: Vec<SubtaskStep>,
    #[serde(default)]
    on_error: OnError,
    #[serde(default)]
    digest_chars: Option<usize>,
}

/// Parse a scheduled prompt for a subtask plan.
///
/// - `None`: no fence — a legacy job, run exactly as before.
/// - `Some(Ok(plan))`: dispatch the steps.
/// - `Some(Err(msg))`: fence present but invalid — fail closed.
pub fn parse_plan(prompt: &str) -> Option<Result<SubtaskPlan, String>> {
    let fence = format!("```{PLAN_FENCE}");
    let start = prompt.find(&fence)?;
    let after = &prompt[start + fence.len()..];
    // The fence line may carry trailing spaces; the JSON starts after it.
    let Some(nl) = after.find('\n') else {
        return Some(Err(format!("{PLAN_FENCE} fence has no body")));
    };
    if !after[..nl].trim().is_empty() {
        return Some(Err(format!(
            "{PLAN_FENCE} fence line must be exactly ```{PLAN_FENCE}"
        )));
    }
    let body = &after[nl + 1..];
    let Some(end) = body.find("\n```") else {
        return Some(Err(format!("{PLAN_FENCE} fence is not closed")));
    };
    let json = body[..end].trim();
    let tail = &body[end + "\n```".len()..];
    if tail.contains(&fence) {
        return Some(Err(format!("only one {PLAN_FENCE} plan per scheduled job")));
    }
    let intro = format!("{}\n{}", &prompt[..start], tail);
    Some(plan_from_json(json, &intro))
}

fn plan_from_json(json: &str, intro: &str) -> Result<SubtaskPlan, String> {
    // Accept a bare array of steps as shorthand for {"steps": [...]}.
    let parsed: PlanJson = if json.starts_with('[') {
        let steps: Vec<SubtaskStep> =
            serde_json::from_str(json).map_err(|e| format!("invalid {PLAN_FENCE} plan: {e}"))?;
        PlanJson {
            steps,
            on_error: OnError::default(),
            digest_chars: None,
        }
    } else {
        serde_json::from_str(json).map_err(|e| format!("invalid {PLAN_FENCE} plan: {e}"))?
    };
    validate_steps(&parsed.steps)?;
    Ok(SubtaskPlan {
        intro: clean_intro(intro),
        steps: parsed.steps,
        on_error: parsed.on_error,
        digest_chars: clamp_digest_chars(parsed.digest_chars),
    })
}

fn validate_steps(steps: &[SubtaskStep]) -> Result<(), String> {
    if steps.is_empty() {
        return Err(format!("{PLAN_FENCE} plan has no steps"));
    }
    if steps.len() > MAX_STEPS {
        return Err(format!(
            "{PLAN_FENCE} plan has {} steps, max is {MAX_STEPS}",
            steps.len()
        ));
    }
    for (i, step) in steps.iter().enumerate() {
        if step.prompt.trim().is_empty() {
            return Err(format!("{PLAN_FENCE} step {} has an empty prompt", i + 1));
        }
        if step.max_iterations == Some(0) {
            return Err(format!(
                "{PLAN_FENCE} step {} max_iterations must be >= 1",
                i + 1
            ));
        }
    }
    Ok(())
}

/// Drop the `[schedule:<id>]` marker line and any same-day run-progress
/// block the runner appended, so neither is copied into every step.
fn clean_intro(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("[schedule:") && t.ends_with(']') {
            continue;
        }
        if t.starts_with("[run-progress]") {
            break;
        }
        lines.push(line);
    }
    lines.join("\n").trim().to_string()
}

fn clamp_digest_chars(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_DIGEST_CHARS)
        .clamp(200, MAX_DIGEST_CHARS)
}

/// Encode a plan authored through the `schedule_task` tool into the
/// stored prompt. Validates first, so a bad plan is rejected at
/// schedule time instead of at 3am. `steps_json` is the tool's
/// `subtasks` array verbatim.
pub fn encode_plan(
    intro: &str,
    steps_json: &serde_json::Value,
    on_error: Option<&str>,
    digest_chars: Option<usize>,
) -> Result<String, String> {
    if intro.contains(&format!("```{PLAN_FENCE}")) {
        return Err(format!(
            "prompt already contains a {PLAN_FENCE} plan; pass either the fence or subtasks, not both"
        ));
    }
    let mut plan = serde_json::json!({ "steps": steps_json });
    if let Some(on_error) = on_error {
        plan["on_error"] = serde_json::Value::String(on_error.to_string());
    }
    if let Some(digest_chars) = digest_chars {
        plan["digest_chars"] = serde_json::json!(digest_chars);
    }
    let body = serde_json::to_string_pretty(&plan)
        .map_err(|e| format!("could not encode subtasks: {e}"))?;
    let prompt = if intro.trim().is_empty() {
        format!("```{PLAN_FENCE}\n{body}\n```")
    } else {
        format!("{}\n\n```{PLAN_FENCE}\n{body}\n```", intro.trim())
    };
    // Round-trip through the parser: what we store must be what runs.
    match parse_plan(&prompt) {
        Some(Ok(_)) => Ok(prompt),
        Some(Err(e)) => Err(e),
        None => Err(format!("encoded {PLAN_FENCE} plan did not parse back")),
    }
}

/// This step's own iteration budget: authored value or the config cap,
/// clamped to `1..=config_cap`. Independent per step — one step
/// exhausting its budget never deducts from another step or the parent.
pub fn step_budget(step: &SubtaskStep, config_cap: u32) -> u32 {
    let cap = config_cap.max(1);
    step.max_iterations.unwrap_or(cap).clamp(1, cap)
}

/// Cap `raw` to `cap` chars on a char boundary, noting what was cut.
/// The parent only ever sees this digest, never the raw step output.
pub fn digest_text(raw: &str, cap: usize) -> String {
    let total = raw.chars().count();
    if total <= cap {
        return raw.trim().to_string();
    }
    let kept: String = raw.chars().take(cap).collect();
    format!(
        "{}\n…[digest truncated: {total} chars total, showing first {cap}]",
        kept.trim_end()
    )
}

/// Did this step's returned text report a failure? `run_subagent`
/// returns plain text, so classify its known failure shapes. A step
/// that merely *mentions* these phrases mid-answer is not matched:
/// only the exact leading shapes the host itself produces.
pub fn step_failed(text: &str) -> bool {
    let t = text.trim();
    t.is_empty()
        || (t.starts_with("Subagent '") && t.contains("reached the maximum number of iterations"))
        || (t.starts_with("Subagent '") && t.contains("' cancelled by user."))
        || (t.starts_with("Subagent '") && t.contains("' error:"))
        || t == crate::agent::EMPTY_SUBAGENT_TOOLS_MSG
        || t.starts_with("Peer invoke ")
}

/// One step ready to dispatch: the step, its own budget, and the exact
/// prompt the child sees (intro + step + prior digests only).
#[derive(Debug, Clone)]
pub struct StepDispatch {
    pub index: usize,
    pub step: SubtaskStep,
    /// This step's independent iteration budget.
    pub budget: u32,
    pub prompt: String,
}

/// What the parent keeps from one step: a capped digest, nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepDigest {
    pub index: usize,
    pub label: String,
    /// Budget the step was granted (its own, separately counted).
    pub budget: u32,
    pub ok: bool,
    pub digest: String,
    /// Length of the step's raw output before digesting.
    pub raw_chars: usize,
}

/// Result of running a whole plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRun {
    pub digests: Vec<StepDigest>,
    /// Iterations the parent spent. Always 0: the parent is
    /// deterministic host code, not an LLM loop, so step work never
    /// eats a parent `max_iterations`.
    pub parent_iterations: u32,
    /// Sum of the per-step budgets granted. May exceed one config cap;
    /// that is the point of counting steps separately.
    pub total_step_budget: u32,
    /// True when `on_error: stop` (or a cancel) skipped later steps.
    pub stopped_early: bool,
}

impl PlanRun {
    pub fn any_failed(&self) -> bool {
        self.digests.iter().any(|d| !d.ok)
    }

    pub fn all_failed(&self) -> bool {
        !self.digests.is_empty() && self.digests.iter().all(|d| !d.ok)
    }

    /// Deterministic parent report: one capped section per step,
    /// itself capped at [`MAX_TOTAL_DIGEST_CHARS`].
    pub fn assemble(&self, total_steps: usize) -> String {
        let mut out = format!(
            "Scheduled subtasks: {}/{} step(s) ran (each in its own subagent context with its own iteration budget; parent used 0 iterations).\n",
            self.digests.len(),
            total_steps
        );
        for d in &self.digests {
            out.push_str(&format!(
                "\n## {} {} (budget {} iterations)\n{}\n",
                if d.ok { "✅" } else { "❌" },
                d.label,
                d.budget,
                d.digest
            ));
        }
        if self.stopped_early {
            out.push_str("\nRemaining steps were skipped (on_error: stop or cancelled).\n");
        }
        digest_text(&out, MAX_TOTAL_DIGEST_CHARS)
    }
}

fn build_step_prompt(plan: &SubtaskPlan, index: usize, prior: &[StepDigest]) -> String {
    let step = &plan.steps[index];
    let mut out = String::new();
    if !plan.intro.is_empty() {
        out.push_str(&digest_text(&plan.intro, MAX_INTRO_CHARS));
        out.push_str("\n\n");
    }
    out.push_str(&format!(
        "You are step {} of {} ({}) of a scheduled job, running as an isolated subagent with your own context and your own iteration budget. Do only this step.\n\n{}",
        index + 1,
        plan.steps.len(),
        step.label(index),
        step.prompt.trim()
    ));
    if !prior.is_empty() {
        let mut section = String::from(
            "\n\nDigests from earlier steps (capped summaries only; their full transcripts are not available):\n",
        );
        for d in prior {
            section.push_str(&format!(
                "\n### {} {}\n{}\n",
                if d.ok { "✅" } else { "❌" },
                d.label,
                d.digest
            ));
        }
        out.push_str(&digest_text(&section, MAX_PRIOR_DIGEST_CHARS));
    }
    out.push_str(
        "\n\nReturn a concise digest of what you did and found: results, file paths, and anything the next step or the reader must know. Do not paste long raw output; write large artifacts to files and return their paths.",
    );
    out
}

/// Run a plan sequentially through `executor`. The executor dispatches
/// one step as a subagent and returns its final text; this function
/// owns budgeting, digesting, prior-digest handoff, and `on_error`.
/// `cancelled` is polled between steps so a scheduled-run timeout or
/// /stop does not start further steps.
pub async fn run_plan<F, Fut>(
    plan: &SubtaskPlan,
    config_cap: u32,
    cancelled: impl Fn() -> bool,
    mut executor: F,
) -> PlanRun
where
    F: FnMut(StepDispatch) -> Fut,
    Fut: Future<Output = String>,
{
    let mut digests: Vec<StepDigest> = Vec::new();
    let mut total_step_budget: u32 = 0;
    let mut stopped_early = false;
    for (index, step) in plan.steps.iter().enumerate() {
        if cancelled() {
            stopped_early = true;
            break;
        }
        let budget = step_budget(step, config_cap);
        total_step_budget = total_step_budget.saturating_add(budget);
        let dispatch = StepDispatch {
            index,
            step: step.clone(),
            budget,
            prompt: build_step_prompt(plan, index, &digests),
        };
        let raw = executor(dispatch).await;
        let ok = !step_failed(&raw);
        let cap = clamp_digest_chars(step.digest_chars.or(Some(plan.digest_chars)));
        digests.push(StepDigest {
            index,
            label: step.label(index),
            budget,
            ok,
            raw_chars: raw.chars().count(),
            digest: digest_text(&raw, cap),
        });
        if !ok && plan.on_error == OnError::Stop {
            stopped_early = index + 1 < plan.steps.len();
            break;
        }
    }
    PlanRun {
        digests,
        parent_iterations: 0,
        total_step_budget,
        stopped_early,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn plan_prompt(body: &str) -> String {
        format!("Shared intro.\n\n```{PLAN_FENCE}\n{body}\n```\n")
    }

    #[test]
    fn legacy_prompt_without_fence_is_not_a_plan() {
        assert!(parse_plan("Say hello!").is_none());
        assert!(parse_plan("[schedule:abc]\nCheck the calendar").is_none());
        // A plain code fence is not a plan either.
        assert!(parse_plan("```json\n{\"steps\": []}\n```").is_none());
    }

    #[test]
    fn parses_steps_intro_and_options() {
        let prompt = format!(
            "[schedule:abc]\nDaily digest job.\n\n```{PLAN_FENCE}\n{{\"steps\": [{{\"name\": \"collect\", \"prompt\": \"collect items\"}}, {{\"prompt\": \"write it\", \"max_iterations\": 7, \"tools\": [\"read_file\"]}}], \"on_error\": \"stop\", \"digest_chars\": 500}}\n```"
        );
        let plan = parse_plan(&prompt).unwrap().unwrap();
        assert_eq!(plan.intro, "Daily digest job.");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].label(0), "collect");
        assert_eq!(plan.steps[1].label(1), "step 2");
        assert_eq!(plan.steps[1].max_iterations, Some(7));
        assert_eq!(plan.on_error, OnError::Stop);
        assert_eq!(plan.digest_chars, 500);
    }

    #[test]
    fn bare_array_shorthand_parses() {
        let plan = parse_plan(&plan_prompt("[{\"prompt\": \"only step\"}]"))
            .unwrap()
            .unwrap();
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.on_error, OnError::Continue);
        assert_eq!(plan.digest_chars, DEFAULT_DIGEST_CHARS);
    }

    #[test]
    fn invalid_plan_fails_closed_not_legacy() {
        for body in [
            "not json",
            "{\"steps\": []}",
            "{\"steps\": [{\"prompt\": \"  \"}]}",
            "{\"steps\": [{\"prompt\": \"x\", \"max_iterations\": 0}]}",
            "{\"steps\": [{\"name\": \"no prompt\"}]}",
        ] {
            let parsed = parse_plan(&plan_prompt(body)).expect("fence present");
            assert!(parsed.is_err(), "body {body:?} must fail closed");
        }
        // Unclosed fence and a second plan also fail closed.
        assert!(parse_plan(&format!("```{PLAN_FENCE}\n{{\"steps\": []}}"))
            .unwrap()
            .is_err());
        let two = format!(
            "{}{}",
            plan_prompt("[{\"prompt\": \"a\"}]"),
            plan_prompt("[{\"prompt\": \"b\"}]")
        );
        assert!(parse_plan(&two).unwrap().is_err());
    }

    #[test]
    fn too_many_steps_rejected() {
        let steps: Vec<String> = (0..=MAX_STEPS)
            .map(|i| format!("{{\"prompt\": \"step {i}\"}}"))
            .collect();
        let body = format!("[{}]", steps.join(","));
        assert!(parse_plan(&plan_prompt(&body)).unwrap().is_err());
    }

    #[test]
    fn encode_round_trips_and_rejects_double_plan() {
        let steps = serde_json::json!([
            {"name": "a", "prompt": "do a"},
            {"name": "b", "prompt": "do b", "max_iterations": 5}
        ]);
        let prompt = encode_plan("Intro.", &steps, Some("stop"), Some(800)).unwrap();
        let plan = parse_plan(&prompt).unwrap().unwrap();
        assert_eq!(plan.intro, "Intro.");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.on_error, OnError::Stop);
        assert!(encode_plan(&prompt, &steps, None, None).is_err());
        assert!(encode_plan("Intro.", &serde_json::json!([]), None, None).is_err());
    }

    #[test]
    fn step_budget_is_independent_and_clamped_to_config_cap() {
        let mut step: SubtaskStep = serde_json::from_str("{\"prompt\": \"x\"}").unwrap();
        assert_eq!(step_budget(&step, 25), 25);
        step.max_iterations = Some(10);
        assert_eq!(step_budget(&step, 25), 10);
        step.max_iterations = Some(500);
        assert_eq!(
            step_budget(&step, 25),
            25,
            "per-step ceiling is the config cap"
        );
    }

    #[test]
    fn digest_caps_on_char_boundary_and_notes_truncation() {
        let raw = "櫻".repeat(100);
        let d = digest_text(&raw, 10);
        assert!(d.starts_with(&"櫻".repeat(10)));
        assert!(d.contains("100 chars total"));
        assert_eq!(digest_text(" short ", 100), "short");
    }

    #[test]
    fn failure_shapes_classified() {
        assert!(step_failed(
            "Subagent '_ad_hoc_' reached the maximum number of iterations (25)."
        ));
        assert!(step_failed("Subagent 'x' cancelled by user."));
        assert!(step_failed("Subagent 'x' error: boom"));
        assert!(step_failed(""));
        assert!(!step_failed("Collected 3 items; none hit the maximum."));
    }

    #[tokio::test]
    async fn each_step_gets_its_own_budget_and_parent_spends_none() {
        // Parent cap 25, three steps: total granted budget (65) exceeds
        // one parent cap because steps are counted separately, while
        // the deterministic parent itself spends 0 iterations.
        let plan = parse_plan(&plan_prompt(
            "{\"steps\": [{\"name\": \"a\", \"prompt\": \"do a\"}, {\"name\": \"b\", \"prompt\": \"do b\", \"max_iterations\": 15}, {\"name\": \"c\", \"prompt\": \"do c\"}]}",
        ))
        .unwrap()
        .unwrap();
        let seen: Arc<Mutex<Vec<(usize, u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen);
        let run = run_plan(
            &plan,
            25,
            || false,
            move |dispatch| {
                let seen = Arc::clone(&seen_c);
                async move {
                    seen.lock().unwrap().push((
                        dispatch.index,
                        dispatch.budget,
                        dispatch.prompt.clone(),
                    ));
                    // Raw output far larger than the digest cap.
                    format!("result {} {}", dispatch.index, "x".repeat(10_000))
                }
            },
        )
        .await;
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.iter().map(|s| s.1).collect::<Vec<_>>(),
            vec![25, 15, 25],
            "each step dispatched with its own budget"
        );
        assert_eq!(run.parent_iterations, 0);
        assert_eq!(run.total_step_budget, 65);
        assert!(run.total_step_budget > 25, "sum may exceed one parent cap");
        // Parent only keeps capped digests, never the 10k raw outputs.
        for d in &run.digests {
            assert!(d.raw_chars > 10_000);
            assert!(d.digest.chars().count() <= DEFAULT_DIGEST_CHARS + 80);
        }
        let report = run.assemble(plan.steps.len());
        assert!(report.chars().count() <= MAX_TOTAL_DIGEST_CHARS + 80);
        assert!(!report.contains(&"x".repeat(3_000)));
        // Step 2 saw step 1's digest only, not its raw transcript.
        assert!(seen[1].2.contains("Digests from earlier steps"));
        assert!(!seen[1].2.contains(&"x".repeat(3_000)));
        assert!(seen[0].2.contains("Shared intro."));
    }

    #[tokio::test]
    async fn on_error_continue_runs_rest_stop_skips_rest() {
        let body = |on_error: &str| {
            format!(
                "{{\"steps\": [{{\"name\": \"a\", \"prompt\": \"do a\"}}, {{\"name\": \"b\", \"prompt\": \"do b\"}}], \"on_error\": \"{on_error}\"}}"
            )
        };
        let failing = |dispatch: StepDispatch| async move {
            if dispatch.index == 0 {
                "Subagent '_ad_hoc_' reached the maximum number of iterations (25).".to_string()
            } else {
                "b done".to_string()
            }
        };
        let plan = parse_plan(&plan_prompt(&body("continue")))
            .unwrap()
            .unwrap();
        let run = run_plan(&plan, 25, || false, failing).await;
        assert_eq!(run.digests.len(), 2, "continue: later step still runs");
        assert!(!run.digests[0].ok && run.digests[1].ok);
        assert!(run.any_failed() && !run.all_failed());
        assert!(!run.stopped_early);

        let plan = parse_plan(&plan_prompt(&body("stop"))).unwrap().unwrap();
        let run = run_plan(&plan, 25, || false, failing).await;
        assert_eq!(run.digests.len(), 1, "stop: later step skipped");
        assert!(run.stopped_early);
        assert!(run.all_failed());
    }

    #[tokio::test]
    async fn cancel_between_steps_starts_no_further_step() {
        let plan = parse_plan(&plan_prompt(
            "[{\"prompt\": \"a\"}, {\"prompt\": \"b\"}, {\"prompt\": \"c\"}]",
        ))
        .unwrap()
        .unwrap();
        let calls = Arc::new(Mutex::new(0usize));
        let calls_c = Arc::clone(&calls);
        let run = run_plan(
            &plan,
            25,
            {
                let calls = Arc::clone(&calls);
                move || *calls.lock().unwrap() >= 1
            },
            move |_dispatch| {
                let calls = Arc::clone(&calls_c);
                async move {
                    *calls.lock().unwrap() += 1;
                    "done".to_string()
                }
            },
        )
        .await;
        assert_eq!(run.digests.len(), 1);
        assert!(run.stopped_early);
    }
}
