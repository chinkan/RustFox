//! Read-only portal data: agents/skills, memory search, tasks, health, stats.

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use super::error::PortalError;
use super::PortalState;

fn truncate_chars(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.chars().count() > max {
        format!("{}…", t.chars().take(max).collect::<String>())
    } else {
        t.to_string()
    }
}

// ---------------------------------------------------------------------------
// Agents & skills
// ---------------------------------------------------------------------------

/// GET /api/agents — the main agent plus loaded subagent definitions.
///
/// ADR-0050 / #309 honesty: main is `running` iff web/Telegram `is_processing`;
/// a definition seat is `running` iff an in-flight invoke/spawn is tagged to
/// that agent name. Rows always carry `live_signal` / `definition_only` so
/// clients never fake busy without a signal.
pub async fn agents(
    State(state): State<PortalState>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let model = state.agent.current_model().await;
    let web_active = state.agent.is_processing(&state.config.user_name).await;
    let mut telegram_active = false;
    for id in &state.agent.config().telegram.allowed_user_ids {
        if state.agent.is_processing(&id.to_string()).await {
            telegram_active = true;
            break;
        }
    }

    let mut out = Vec::new();
    // Main always has live-signal capability via is_processing.
    let (main_status, main_definition_only) =
        crate::seat_run::seat_status(true, web_active || telegram_active);
    out.push(json!({
        "id": "main",
        "name": "rustfox",
        "model": model,
        "status": main_status,
        "lastActive": chrono::Utc::now().to_rfc3339(),
        "platform": "telegram+web",
        "live_signal": true,
        "definition_only": main_definition_only,
    }));

    for skill in state.agent.agent_entries().await {
        let live_signal = state.agent.seat_has_live_signal(&skill.name);
        let flagged = live_signal && state.agent.is_seat_running(&skill.name);
        let (status, definition_only) = crate::seat_run::seat_status(live_signal, flagged);
        out.push(json!({
            "id": format!("agent:{}", skill.name),
            "name": skill.name,
            "model": skill.model.clone().unwrap_or_else(|| model.clone()),
            "status": status,
            "lastActive": if flagged {
                serde_json::Value::String(chrono::Utc::now().to_rfc3339())
            } else {
                serde_json::Value::Null
            },
            "platform": "subagent",
            "live_signal": live_signal,
            "definition_only": definition_only,
        }));
    }
    Ok(Json(serde_json::Value::Array(out)))
}

/// GET /api/agents/skills — loaded skills + agent definitions.
pub async fn skills(
    State(state): State<PortalState>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let mut out = Vec::new();
    for s in state.agent.skill_entries().await {
        out.push(json!({
            "name": s.name,
            "description": truncate_chars(&s.description, 160),
            "kind": "skill",
        }));
    }
    for s in state.agent.agent_entries().await {
        out.push(json!({
            "name": s.name,
            "description": truncate_chars(&s.description, 160),
            "kind": "agent",
        }));
    }
    Ok(Json(serde_json::Value::Array(out)))
}

