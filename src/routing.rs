//! ADR-0080 model routing: lane defaults, bounded escalation, observability.
//!
//! Chooses *which model* runs a turn (tool RAG chooses which tools it sees).
//! Everything is opt-in: no `[routing]` config = today's Active-model
//! behaviour exactly.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

/// Execution context of a run (ADR-0080 Terms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Interactive,
    Scheduled,
    Subagent,
}

impl Lane {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Scheduled => "scheduled",
            Self::Subagent => "subagent",
        }
    }
}

/// `[routing]` config (ADR-0080 §1). Every key optional.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RoutingConfig {
    #[serde(default)]
    pub interactive: Option<String>,
    #[serde(default)]
    pub scheduled: Option<String>,
    #[serde(default)]
    pub subagent: Option<String>,
    #[serde(default)]
    pub escalate_to: Option<String>,
    /// Default false: scheduled jobs never spend cloud quota unattended.
    #[serde(default)]
    pub scheduled_cloud: bool,
}

impl RoutingConfig {
    pub fn lane_default(&self, lane: Lane) -> Option<&str> {
        let v = match lane {
            Lane::Interactive => &self.interactive,
            Lane::Scheduled => &self.scheduled,
            Lane::Subagent => &self.subagent,
        };
        v.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    pub fn escalate_to(&self) -> Option<&str> {
        self.escalate_to
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// (key, value) pairs set, for validation naming the offending key.
    pub fn entries(&self) -> Vec<(&'static str, &str)> {
        let mut out = Vec::new();
        for (k, v) in [
            ("interactive", &self.interactive),
            ("scheduled", &self.scheduled),
            ("subagent", &self.subagent),
            ("escalate_to", &self.escalate_to),
        ] {
            if let Some(s) = v.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                out.push((k, s));
            }
        }
        out
    }
}

/// Why a run started on its model (ADR-0080 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteReason {
    PersonaSticky,
    LaneDefault,
    ActiveDefault,
}

impl RouteReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PersonaSticky => "persona_sticky",
            Self::LaneDefault => "lane_default",
            Self::ActiveDefault => "active_default",
        }
    }
}

/// Starting-model precedence (ADR-0080 §6): persona sticky > lane > Active.
pub fn resolve_lane_model(
    routing: &RoutingConfig,
    lane: Lane,
    sticky: Option<&str>,
    active_model: &str,
) -> (String, RouteReason) {
    if let Some(s) = sticky.map(str::trim).filter(|s| !s.is_empty()) {
        return (s.to_string(), RouteReason::PersonaSticky);
    }
    if let Some(m) = routing.lane_default(lane) {
        return (m.to_string(), RouteReason::LaneDefault);
    }
    (active_model.to_string(), RouteReason::ActiveDefault)
}

/// Deterministic host-observed quality failure (ADR-0080 Terms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardSignal {
    MaxIterations,
    Loop,
    VerifierFail,
    EmptyProgress,
}

impl HardSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaxIterations => "max_iterations",
            Self::Loop => "loop",
            Self::VerifierFail => "verifier_fail",
            Self::EmptyProgress => "empty_progress",
        }
    }
}

/// Whether one bounded escalation may fire (ADR-0080 §2). Pure decision so
/// every gate is unit-testable: needs an explicit target, a different model,
/// scheduled opt-in, and no prior escalation this run (never chains).
pub fn escalation_target<'a>(
    routing: &'a RoutingConfig,
    lane: Lane,
    current_model: &str,
    already_escalated: bool,
) -> Option<&'a str> {
    if already_escalated {
        return None;
    }
    if lane == Lane::Scheduled && !routing.scheduled_cloud {
        return None;
    }
    let target = routing.escalate_to()?;
    if target == current_model.trim() {
        return None;
    }
    Some(target)
}

/// Reply marker when a cloud model produced part of the reply (§3).
pub fn cloud_marker(model: &str) -> String {
    format!("\n\n☁️ escalated: {model}")
}

pub fn append_cloud_marker(text: &str, model: &str) -> String {
    if text.contains("☁️ escalated:") {
        text.to_string()
    } else {
        format!("{text}{}", cloud_marker(model))
    }
}

// --- Observability counters (process-wide, like promptBudget) ---

