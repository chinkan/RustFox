//! Scheduler human-gate Telegram copy + inline Retry/Cancel (ADR-0038 Slice A).
//!
//! Copy skeleton and operator UX. Retry/Cancel still call `RerunQueue` APIs;
//! ADR-0039 continue-vs-replay is decided at kick time from a checkpoint row.
//! Cancel clears any timeout transcript checkpoint for that queue id.

use super::reruns::RerunQueue;
use crate::scheduler::reminders::ScheduledTaskStore;
use anyhow::Result;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};

/// Operator-facing gate reasons that share the ADR-0038 skeleton.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HumanGateKind {
    /// First-run wall-clock timeout (ADR-0024 → `enqueue_manual`).
    FirstRunTimeout,
    /// Timeout while an existing `rerun_id` is set.
    RerunTimeout,
    /// Max-iterations → human-gate.
    IterationStall,
    /// Second death → ask human.
    FailedTwice,
    /// Reply was not a verified task result (#330 / #333). Manual gate, no auto re-fire.
    UnverifiedResult,
    /// Schedule auto-continue budget is exhausted (ADR-0076 Decision 7).
    /// The chain did auto-continue, so this reason must not say it did not retry.
    AutoContinueBudget,
}

/// Parsed Retry / Cancel intent (inline button callback; legacy slash still parses).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateAction {
    Retry(String),
    Cancel(String),
}

impl GateAction {
    pub fn queue_id(&self) -> &str {
        match self {
            Self::Retry(id) | Self::Cancel(id) => id,
        }
    }
}

/// Outcome shown after answering the gate (ADR-0038 Q8/Q9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateOutcome {
    Retried,
    Cancelled,
    AlreadyDone,
}

impl GateOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retried => "Continued",
            Self::Cancelled => "Stopped",
            Self::AlreadyDone => "Already done",
        }
    }
}

/// Readable duration for operator copy (ADR-0038 Q2).
/// Whole minutes when `secs % 60 == 0`; otherwise a clear seconds form.
pub fn format_readable_duration(secs: u64) -> String {
    if secs > 0 && secs.is_multiple_of(60) {
        if secs == 60 {
            "1 minute".to_string()
        } else {
            format!("{} minutes", secs / 60)
        }
    } else {
        if secs == 1 {
            "1 second".to_string()
        } else {
            format!("{secs} seconds")
        }
    }
}

/// Short human label for a task: its description, else the prompt's first
/// line (markdown stripped, whitespace folded), capped at ~40 chars.
/// Mirrors the portal task-name fallback (`src/portal/data.rs`).
pub fn task_label(description: &str, prompt: &str) -> String {
    let desc = fold_ws(description);
    if !desc.is_empty() {
        return truncate_label(&desc, 40);
    }
    let first = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let stripped: String = first
        .trim()
        .trim_start_matches(['#', '>', '-', '*', ' '])
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '_'))
        .collect();
    let label = truncate_label(&fold_ws(&stripped), 40);
    if label.is_empty() {
        "Scheduled task".to_string()
    } else {
        label
    }
}

fn fold_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_label(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s.to_string()
    }
}

fn reason_for(kind: HumanGateKind, detail: &str) -> String {
    match kind {
        HumanGateKind::FirstRunTimeout | HumanGateKind::RerunTimeout => {
            format!("Ran {detail}, not finished. No auto-retry (some work may be done).")
        }
        HumanGateKind::IterationStall => {
            "Hit the step cap, not finished. No auto-retry (some work may be done).".to_string()
        }
        HumanGateKind::FailedTwice => {
            format!("Failed again: {}", truncate_label(&fold_ws(detail), 80))
        }
        HumanGateKind::UnverifiedResult => {
            "Result not verified. No auto-retry (some work may be done).".to_string()
        }
        // ADR-0076 Decision 7. The chain did auto-continue; do not claim it
        // did not retry. `detail` carries the stuck phrase when known.
        HumanGateKind::AutoContinueBudget => {
            if detail.contains("cap") {
                "Auto-continued twice, still not done (step cap).".to_string()
            } else if detail.is_empty() {
                "Auto-continued twice, still not done.".to_string()
            } else {
                format!("Auto-continued twice, still not done ({detail}).")
            }
        }
    }
}

/// ADR-0076 Decision 7. One human-gate when the auto-continue budget is
/// exhausted. Short Cantonese copy: title, task label, one reason line.
/// No UUID in the body — the inline Continue/Stop keyboard carries the queue id
/// in its callback data (unchanged format, so old messages still work).
pub fn cap_exhausted_gate_message(label: &str) -> String {
    cap_gate_message(label, "")
}