/// POST /api/agents/reload — rescan skills/agents dirs.
pub async fn reload_skills(
    State(state): State<PortalState>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let (skills, agents) = state.agent.reload_skills_and_agents().await;
    tracing::info!("Portal: reloaded {skills} skills, {agents} agents");
    Ok(Json(
        json!({ "skillsLoaded": skills, "agentsLoaded": agents }),
    ))
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct MemoryQuery {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `None` and `all` are the Memory page "All" tag (the client omits kind).
fn wants_knowledge(kind: Option<&str>) -> bool {
    matches!(kind, None | Some("all") | Some("fact") | Some("knowledge"))
}

fn wants_conversation(kind: Option<&str>) -> bool {
    matches!(kind, None | Some("all") | Some("conversation"))
}

/// Fact and knowledge share the `knowledge` table; the tag splits on category.
fn category_matches_kind(category: &str, kind: Option<&str>) -> bool {
    match kind {
        Some("fact") => category == "fact",
        Some("knowledge") => category != "fact",
        _ => true,
    }
}

fn knowledge_kind_label(category: &str) -> &'static str {
    if category == "fact" {
        "fact"
    } else {
        "knowledge"
    }
}

fn push_knowledge_items(
    items: &mut Vec<serde_json::Value>,
    entries: Vec<crate::memory::knowledge::KnowledgeEntry>,
    kind: Option<&str>,
    limit: usize,
) {
    for (rank, e) in entries.into_iter().enumerate() {
        if !category_matches_kind(&e.category, kind) {
            continue;
        }
        items.push(json!({
            "id": e.id,
            "kind": knowledge_kind_label(&e.category),
            "text": format!("{}: {} — {}", e.category, e.key, e.value),
            "score": 1.0 - (rank as f64 / (limit.max(1) as f64 + 1.0)),
            "createdAt": null,
            "evidence": crate::memory::evidence::evidence_json_value(e.evidence.as_deref()),
            "evidenceText": crate::memory::evidence::format_evidence_suffix(e.evidence.as_deref()),
        }));
    }
}

fn push_conversation_items(
    items: &mut Vec<serde_json::Value>,
    msgs: Vec<crate::llm::ChatMessage>,
    limit: usize,
) {
    for (rank, m) in msgs.into_iter().enumerate() {
        let text = m.content.as_ref().map(|c| c.as_text()).unwrap_or_default();
        if text.trim().is_empty() {
            continue;
        }
        items.push(json!({
            "id": format!("msg-{rank}"),
            "kind": "conversation",
            "text": format!("[{}] {}", m.role, truncate_chars(&text, 400)),
            "score": 0.9 - (rank as f64 / (limit.max(1) as f64 + 1.0)),
            "createdAt": null,
        }));
    }
}

/// GET /api/memory/search — hybrid knowledge + message search.
pub async fn memory_search(
    State(state): State<PortalState>,
    Query(q): Query<MemoryQuery>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let want_kind = q.kind.as_deref();
    let mut items = Vec::new();

    // Empty query = browse mode (the Memory page loads with q="" on mount;
    // an empty FTS MATCH is a syntax error). List recent rows instead.
    if q.q.trim().is_empty() {
        if wants_knowledge(want_kind) {
            let entries = state
                .memory
                .recent_knowledge(limit)
                .await
                .map_err(PortalError::from)?;
            push_knowledge_items(&mut items, entries, want_kind, limit);
        }
        if wants_conversation(want_kind) {
            let msgs = state
                .memory
                .recent_messages(limit)
                .await
                .map_err(PortalError::from)?;
            push_conversation_items(&mut items, msgs, limit);
        }
        return Ok(Json(serde_json::Value::Array(items)));
    }

    if wants_knowledge(want_kind) {
        let entries = state
            .memory
            .search_knowledge(&q.q, limit)
            .await
            .map_err(PortalError::from)?;
        push_knowledge_items(&mut items, entries, want_kind, limit);
    }
    if wants_conversation(want_kind) {
        let msgs = state
            .memory
            .search_messages(&q.q, limit)
            .await
            .map_err(PortalError::from)?;
        push_conversation_items(&mut items, msgs, limit);
    }
    Ok(Json(serde_json::Value::Array(items)))
}

#[cfg(test)]
mod memory_evidence_tests {
    use super::push_knowledge_items;
    use crate::memory::evidence::UNTRUSTED_EVIDENCE_MARK;
    use crate::memory::knowledge::KnowledgeEntry;

    #[test]
    fn knowledge_items_include_evidence_and_the_untrusted_mark() {
        let mut items = Vec::new();
        push_knowledge_items(
            &mut items,
            vec![
                KnowledgeEntry {
                    id: "1".into(),
                    category: "fact".into(),
                    key: "city".into(),
                    value: "beta".into(),
                    source: None,
                    evidence: Some(r#"{"kind":"unknown"}"#.into()),
                },
                KnowledgeEntry {
                    id: "2".into(),
                    category: "project".into(),
                    key: "doc".into(),
                    value: "notes".into(),
                    source: Some("a.pdf".into()),
                    evidence: Some(r#"{"kind":"file","ref":"a.pdf"}"#.into()),
                },
            ],
            None,
            10,
        );
        assert_eq!(items[0]["evidenceText"], UNTRUSTED_EVIDENCE_MARK);
        assert_eq!(items[0]["evidence"]["kind"], "unknown");
        assert_eq!(items[1]["evidence"]["kind"], "file");
        assert_eq!(items[1]["evidence"]["ref"], "a.pdf");
        let evidence_text = items[1]["evidenceText"].as_str().unwrap();
        assert!(evidence_text.contains("a.pdf"), "{evidence_text}");
        assert!(!evidence_text.contains("無來源"), "{evidence_text}");
    }
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

fn task_json(t: &crate::scheduler::reminders::ScheduledTask) -> serde_json::Value {
    json!({
        "id": t.id,
        "name": if t.description.is_empty() { truncate_chars(&t.prompt, 40) } else { t.description.clone() },
        "cron": if t.trigger_type == "recurring" { t.trigger_value.clone() } else { "once".to_string() },
        "enabled": t.status == "active",
        "nextRun": t.next_run_at.clone().unwrap_or_else(|| "—".to_string()),
        // Full editable state (T3/T5): the edit form needs prompt + trigger
        // verbatim; status distinguishes paused vs completed one-shots.
        "prompt": t.prompt,
        "triggerType": t.trigger_type,
        "triggerValue": t.trigger_value,
        "status": t.status,
        "platform": t.platform,
        "botId": t.bot_id,
        "timezone": t.timezone,
        "expectedArtifact": t.expected_artifact,
        "artifactGraceSecs": t.artifact_grace_secs,
    })
}

/// GET /api/tasks — every active or paused task the portal may manage.
///
/// That is one combined list across configured bots (#417), not the shim
/// bot alone. Completed, cancelled, and soft-deleted rows stay hidden, as
/// do rows whose `bot_id` is not a configured bot.
pub async fn tasks(
    State(state): State<PortalState>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let managed = super::tasks_admin::managed_bot_ids(&state);
    let active = state
        .task_store
        .list_browsable()
        .await
        .map_err(PortalError::from)?;
    let out: Vec<serde_json::Value> = active
        .iter()
        .filter(|t| {
            let id = crate::platform::normalize_bot_id(&t.bot_id);
            managed.iter().any(|bot| bot == id)
        })
        .map(task_json)
        .collect();
    Ok(Json(serde_json::Value::Array(out)))
}

/// GET /api/schedule/timezone — effective default timezone (ADR-0022).
pub async fn schedule_timezone(
    State(state): State<PortalState>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let tz = state.schedule_tz;
    let now = chrono::Utc::now();
    Ok(Json(json!({
        "timezone": tz.tz.name(),
        "utcOffset": tz.utc_offset_label(now),
        "source": tz.source.as_str(),
    })))
}

#[derive(Deserialize)]
pub struct TaskId {
    pub id: String,
}

/// GET /api/tasks/{id}/runs — last runs for one task.
pub async fn task_runs(
    State(state): State<PortalState>,
    Path(p): Path<TaskId>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let task = state
        .task_store
        .get_by_id(&p.id)
        .await
        .map_err(PortalError::from)?
        .filter(|t| t.deleted_at.is_none())
        .ok_or_else(|| PortalError::not_found("task"))?;
    super::tasks_admin::portal_owns(&state, &task)?;
    let runs = state
        .task_store
        .get_task_runs(&task.id, 20)
        .await
        .map_err(PortalError::from)?;
    let out: Vec<serde_json::Value> = runs
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id,
                "runAt": r.run_at,
                "status": r.status,
                "error": r.error.map(|e| truncate_chars(&e, 300)),
                "response": r.response.map(|c| truncate_chars(&c, 400)),
            })
        })
        .collect();
    Ok(Json(serde_json::Value::Array(out)))
}