static RUNS_INTERACTIVE: AtomicU64 = AtomicU64::new(0);
static RUNS_SCHEDULED: AtomicU64 = AtomicU64::new(0);
static RUNS_SUBAGENT: AtomicU64 = AtomicU64::new(0);
static ESCALATIONS: AtomicU64 = AtomicU64::new(0);
static FALLBACK_CLOUD: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct RouteRecord {
    pub lane: Lane,
    pub starting_model: String,
    pub reason: RouteReason,
    pub escalated: bool,
    pub final_model: String,
}

static LAST_ROUTE: Mutex<Option<RouteRecord>> = Mutex::new(None);

pub fn record_run(record: RouteRecord) {
    match record.lane {
        Lane::Interactive => RUNS_INTERACTIVE.fetch_add(1, Ordering::Relaxed),
        Lane::Scheduled => RUNS_SCHEDULED.fetch_add(1, Ordering::Relaxed),
        Lane::Subagent => RUNS_SUBAGENT.fetch_add(1, Ordering::Relaxed),
    };
    if record.escalated {
        ESCALATIONS.fetch_add(1, Ordering::Relaxed);
    }
    tracing::info!(
        lane = record.lane.as_str(),
        starting_model = %record.starting_model,
        reason = record.reason.as_str(),
        escalated = record.escalated,
        final_model = %record.final_model,
        "model routing decision"
    );
    *LAST_ROUTE.lock().unwrap_or_else(|p| p.into_inner()) = Some(record);
}

pub fn record_fallback_cloud() {
    FALLBACK_CLOUD.fetch_add(1, Ordering::Relaxed);
}

/// Portal `/api/stats` payload (`modelRouting`, beside `promptBudget`).
pub fn routing_telemetry() -> serde_json::Value {
    let interactive = RUNS_INTERACTIVE.load(Ordering::Relaxed);
    let scheduled = RUNS_SCHEDULED.load(Ordering::Relaxed);
    let subagent = RUNS_SUBAGENT.load(Ordering::Relaxed);
    let total = interactive + scheduled + subagent;
    let escalations = ESCALATIONS.load(Ordering::Relaxed);
    let last = LAST_ROUTE.lock().unwrap_or_else(|p| p.into_inner()).clone();
    serde_json::json!({
        "runs": {"interactive": interactive, "scheduled": scheduled, "subagent": subagent, "total": total},
        "escalations": escalations,
        "escalationRate": if total > 0 { escalations as f64 / total as f64 } else { 0.0 },
        "fallbackCloud": FALLBACK_CLOUD.load(Ordering::Relaxed),
        "last": last.map(|r| serde_json::json!({
            "lane": r.lane.as_str(),
            "startingModel": r.starting_model,
            "reason": r.reason.as_str(),
            "escalated": r.escalated,
            "finalModel": r.final_model,
        })),
    })
}

// --- Fallback cooldown (ADR-0080 §5 / M5) ---

/// In-memory per-entry cooldown for quota/credit-dead fallback entries.
/// Never applied to a lane's starting model — callers only consult it for
/// fallback-chain candidates.
#[derive(Debug, Default)]
pub struct FallbackCooldown {
    until: Mutex<HashMap<String, Instant>>,
    logged: Mutex<HashMap<String, Instant>>,
}

impl FallbackCooldown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_dead(&self, entry: &str, cooldown: Duration) {
        if cooldown.is_zero() {
            return;
        }
        self.until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(entry.to_string(), Instant::now() + cooldown);
    }

    /// True while `entry` is cooling down. Logs the skip once per window.
    pub fn is_cooling(&self, entry: &str) -> bool {
        let now = Instant::now();
        let cooling = self
            .until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(entry)
            .is_some_and(|until| *until > now);
        if cooling {
            let mut logged = self.logged.lock().unwrap_or_else(|p| p.into_inner());
            let fresh = logged
                .get(entry)
                .is_none_or(|t| now.duration_since(*t) > Duration::from_secs(60));
            if fresh {
                tracing::warn!("Fallback: skipping '{entry}' (quota cooldown, ADR-0080)");
                logged.insert(entry.to_string(), now);
            }
        }
        cooling
    }

    pub fn clear(&self, entry: &str) {
        self.until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(entry);
    }
}

/// True for quota/credit-class errors that should cool a fallback entry
/// down (ADR-0074 classes incl. 402), matched on the error text the
/// provider layer already classifies into messages.
pub fn is_quota_class_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    text.contains("402")
        || text.contains("quota")
        || text.contains("credits")
        || text.contains("insufficient")
        || text.contains("billing")
}