/// #467 cap / no-progress gate. `detail` is the stuck phrase (e.g.
/// `used 30 / remaining 0 / cap 30` or a readable duration); only its
/// kind is shown, never the raw numbers or any id.
pub fn cap_gate_message(label: &str, detail: &str) -> String {
    format_human_gate_message(HumanGateKind::AutoContinueBudget, detail, label)
}

/// IterationStall gate. Numbers stay in logs/run rows, not the chat copy.
pub fn iteration_stall_gate_message(label: &str) -> String {
    format_human_gate_message(HumanGateKind::IterationStall, "", label)
}

/// Short English gate copy (Kan 2026-12-25, for all users): three lines,
/// zero UUID, buttons only. The label keeps the task description language.
/// `label` is [`task_label`] output naming what the task is.
pub fn format_human_gate_message(kind: HumanGateKind, detail: &str, label: &str) -> String {
    let label = if label.trim().is_empty() {
        "Scheduled task"
    } else {
        label.trim()
    };
    format!(
        "⏸ Stopped — needs your call\n{label}\n{}",
        reason_for(kind, detail)
    )
}

/// Callback data `rerun:retry:<uuid>` / `rerun:cancel:<uuid>` (≤64 bytes).
pub fn callback_data(action: &GateAction) -> String {
    let data = match action {
        GateAction::Retry(id) => format!("rerun:retry:{id}"),
        GateAction::Cancel(id) => format!("rerun:cancel:{id}"),
    };
    debug_assert!(
        data.len() <= 64,
        "Telegram callback_data must be ≤64 bytes, got {}",
        data.len()
    );
    data
}

/// Parse `rerun:retry:<id>` / `rerun:cancel:<id>` (reject if >64 bytes).
pub fn parse_rerun_callback(data: &str) -> Option<GateAction> {
    if data.len() > 64 {
        return None;
    }
    if let Some(id) = data.strip_prefix("rerun:retry:") {
        if !id.is_empty() {
            return Some(GateAction::Retry(id.to_string()));
        }
    }
    if let Some(id) = data.strip_prefix("rerun:cancel:") {
        if !id.is_empty() {
            return Some(GateAction::Cancel(id.to_string()));
        }
    }
    None
}

/// Deterministic `/retry <id>` / `/cancel <id>` only (no NL).
pub fn parse_gate_slash(cmd: &str, arg: &str) -> Option<GateAction> {
    let id = arg.trim();
    if id.is_empty() {
        return None;
    }
    match cmd {
        "retry" => Some(GateAction::Retry(id.to_string())),
        "cancel" => Some(GateAction::Cancel(id.to_string())),
        _ => None,
    }
}

/// Inline Retry / Cancel keyboard for a queue row.
pub fn human_gate_keyboard(queue_id: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(
            "▶ Continue",
            callback_data(&GateAction::Retry(queue_id.to_string())),
        ),
        InlineKeyboardButton::callback(
            "⏹ Stop",
            callback_data(&GateAction::Cancel(queue_id.to_string())),
        ),
    ]])
}

/// Empty markup to strip buttons on edit.
pub fn empty_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new())
}