// ---------------------------------------------------------------------------
// Dashboard
// ---------------------------------------------------------------------------

/// GET /api/health — system vitals from /proc (Linux; best-effort elsewhere).
///
/// **Public** (no auth): the SPA polls it every 15 s and watches `bootId` to
/// detect a process restart, then re-authenticates via its stateless cookie
/// and reconciles chat history (ADR 0008B).
pub async fn health(State(state): State<PortalState>) -> Json<serde_json::Value> {
    let (mut cpu, mut mem_used, mut mem_total, mut disk) = (0.0, 0.0, 0.0, 0.0);
    if let Ok(mem) = tokio::fs::read_to_string("/proc/meminfo").await {
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        for line in mem.lines() {
            if let Some(v) = line.strip_prefix("MemTotal:") {
                total_kb = v.trim().trim_end_matches(" kB").trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("MemAvailable:") {
                avail_kb = v.trim().trim_end_matches(" kB").trim().parse().unwrap_or(0);
            }
        }
        mem_total = total_kb as f64 / 1_048_576.0;
        mem_used = (total_kb.saturating_sub(avail_kb)) as f64 / 1_048_576.0;
    }
    if let Ok(stat) = tokio::fs::read_to_string("/proc/stat").await {
        if let Some(line) = stat.lines().find(|l| l.starts_with("cpu ")) {
            let nums: Vec<u64> = line
                .split_whitespace()
                .skip(1)
                .filter_map(|v| v.parse().ok())
                .collect();
            if nums.len() >= 4 {
                let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
                let total: u64 = nums.iter().sum();
                cpu = if total > 0 {
                    (1.0 - idle as f64 / total as f64) * 100.0
                } else {
                    0.0
                };
            }
        }
    }
    if let Ok(o) = tokio::process::Command::new("df")
        .arg("-k")
        .arg("/")
        .output()
        .await
    {
        let text = String::from_utf8_lossy(&o.stdout);
        if let Some(line) = text.lines().nth(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if let Some(pct) = parts
                .get(4)
                .and_then(|p| p.trim_end_matches('%').parse::<f64>().ok())
            {
                disk = pct;
            }
        }
    }
    Json(json!({
        "cpuPercent": cpu.round(),
        "memUsedGb": (mem_used * 10.0).round() / 10.0,
        "memTotalGb": (mem_total * 10.0).round() / 10.0,
        "diskUsedPercent": disk.round(),
        "uptimeHours": (state.started_at.elapsed().as_secs() as f64 / 3600.0).round(),
        "bootId": state.boot_id,
    }))
}

/// GET /api/stats — counts for the dashboard stat tiles.
pub async fn stats(
    State(state): State<PortalState>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let model = state.agent.current_model().await;
    let providers = state.agent.provider_names();
    let conn = state.memory.connection();
    let conn = conn.lock().await;
    let message_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap_or(0);
    let conversation_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
        .unwrap_or(0);
    drop(conn);
    let tasks = state
        .task_store
        .list_active_for_bot(&state.bot_id())
        .await
        .map_err(PortalError::from)?;
    let skills = state.agent.skill_entries().await.len();
    Ok(Json(json!({
        "model": model,
        "providers": providers,
        "messageCount": message_count,
        "conversationCount": conversation_count,
        "activeTasks": tasks.len(),
        "skills": skills,
        // Prompt-budget telemetry (v1.0.12): measured prepare/compaction/
        // masking/hard-cap counters + peak tokens for this process.
        "promptBudget": crate::agent_prompt::prompt_budget_telemetry(),
        "modelRouting": crate::routing::routing_telemetry(),
        "portalEnabled": true,
    })))
}