/// Local (loopback/LAN) base URL check for the context_window warning (§4).
pub fn is_local_base_url(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    u.contains("127.0.0.1")
        || u.contains("localhost")
        || u.contains("://10.")
        || u.contains("://192.168.")
        || (u.contains("://172.")
            && u.split("://172.")
                .nth(1)
                .and_then(|r| r.split('.').next())
                .and_then(|n| n.parse::<u8>().ok())
                .is_some_and(|n| (16..=31).contains(&n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routing() -> RoutingConfig {
        RoutingConfig {
            interactive: Some("ollama/glimmer".into()),
            scheduled: Some("ollama/glimmer".into()),
            subagent: None,
            escalate_to: Some("opencode/flash".into()),
            scheduled_cloud: false,
        }
    }

    #[test]
    fn precedence_persona_then_lane_then_active() {
        let r = routing();
        let (m, why) = resolve_lane_model(&r, Lane::Interactive, Some("cloud/finance"), "a/b");
        assert_eq!(
            (m.as_str(), why),
            ("cloud/finance", RouteReason::PersonaSticky)
        );
        let (m, why) = resolve_lane_model(&r, Lane::Scheduled, None, "a/b");
        assert_eq!(
            (m.as_str(), why),
            ("ollama/glimmer", RouteReason::LaneDefault)
        );
        let (m, why) = resolve_lane_model(&r, Lane::Subagent, None, "a/b");
        assert_eq!((m.as_str(), why), ("a/b", RouteReason::ActiveDefault));
    }

    #[test]
    fn unconfigured_is_today_behaviour() {
        let r = RoutingConfig::default();
        for lane in [Lane::Interactive, Lane::Scheduled, Lane::Subagent] {
            let (m, why) = resolve_lane_model(&r, lane, None, "active/model");
            assert_eq!(m, "active/model");
            assert_eq!(why, RouteReason::ActiveDefault);
            assert!(escalation_target(&r, lane, "active/model", false).is_none());
        }
    }

    #[test]
    fn escalation_once_never_chains() {
        let r = routing();
        assert_eq!(
            escalation_target(&r, Lane::Interactive, "ollama/glimmer", false),
            Some("opencode/flash")
        );
        assert!(escalation_target(&r, Lane::Interactive, "opencode/flash", true).is_none());
        // Same model is a no-op loop, refused.
        assert!(escalation_target(&r, Lane::Interactive, "opencode/flash", false).is_none());
    }

    #[test]
    fn scheduled_never_cloud_by_default() {
        let r = routing();
        assert!(escalation_target(&r, Lane::Scheduled, "ollama/glimmer", false).is_none());
        let mut r2 = routing();
        r2.scheduled_cloud = true;
        assert_eq!(
            escalation_target(&r2, Lane::Scheduled, "ollama/glimmer", false),
            Some("opencode/flash")
        );
    }

    #[test]
    fn cloud_marker_appended_once() {
        let t = append_cloud_marker("done", "opencode/flash");
        assert!(t.contains("☁️ escalated: opencode/flash"));
        assert_eq!(append_cloud_marker(&t, "opencode/flash"), t);
    }

    #[test]
    fn cooldown_skips_then_clears() {
        let c = FallbackCooldown::new();
        assert!(!c.is_cooling("openrouter/x"));
        c.mark_dead("openrouter/x", Duration::from_secs(1800));
        assert!(c.is_cooling("openrouter/x"));
        assert!(!c.is_cooling("opencode/y"));
        c.clear("openrouter/x");
        assert!(!c.is_cooling("openrouter/x"));
        c.mark_dead("openrouter/x", Duration::ZERO);
        assert!(!c.is_cooling("openrouter/x"));
    }

    #[test]
    fn quota_class_detection() {
        assert!(is_quota_class_error(&anyhow::anyhow!("HTTP 402 credits")));
        assert!(is_quota_class_error(&anyhow::anyhow!(
            "GoUsageLimitError quota"
        )));
        assert!(!is_quota_class_error(&anyhow::anyhow!("connection reset")));
    }

    #[test]
    fn local_url_detection() {
        assert!(is_local_base_url("http://127.0.0.1:11434/v1"));
        assert!(is_local_base_url("http://192.168.1.5:1234"));
        assert!(is_local_base_url("http://172.20.0.3:8080"));
        assert!(!is_local_base_url("https://openrouter.ai/api/v1"));
        assert!(!is_local_base_url("http://172.40.0.3:8080"));
    }
}