/// Apply Retry/Cancel via existing queue APIs, with bot ownership check.
///
/// Already-handled / unknown / other-bot rows → [`GateOutcome::AlreadyDone`]
/// (idempotent; no double-dispatch).
pub async fn apply_gate_action(
    queue: &RerunQueue,
    task_store: &ScheduledTaskStore,
    bot_id: &str,
    action: &GateAction,
) -> Result<GateOutcome> {
    let id = action.queue_id();
    let Some(row) = queue.get(id).await? else {
        return Ok(GateOutcome::AlreadyDone);
    };
    match task_store.get_by_id(&row.task_id).await? {
        Some(task) if task.bot_id == bot_id => {}
        _ => return Ok(GateOutcome::AlreadyDone),
    }
    match action {
        GateAction::Retry(_) => {
            if queue.retry(id).await? {
                Ok(GateOutcome::Retried)
            } else {
                Ok(GateOutcome::AlreadyDone)
            }
        }
        GateAction::Cancel(_) => {
            if queue.cancel(id).await? {
                // ADR-0039: abandon must not leave a stale continue checkpoint.
                let checkpoints =
                    crate::scheduler::checkpoint::CheckpointStore::new(queue.connection());
                let _ = checkpoints.clear(id).await;
                let _ = checkpoints.clear_task(&row.task_id).await;
                Ok(GateOutcome::Cancelled)
            } else {
                Ok(GateOutcome::AlreadyDone)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::reruns::RerunQueue;
    use rusqlite::Connection;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[test]
    fn readable_duration_english() {
        assert_eq!(format_readable_duration(900), "15 minutes");
        assert_eq!(format_readable_duration(60), "1 minute");
        assert_eq!(format_readable_duration(90), "90 seconds");
        assert_eq!(format_readable_duration(1), "1 second");
        assert_eq!(format_readable_duration(0), "0 seconds");
    }

    #[test]
    fn task_label_prefers_description() {
        assert_eq!(
            task_label("日間發布：AI新聞／日報／GitHub", "long prompt"),
            "日間發布：AI新聞／日報／GitHub"
        );
        assert_eq!(task_label("  每日  朝報 ", "p"), "每日 朝報");
    }

    #[test]
    fn task_label_falls_back_to_prompt_first_line() {
        assert_eq!(
            task_label("", "# **每日** `arXiv` 摘要\n第二行唔要"),
            "每日 arXiv 摘要"
        );
        assert_eq!(task_label("", ""), "Scheduled task");
        assert_eq!(task_label(" ", "   \n  "), "Scheduled task");
    }

    #[test]
    fn task_label_truncates_long_text() {
        let label = task_label(&"長".repeat(60), "");
        assert_eq!(label.chars().count(), 41);
        assert!(label.ends_with('…'));
    }

    #[test]
    fn cap_gate_copy_is_short_english_zero_uuid() {
        let msg = cap_gate_message(
            "日間發布：AI新聞／日報／GitHub",
            "used 30 / remaining 0 / cap 30",
        );
        assert_eq!(
            msg,
            "⏸ Stopped — needs your call\n日間發布：AI新聞／日報／GitHub\nAuto-continued twice, still not done (step cap)."
        );
        assert!(!msg.contains("/retry") && !msg.contains("/cancel"));
        assert!(msg.chars().count() < 140, "{msg}");
        assert_eq!(msg.lines().count(), 3);
    }

    #[test]
    fn every_gate_kind_is_three_lines_zero_uuid() {
        let cases = [
            (HumanGateKind::FirstRunTimeout, "15 minutes"),
            (HumanGateKind::RerunTimeout, "15 minutes"),
            (
                HumanGateKind::IterationStall,
                "used 30 / remaining 0 / cap 30",
            ),
            (HumanGateKind::FailedTwice, "boom"),
            (HumanGateKind::UnverifiedResult, "guard rewrite detail"),
            (HumanGateKind::AutoContinueBudget, "15 minutes"),
        ];
        for (kind, detail) in cases {
            let msg = format_human_gate_message(kind, detail, "每日朝報");
            assert_eq!(msg.lines().count(), 3, "{kind:?}: {msg}");
            assert!(
                msg.starts_with("⏸ Stopped — needs your call\n每日朝報\n"),
                "{msg}"
            );
            assert!(!msg.contains("/retry") && !msg.contains("(id:"), "{msg}");
            assert!(msg.chars().count() < 200, "{kind:?}: {msg}");
        }
    }

    #[test]
    fn timeout_and_failed_twice_reasons() {
        let t = format_human_gate_message(
            HumanGateKind::FirstRunTimeout,
            &format_readable_duration(900),
            "每日朝報",
        );
        assert!(
            t.contains("Ran 15 minutes, not finished. No auto-retry"),
            "{t}"
        );
        let f = format_human_gate_message(HumanGateKind::FailedTwice, &"x".repeat(200), "每日朝報");
        assert!(f.contains("Failed again: "), "{f}");
        assert!(f.chars().count() < 200, "{f}");
    }

    #[test]
    fn iteration_stall_gate_hides_numbers() {
        let msg = iteration_stall_gate_message("每日朝報");
        assert!(msg.contains("Hit the step cap"), "{msg}");
        assert!(!msg.contains("used"), "{msg}");
    }

    #[test]
    fn keyboard_labels_english_callback_unchanged() {
        let kb = human_gate_keyboard("550e8400-e29b-41d4-a716-446655440000");
        let row = &kb.inline_keyboard[0];
        assert_eq!(row[0].text, "▶ Continue");
        assert_eq!(row[1].text, "⏹ Stop");
    }

    #[test]
    fn callback_parse_roundtrip_and_size() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        let retry = GateAction::Retry(id.to_string());
        let cancel = GateAction::Cancel(id.to_string());
        let rd = callback_data(&retry);
        let cd = callback_data(&cancel);
        assert!(rd.len() <= 64, "retry callback {rd} len {}", rd.len());
        assert!(cd.len() <= 64, "cancel callback {cd} len {}", cd.len());
        assert_eq!(parse_rerun_callback(&rd), Some(retry));
        assert_eq!(parse_rerun_callback(&cd), Some(cancel));
        assert_eq!(parse_rerun_callback("model_select:foo"), None);
        assert_eq!(
            parse_rerun_callback(&format!("rerun:retry:{}", "x".repeat(60))),
            None
        );
    }

    #[test]
    fn slash_parse_only_retry_cancel_with_id() {
        assert_eq!(
            parse_gate_slash("retry", "abc"),
            Some(GateAction::Retry("abc".into()))
        );
        assert_eq!(
            parse_gate_slash("cancel", " abc "),
            Some(GateAction::Cancel("abc".into()))
        );
        assert_eq!(parse_gate_slash("retry", ""), None);
        assert_eq!(parse_gate_slash("cancel", ""), None);
        assert_eq!(parse_gate_slash("stop", "abc"), None);
    }

    async fn queue_and_store() -> (RerunQueue, ScheduledTaskStore, String) {
        let conn = Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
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
                 VALUES ('t1', '42', '1', 'telegram', 'one_shot', '2026-01-01T00:00:00Z', 'p', 'd', 'bot-a')",
                [],
            )
            .unwrap();
        }
        let q = RerunQueue::new(Arc::clone(&conn));
        let store = ScheduledTaskStore::new(conn);
        let id = q.enqueue_manual("t1", "run-1", "test gate").await.unwrap();
        (q, store, id)
    }

    #[tokio::test]
    async fn apply_retry_then_idempotent_already_done() {
        let (q, store, id) = queue_and_store().await;
        let action = GateAction::Retry(id.clone());
        let first = apply_gate_action(&q, &store, "bot-a", &action)
            .await
            .unwrap();
        assert_eq!(first, GateOutcome::Retried);
        // ADR-0040: apply_gate_action Retry makes the row due immediately
        // (kick is wired in Telegram handlers / Agent::kick_human_retry).
        let due = q.due().await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id);
        let second = apply_gate_action(&q, &store, "bot-a", &action)
            .await
            .unwrap();
        assert_eq!(second, GateOutcome::AlreadyDone);
    }

    #[tokio::test]
    async fn apply_cancel_does_not_make_row_due() {
        let (q, store, id) = queue_and_store().await;
        let action = GateAction::Cancel(id.clone());
        assert_eq!(
            apply_gate_action(&q, &store, "bot-a", &action)
                .await
                .unwrap(),
            GateOutcome::Cancelled
        );
        assert!(
            q.due().await.unwrap().is_empty(),
            "cancel must not kick / must not leave a due queued row"
        );
    }

    #[tokio::test]
    async fn apply_cancel_clears_transcript_checkpoint() {
        let (q, store, id) = queue_and_store().await;
        let cps = crate::scheduler::checkpoint::CheckpointStore::new(q.connection());
        let snap = crate::scheduler::checkpoint::TranscriptCheckpoint {
            messages: vec![],
            iteration: 1,
            dangling_tool_ids: vec![],
            stop_kind: crate::scheduler::checkpoint::CheckpointStopKind::Timeout,
        };
        cps.save(&id, Some("run-1"), &snap).await.unwrap();
        assert!(cps.get(&id).await.unwrap().is_some());
        let action = GateAction::Cancel(id.clone());
        assert_eq!(
            apply_gate_action(&q, &store, "bot-a", &action)
                .await
                .unwrap(),
            GateOutcome::Cancelled
        );
        assert!(
            cps.get(&id).await.unwrap().is_none(),
            "cancel must clear checkpoint so Retry cannot silently continue"
        );
    }

    #[tokio::test]
    async fn apply_cancel_then_idempotent_already_done() {
        let (q, store, id) = queue_and_store().await;
        let action = GateAction::Cancel(id.clone());
        assert_eq!(
            apply_gate_action(&q, &store, "bot-a", &action)
                .await
                .unwrap(),
            GateOutcome::Cancelled
        );
        assert_eq!(
            apply_gate_action(&q, &store, "bot-a", &action)
                .await
                .unwrap(),
            GateOutcome::AlreadyDone
        );
    }

    #[tokio::test]
    async fn other_bot_is_already_done_no_dispatch() {
        let (q, store, id) = queue_and_store().await;
        let action = GateAction::Retry(id.clone());
        assert_eq!(
            apply_gate_action(&q, &store, "other-bot", &action)
                .await
                .unwrap(),
            GateOutcome::AlreadyDone
        );
        let row = q.get(&id).await.unwrap().unwrap();
        assert_eq!(row.state.as_str(), "awaiting_user");
    }

    #[tokio::test]
    async fn missing_row_is_already_done() {
        let (q, store, _) = queue_and_store().await;
        let action = GateAction::Cancel("no-such-id".into());
        assert_eq!(
            apply_gate_action(&q, &store, "bot-a", &action)
                .await
                .unwrap(),
            GateOutcome::AlreadyDone
        );
    }
}
