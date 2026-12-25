use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{Context, Result};
use tracing::{info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use rustfox::agent::Agent;
use rustfox::config::Config;
use rustfox::mcp::McpManager;
use rustfox::memory::MemoryStore;
use rustfox::platform;
use rustfox::provider;
use rustfox::scheduler::progress::{self, StopKind};
use rustfox::scheduler::tasks::register_builtin_tasks;
use rustfox::scheduler::Scheduler;
use rustfox::setup;
use rustfox::skills::loader::load_skills_from_dir;
use rustfox::tool_registry::ToolUiMode;

async fn send_schedule_reply(
    bot: &Option<Arc<teloxide::Bot>>,
    chat_id: teloxide::types::ChatId,
    text: &str,
    format: rustfox::platform::telegram::MessageFormat,
    outbound: &MemoryStore,
) -> anyhow::Result<()> {
    let Some(bot) = bot else {
        tracing::info!("schedule reply skipped; this telegram bot does not own the run");
        return Ok(());
    };
    rustfox::platform::telegram::send_markdown_message(bot, chat_id, text, format, outbound)
        .await
        .map_err(|e| anyhow::anyhow!(e))
}

/// Short task label for human-gate copy: description, else prompt first line.
async fn gate_task_label(
    store: &rustfox::scheduler::reminders::ScheduledTaskStore,
    task_id: &str,
) -> String {
    match store.get_by_id(task_id).await {
        Ok(Some(task)) => {
            rustfox::scheduler::human_gate::task_label(&task.description, &task.prompt)
        }
        _ => "Scheduled task".to_string(),
    }
}

/// ADR-0038 human-gate DM: copy skeleton + inline Retry/Cancel.
async fn send_human_gate_reply(
    bot: &Option<Arc<teloxide::Bot>>,
    chat_id: teloxide::types::ChatId,
    text: &str,
    queue_id: &str,
) -> anyhow::Result<()> {
    let Some(bot) = bot else {
        tracing::info!("human-gate reply skipped; this telegram bot does not own the run");
        return Ok(());
    };
    rustfox::platform::telegram::send_human_gate_message(bot, chat_id, text, queue_id)
        .await
        .map_err(|e| anyhow::anyhow!(e))
}

/// #330 / #333: decide `completed` vs manual dead-letter before the run row
/// is updated. A missing task row still runs the guard and heuristic checks.
async fn judge_scheduled_run(
    agent: &Agent,
    req: &rustfox::agent::ScheduledJobRequest,
    response: &str,
    rewritten_by_guard: Option<rustfox::loop_runner::GuardKind>,
    run_started_at: chrono::DateTime<chrono::Utc>,
) -> rustfox::scheduler::completion::ScheduleCompletion {
    use rustfox::scheduler::completion::{
        judge_schedule_completion, prove_artifact, ScheduleCompletionInput,
        DEFAULT_ARTIFACT_GRACE_SECS,
    };
    let loaded = match req.task_store.get_by_id(&req.task_id).await {
        Ok(task) => task,
        Err(e) => {
            tracing::warn!(
                "Failed to load task {} before completion check: {e:#}",
                req.task_id
            );
            None
        }
    };
    let (expected_artifact, grace_secs) = match loaded.as_ref() {
        Some(task) => (task.expected_artifact.as_deref(), task.artifact_grace_secs),
        None => (None, DEFAULT_ARTIFACT_GRACE_SECS),
    };
    let artifact = prove_artifact(
        agent
            .config
            .resolved_home()
            .map(std::path::PathBuf::as_path),
        expected_artifact,
        run_started_at,
        grace_secs,
    );
    judge_schedule_completion(&ScheduleCompletionInput {
        response,
        rewritten_by_guard,
        expected_artifact,
        artifact,
    })
}

/// Guard rewrite, missing artifact, or short clarify/menu reply. Same manual
/// gate as max-iterations: `enqueue_manual` / `mark_awaiting_user`, never the
/// transient auto re-fire queue. Does not retire a one-shot or supersede a
/// live gate.
async fn record_unverified_schedule_failure(
    req: &rustfox::agent::ScheduledJobRequest,
    queue: &rustfox::scheduler::reruns::RerunQueue,
    run_id: &str,
    response: &str,
    fail_reason: &str,
    transcript: Option<&rustfox::scheduler::checkpoint::TranscriptCheckpoint>,
    outbound: &MemoryStore,
) {
    if let Err(e) = req
        .task_store
        .update_run(run_id, Some(response), Some(fail_reason), "failed")
        .await
    {
        tracing::warn!("Failed to mark run {run_id} unverified: {e:#}");
    }
    let queue_id = match &req.rerun_id {
        Some(rid) => {
            if let Err(e) = queue.mark_awaiting_user(rid, fail_reason).await {
                tracing::warn!("Failed to mark rerun {rid} awaiting_user: {e:#}");
            }
            Some(rid.clone())
        }
        None => match queue
            .enqueue_manual(&req.task_id, run_id, fail_reason)
            .await
        {
            Ok(qid) => {
                tracing::info!(
                    "Unverified result on task {} → human-gated queue row {qid}",
                    req.task_id
                );
                Some(qid)
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to record unverified gate for {}: {e:#}",
                    req.task_id
                );
                None
            }
        },
    };
    // ADR-0054: guard-rewrite gates persist a transcript checkpoint. Other
    // unverified failures pass `transcript = None` and stay full replay.
    if let (Some(qid), Some(snap)) = (queue_id.as_deref(), transcript) {
        save_transcript_checkpoint(queue.connection(), qid, run_id, Some(snap)).await;
    }
    if let Ok(cv) = req.incoming.chat_id.parse::<i64>() {
        let chat = teloxide::types::ChatId(cv);
        if let Some(qid) = queue_id.as_deref() {
            let label = gate_task_label(&req.task_store, &req.task_id).await;
            let note = rustfox::scheduler::human_gate::format_human_gate_message(
                rustfox::scheduler::human_gate::HumanGateKind::UnverifiedResult,
                fail_reason,
                &label,
            );
            let _ = send_human_gate_reply(&req.owning_telegram_bot, chat, &note, qid).await;
        }
        let _ = send_schedule_reply(
            &req.owning_telegram_bot,
            chat,
            response,
            rustfox::platform::telegram::MessageFormat::Auto,
            outbound,
        )
        .await;
    }
}

async fn persist_completed_schedule_run(
    req: &rustfox::agent::ScheduledJobRequest,
    queue: &rustfox::scheduler::reruns::RerunQueue,
    run_id: &str,
    response: &str,
) {
    if let Err(e) = req
        .task_store
        .update_run(run_id, Some(response), None, "completed")
        .await
    {
        tracing::warn!("Failed to update scheduled task run record: {e}");
    }
    let trig = if req.is_recurring {
        "recurring"
    } else {
        "one_shot"
    };
    if let Err(e) = req
        .task_store
        .retire_completed_one_shot(&req.task_id, trig)
        .await
    {
        tracing::warn!("Failed to retire completed one-shot {}: {e:#}", req.task_id);
    }
    if let Some(rid) = &req.rerun_id {
        if let Err(e) = queue.mark_done(rid).await {
            tracing::warn!("Failed to mark rerun {rid} done: {e:#}");
        } else {
            tracing::info!("Rerun {rid} succeeded — queue row closed");
        }
    }
    if let Err(e) = queue.supersede_live_for_task(&req.task_id).await {
        tracing::warn!("Failed to supersede live reruns for {}: {e:#}", req.task_id);
    }
    let checkpoints = rustfox::scheduler::checkpoint::CheckpointStore::new(queue.connection());
    if let Err(e) = checkpoints.clear_task(&req.task_id).await {
        tracing::warn!("Failed to clear checkpoints for {}: {e:#}", req.task_id);
    }
}

/// Apply the ADR-0054 daily-file action. Returns whether this stop should
/// also `checkpoints.save` on the human-gate queue id.
fn settle_daily_progress(
    workspace: &std::path::Path,
    task_id: &str,
    date: &str,
    kind: StopKind,
    evidence: &str,
) -> bool {
    let plan = progress::plan_cross_run(kind, evidence);
    if let Err(e) = progress::apply(workspace, task_id, date, plan.daily) {
        tracing::warn!("Failed to update daily run progress for {task_id}: {e:#}");
    }
    plan.save_transcript
}

async fn run_progress_date(
    req: &rustfox::agent::ScheduledJobRequest,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let tz = match req.task_store.get_by_id(&req.task_id).await {
        Ok(Some(task)) => task.timezone,
        Ok(None) => {
            tracing::warn!(
                "No task row for {} when dating run progress; using UTC",
                req.task_id
            );
            "UTC".to_string()
        }
        Err(e) => {
            tracing::warn!(
                "Failed to load task {} timezone for run progress: {e:#}",
                req.task_id
            );
            "UTC".to_string()
        }
    };
    progress::local_calendar_date(&tz, now)
}

async fn save_transcript_checkpoint(
    conn: std::sync::Arc<tokio::sync::Mutex<rusqlite::Connection>>,
    queue_id: &str,
    run_id: &str,
    snap: Option<&rustfox::scheduler::checkpoint::TranscriptCheckpoint>,
) {
    let store = rustfox::scheduler::checkpoint::CheckpointStore::new(conn);
    match store.save_if_present(queue_id, Some(run_id), snap).await {
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("Failed to save transcript checkpoint for {queue_id}: {e:#}");
        }
    }
}

/// Mid-run checkpoint after each completed tool (ADR-0067). Awaited by the
/// loop before the next tool starts. Not written mid-tool or mid-LLM-stream.
fn scheduled_tool_checkpoint_hook(
    conn: std::sync::Arc<tokio::sync::Mutex<rusqlite::Connection>>,
    task_id: String,
    run_id: String,
    base_iter: u32,
) -> rustfox::loop_runner::ToolCompletedHook {
    std::sync::Arc::new(move |messages, local_iters| {
        let store =
            rustfox::scheduler::checkpoint::CheckpointStore::new(std::sync::Arc::clone(&conn));
        let task_id = task_id.clone();
        let run_id = run_id.clone();
        let iteration = base_iter.saturating_add(local_iters);
        Box::pin(async move {
            let checkpoint = rustfox::scheduler::checkpoint::TranscriptCheckpoint::from_messages(
                messages,
                iteration,
                rustfox::scheduler::checkpoint::CheckpointStopKind::MidRun,
            );
            if let Err(e) = store.save_midrun(&task_id, &run_id, &checkpoint).await {
                tracing::warn!("mid-run checkpoint for {task_id} failed: {e:#}");
            }
        })
    })
}

/// Timeout or max-iterations: notify once and dispatch continue. No Retry button.
#[allow(clippy::too_many_arguments)]
async fn resume_scheduled_stop(
    agent: &Arc<Agent>,
    queue: &rustfox::scheduler::reruns::RerunQueue,
    req: &rustfox::agent::ScheduledJobRequest,
    run_id: &str,
    workspace: &std::path::Path,
    progress_date: &str,
    kind: StopKind,
    transcript: Option<rustfox::scheduler::checkpoint::TranscriptCheckpoint>,
    evidence: &str,
    notice_detail: &str,
) {
    // Event runs use the scheduled iteration and timeout caps. Auto-resume
    // stays on scheduled_tasks (ADR-0067). There is no second budget.
    if req.event_fired {
        tracing::info!(
            "Event run {} stopped ({evidence}); auto-resume is not started",
            req.task_id
        );
        return;
    }
    let checkpoint_kind = match kind {
        StopKind::Timeout => rustfox::scheduler::checkpoint::CheckpointStopKind::Timeout,
        StopKind::MaxIterations => {
            rustfox::scheduler::checkpoint::CheckpointStopKind::MaxIterations
        }
        _ => return,
    };
    let _ = settle_daily_progress(workspace, &req.task_id, progress_date, kind, evidence);
    let checkpoints = rustfox::scheduler::checkpoint::CheckpointStore::new(queue.connection());
    let snap = match transcript {
        Some(mut cp) => {
            cp.stop_kind = checkpoint_kind;
            Some(cp)
        }
        None => match checkpoints
            .latest_resumable(&req.task_id, Some(run_id))
            .await
        {
            Ok(Some((_, mut cp))) => {
                cp.stop_kind = checkpoint_kind;
                Some(cp)
            }
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(
                    "Failed to load mid-run checkpoint for {}: {e:#}",
                    req.task_id
                );
                None
            }
        },
    };
    let Some(snap) = snap else {
        tracing::warn!(
            "Scheduled task {} stopped ({evidence}) with no checkpoint; not full-replaying",
            req.task_id
        );
        return;
    };
    match rustfox::scheduler::auto_resume::bind_stop_for_auto_resume(
        queue,
        &checkpoints,
        &req.task_store,
        &req.task_id,
        run_id,
        req.rerun_id.as_deref(),
        &snap,
        evidence,
    )
    .await
    {
        Ok(outcome) => {
            let label = gate_task_label(&req.task_store, &req.task_id).await;
            let notices = rustfox::scheduler::auto_resume::notices_for_bind(
                &outcome,
                checkpoint_kind,
                notice_detail,
                &req.task_id,
                &label,
            );
            for line in &notices.log_lines {
                tracing::info!("{line}");
            }
            // ADR-0076: in-cap continues log only. The cap stop is one human-gate
            // on the owning chat (Telegram, including portal-created schedules
            // that deliver there). No per-segment "will auto-continue" chat line.
            if let Some(rustfox::scheduler::auto_resume::UserChatNotice::CapGate {
                queue_id,
                text,
            }) = notices.chat
            {
                deliver_cap_human_gate(
                    &req.owning_telegram_bot,
                    &req.incoming.chat_id,
                    &queue_id,
                    &text,
                )
                .await;
            }
            if let rustfox::scheduler::auto_resume::BindOutcome::Ready(qid) = outcome {
                dispatch_rerun(agent, queue, &qid).await;
            }
        }
        Err(e) => tracing::warn!("Auto-resume bind failed for {}: {e:#}", req.task_id),
    }
}

/// One ADR-0076 cap human-gate. Inline Retry/Cancel when a Telegram bot owns the chat.
async fn deliver_cap_human_gate(
    bot: &Option<Arc<teloxide::Bot>>,
    chat_id: &str,
    queue_id: &str,
    text: &str,
) {
    let Ok(cv) = chat_id.parse::<i64>() else {
        tracing::info!(
            "cap human-gate not sent; chat_id is not a Telegram chat for queue {queue_id}"
        );
        return;
    };
    let _ = send_human_gate_reply(bot, teloxide::types::ChatId(cv), text, queue_id).await;
}

async fn dispatch_rerun(
    agent: &Arc<Agent>,
    queue: &rustfox::scheduler::reruns::RerunQueue,
    queue_id: &str,
) {
    let row = match queue.get(queue_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("Auto-resume lookup failed for {queue_id}: {e:#}");
            return;
        }
    };
    let bots = {
        let guard = agent
            .telegram_bots
            .read()
            .unwrap_or_else(|err| err.into_inner());
        guard.clone()
    };
    if let Err(e) =
        Agent::claim_and_dispatch_rerun(queue, &agent.task_store, &agent.job_tx, &bots, &row).await
    {
        tracing::warn!("Auto-resume dispatch failed for {queue_id}: {e:#}");
    }
}

/// Startup (`heal_dead_claims`) or the 60-second restore tick.
async fn restore_incomplete_scheduled(agent: &Arc<Agent>, heal_dead_claims: bool) {
    let queue = rustfox::scheduler::reruns::RerunQueue::new(agent.memory.connection());
    let checkpoints =
        rustfox::scheduler::checkpoint::CheckpointStore::new(agent.memory.connection());
    let live = agent.live_scheduled.snapshot();
    let scan = match rustfox::scheduler::auto_resume::queue_ids_to_restore(
        &queue,
        &checkpoints,
        &agent.task_store,
        &live,
        heal_dead_claims,
    )
    .await
    {
        Ok(scan) => scan,
        Err(e) => {
            tracing::warn!("Scheduled auto-resume scan failed: {e:#}");
            return;
        }
    };
    if !scan.dispatch.is_empty() {
        tracing::info!(
            "Scheduled auto-resume: dispatching {} checkpoint continue(s)",
            scan.dispatch.len()
        );
    }
    for id in &scan.dispatch {
        dispatch_rerun(agent, &queue, id).await;
    }
    for id in &scan.cap_exhausted {
        notify_restored_cap_gate(agent, &queue, id).await;
    }
}

/// Cap stop discovered on startup or the restore tick. One human-gate, same copy
/// as a live cap stop. The row is already `awaiting_user`, so a later scan does not repeat it.
async fn notify_restored_cap_gate(
    agent: &Arc<Agent>,
    queue: &rustfox::scheduler::reruns::RerunQueue,
    queue_id: &str,
) {
    let task_id = match queue.get(queue_id).await {
        Ok(Some(row)) => row.task_id,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("cap human-gate lookup failed for {queue_id}: {e:#}");
            return;
        }
    };
    let task = match agent.task_store.get_by_id(&task_id).await {
        Ok(Some(task)) => task,
        Ok(None) => {
            tracing::info!("cap human-gate skipped; task {task_id} is gone");
            return;
        }
        Err(e) => {
            tracing::warn!("cap human-gate task lookup failed for {task_id}: {e:#}");
            return;
        }
    };
    let label = rustfox::scheduler::human_gate::task_label(&task.description, &task.prompt);
    let notices = rustfox::scheduler::auto_resume::notices_for_bind(
        &rustfox::scheduler::auto_resume::BindOutcome::AwaitingUser(queue_id.to_string()),
        rustfox::scheduler::checkpoint::CheckpointStopKind::Other,
        "",
        &task_id,
        &label,
    );
    for line in &notices.log_lines {
        tracing::info!("{line}");
    }
    let Some(rustfox::scheduler::auto_resume::UserChatNotice::CapGate { queue_id, text }) =
        notices.chat
    else {
        return;
    };
    let bots = {
        let guard = agent
            .telegram_bots
            .read()
            .unwrap_or_else(|err| err.into_inner());
        guard.clone()
    };
    let owner = rustfox::scheduler::reminders::owning_bot(&task.bot_id, &bots).cloned();
    deliver_cap_human_gate(&owner, &task.chat_id, &queue_id, &text).await;
}

/// One scheduled job: persist, `process_message_outcome`, reply / ADR-0013 dead-letter.
/// Returns the stop reason (`None` on hard error).
///
/// The runner releases the scheduled TurnGate lane on its own. This stop is
/// not applied to the interactive auto-continue guard (ADR-0052).
async fn run_one_scheduled_job(
    agent: Arc<Agent>,
    queue_for_runner: rustfox::scheduler::reruns::RerunQueue,
    req: &rustfox::agent::ScheduledJobRequest,
) -> Option<rustfox::agent::RunStop> {
    // Event accepts already inserted the running row. The cron overlap check
    // would see that row and drop the job.
    if req.rerun_id.is_none() && !req.event_fired {
        let live = agent.live_scheduled.snapshot();
        match rustfox::scheduler::auto_resume::fresh_cron_blocked(
            &queue_for_runner,
            &req.task_store,
            &live,
            &req.task_id,
        )
        .await
        {
            Ok(true) => {
                tracing::info!(
                    "Skipping scheduled fire for {}: a run, auto-resume, or human gate is already active",
                    req.task_id
                );
                return None;
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("cron overlap check failed for {}: {e:#}", req.task_id);
            }
        }
    }
    let _live_hold = agent.live_scheduled.hold(&req.task_id);
    let run_started_at = chrono::Utc::now();
    let run_id = if let Some(existing) = req.existing_run_id.clone() {
        existing
    } else {
        let run_id = uuid::Uuid::new_v4().to_string();
        let run_at = run_started_at.format("%Y-%m-%dT%H:%M:%S").to_string();
        if let Err(e) = req
            .task_store
            .insert_run(&run_id, &req.task_id, &run_at, None, None, "running")
            .await
        {
            tracing::warn!("Failed to persist scheduled task run record: {}", e);
        }
        run_id
    };

    // ADR-0024: wall-clock timeout around the scheduled agent call.
    // ADR-0039: pass continue_from when Retry loaded a transcript checkpoint.
    // ADR-0054: a fresh run (no checkpoint) injects today's progress file.
    let timeout_secs = agent.config.scheduler_run_timeout_secs();
    let progress_date = run_progress_date(req, run_started_at).await;
    let workspace = agent.config.sandbox.allowed_directory.clone();
    let mut incoming = req.incoming.clone();
    if req.continue_from.is_none() {
        match progress::load(&workspace, &req.task_id, &progress_date) {
            Ok(Some(progress)) => {
                info!(
                    task_id = %req.task_id,
                    attempt = progress.attempt,
                    "same-day run progress found; injecting continue instruction"
                );
                incoming.text = progress::inject_instruction(&incoming.text, &progress);
            }
            Ok(None) => {}
            Err(e) => {
                warn!(
                    "Failed to read daily run progress for {}: {e:#}",
                    req.task_id
                );
            }
        }
    }
    let continue_from = req.continue_from.clone();
    let base_iter = continue_from.as_ref().map(|cp| cp.iteration).unwrap_or(0);
    let on_tool_completed = scheduled_tool_checkpoint_hook(
        agent.memory.connection(),
        req.task_id.clone(),
        run_id.clone(),
        base_iter,
    );
    let event_fired = req.event_fired;
    let call = agent.process_message_outcome(
        &incoming,
        None,
        None,
        ToolUiMode::Minimal,
        continue_from,
        Some(on_tool_completed),
    );
    let mut run_fut = Box::pin(async move {
        if event_fired {
            rustfox::event_trigger::in_event_run(call).await
        } else {
            call.await
        }
    });
    let processed = match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        &mut run_fut,
    )
    .await
    {
        Ok(result) => result,
        Err(_elapsed) => {
            tracing::warn!(
                "Scheduled task {} timed out after {timeout_secs}s — cancelling",
                req.task_id
            );
            // Cancel the scheduled lane only (ADR-0052). An interactive turn
            // on the same session key keeps its token and its tools.
            // Best-effort wait for the cancel to land before dropping the fut.
            let _ = agent
                .cancel_scheduled_run(&req.incoming.bot_id, &req.incoming.user_id)
                .await;
            let cancelled_outcome =
                match tokio::time::timeout(std::time::Duration::from_secs(2), &mut run_fut).await {
                    Ok(Ok(outcome)) => Some(outcome),
                    Ok(Err(e)) => {
                        tracing::warn!(
                            "Scheduled task {} error after timeout cancel: {e:#}",
                            req.task_id
                        );
                        None
                    }
                    Err(_) => None,
                };
            let transcript = cancelled_outcome.and_then(|o| o.transcript);

            let reason = rustfox::scheduler::reminders::RUN_TIMEOUT_ERROR;
            if let Err(e) = req
                .task_store
                .update_run(&run_id, None, Some(reason), "failed")
                .await
            {
                tracing::warn!("Failed to update run record on timeout: {e}");
            }

            // ADR-0059: do not copy this outcome into the interactive chat.
            // The human-gate below is the Telegram notify. The run row is the audit.
            if let Ok(Some(task)) = req.task_store.get_by_id(&req.task_id).await {
                let body = format!("Scheduled task timed out after {timeout_secs}s (cancelled).");
                if let Err(e) = rustfox::scheduler::history::write_schedule_segment(
                    &agent.memory,
                    &task,
                    &agent.config.bots,
                    &body,
                ) {
                    tracing::warn!(
                        "Failed to write schedule {} timeout segment: {e:#}",
                        req.task_id
                    );
                }
            }

            // ADR-0067: timeout auto-resumes from the checkpoint. No Retry gate.
            resume_scheduled_stop(
                &agent,
                &queue_for_runner,
                req,
                &run_id,
                &workspace,
                &progress_date,
                StopKind::Timeout,
                transcript,
                &format!("wall-clock timeout after {timeout_secs}s"),
                &rustfox::scheduler::human_gate::format_readable_duration(timeout_secs),
            )
            .await;
            // Always finish the TurnGate (caller does); surface Cancelled so
            // auto-continue / pending handoff behaves like a user /stop.
            return Some(rustfox::agent::RunStop::Cancelled);
        }
    };

    // Do not append the prompt or the result to the interactive conversation
    // (ADR-0059). Telegram notify below is unchanged. No approval gate: the
    // run already finished.
    if let Ok(Some(task)) = req.task_store.get_by_id(&req.task_id).await {
        let result_body = match &processed {
            Ok(outcome) => outcome.text.clone(),
            Err(err) => format!("Scheduled task failed: {err:#}"),
        };
        if let Err(e) = rustfox::scheduler::history::write_schedule_segment(
            &agent.memory,
            &task,
            &agent.config.bots,
            &result_body,
        ) {
            tracing::warn!(
                "Failed to write schedule {} conversation segment: {e:#}",
                req.task_id
            );
        }
    }

    let (response, stop) = match processed {
        Ok(outcome) => {
            let rustfox::agent::RunOutcome {
                text: r,
                stop,
                transcript,
                rewritten_by_guard,
                detached: _,
            } = outcome;
            let hit_iteration_cap = stop == rustfox::agent::RunStop::MaxIterations;
            if hit_iteration_cap {
                // #360: this run's grant (full cap, or the continue budget),
                // not the bare configured cap. A 1-turn timeout continue that
                // then stalls must not read as "hit cap (100)" again.
                let accounting = rustfox::scheduler::checkpoint::accounting_after_max_iterations(
                    agent.config.max_iterations(),
                    req.continue_from.as_ref(),
                );
                let reason = rustfox::scheduler::checkpoint::max_iterations_run_reason(
                    accounting.used,
                    accounting.remaining,
                    accounting.cap,
                );
                tracing::warn!(
                    "Scheduled task {} exhausted its iteration budget: {}",
                    req.task_id,
                    reason
                );
                if let Err(e) = req
                    .task_store
                    .update_run(&run_id, Some(&r), Some(&reason), "failed")
                    .await
                {
                    tracing::warn!("Failed to update run record: {}", e);
                }
                // ADR-0067: max-iterations auto-resumes with a full cap. No Retry gate.
                resume_scheduled_stop(
                    &agent,
                    &queue_for_runner,
                    req,
                    &run_id,
                    &workspace,
                    &progress_date,
                    StopKind::MaxIterations,
                    transcript,
                    &reason,
                    &rustfox::scheduler::checkpoint::format_iteration_stall_detail(
                        accounting.used,
                        accounting.remaining,
                        accounting.cap,
                    ),
                )
                .await;
                return Some(stop);
            }
            let verdict =
                judge_scheduled_run(&agent, req, &r, rewritten_by_guard, run_started_at).await;
            match verdict {
                rustfox::scheduler::completion::ScheduleCompletion::Failed { fail_reason } => {
                    tracing::warn!(
                        "Scheduled task {} result not verified: {fail_reason}",
                        req.task_id
                    );
                    let kind = if rewritten_by_guard.is_some() {
                        StopKind::GuardRewrite
                    } else {
                        StopKind::UnverifiedOther
                    };
                    let save_cp = settle_daily_progress(
                        &workspace,
                        &req.task_id,
                        &progress_date,
                        kind,
                        &fail_reason,
                    );
                    record_unverified_schedule_failure(
                        req,
                        &queue_for_runner,
                        &run_id,
                        &r,
                        &fail_reason,
                        if save_cp { transcript.as_ref() } else { None },
                        &agent.memory,
                    )
                    .await;
                    // Unverified stays a human gate. Drop the mid-run row so a
                    // later restore does not auto-continue an unverified stop.
                    let checkpoints = rustfox::scheduler::checkpoint::CheckpointStore::new(
                        queue_for_runner.connection(),
                    );
                    if let Err(e) = checkpoints.clear_mid_run(&req.task_id).await {
                        tracing::warn!(
                            "Failed to clear mid-run checkpoint for {}: {e:#}",
                            req.task_id
                        );
                    }
                    return Some(stop);
                }
                rustfox::scheduler::completion::ScheduleCompletion::Completed { warning } => {
                    if let Some(warning) = warning {
                        tracing::warn!(
                            "Scheduled task {} completed with a warning: {warning}",
                            req.task_id
                        );
                    }
                    persist_completed_schedule_run(req, &queue_for_runner, &run_id, &r).await;
                    let _ = settle_daily_progress(
                        &workspace,
                        &req.task_id,
                        &progress_date,
                        StopKind::Completed,
                        "",
                    );
                }
            }
            (r, Some(stop))
        }
        Err(e) => {
            tracing::error!("Scheduled task {} failed: {}", req.task_id, e);
            // Hard Err, failed-twice, and transient 429/5xx are not auto-resume.
            let checkpoints =
                rustfox::scheduler::checkpoint::CheckpointStore::new(queue_for_runner.connection());
            if let Err(ce) = checkpoints.clear_task(&req.task_id).await {
                tracing::warn!(
                    "Failed to clear checkpoints after hard failure of {}: {ce:#}",
                    req.task_id
                );
            }
            let err_str = format!("{:#}", e);
            if let Err(e) = req
                .task_store
                .update_run(&run_id, None, Some(&err_str), "failed")
                .await
            {
                tracing::warn!("Failed to update failed scheduled task run record: {}", e);
            }
            if !req.is_recurring {
                let _ = req.task_store.set_status(&req.task_id, "failed").await;
            }
            let chat_id_opt: Option<i64> = req.incoming.chat_id.parse().ok();
            match &req.rerun_id {
                Some(rid) => {
                    if let Err(e) = queue_for_runner.mark_awaiting_user(rid, &err_str).await {
                        tracing::warn!("Failed to mark rerun {rid} awaiting_user: {e:#}");
                    }
                    if let Some(cv) = chat_id_opt {
                        let label = gate_task_label(&req.task_store, &req.task_id).await;
                        let ask = rustfox::scheduler::human_gate::format_human_gate_message(
                            rustfox::scheduler::human_gate::HumanGateKind::FailedTwice,
                            &err_str,
                            &label,
                        );
                        let _ = send_human_gate_reply(
                            &req.owning_telegram_bot,
                            teloxide::types::ChatId(cv),
                            &ask,
                            rid,
                        )
                        .await;
                    }
                    let _ = settle_daily_progress(
                        &workspace,
                        &req.task_id,
                        &progress_date,
                        StopKind::ExplicitFailure,
                        &err_str,
                    );
                    return None;
                }
                None if rustfox::provider::is_transient_llm_error(&e) => {
                    match queue_for_runner
                        .enqueue(&req.task_id, &run_id, &err_str)
                        .await
                    {
                        Ok(qid) => {
                            tracing::info!(
                                "Transient failure on task {} → re-fire queued ({qid}), checking hourly",
                                req.task_id
                            );
                            if let Some(cv) = chat_id_opt {
                                let note = format!(
                                    "**Scheduled task hiccup:** transient provider failure (429/5xx), auto re-fire queued — I'll retry within the hour and only nag you if it fails again.\n\n(queue id: `{qid}`)"
                                );
                                let _ = send_schedule_reply(
                                    &req.owning_telegram_bot,
                                    teloxide::types::ChatId(cv),
                                    &note,
                                    rustfox::platform::telegram::MessageFormat::Auto,
                                    &agent.memory,
                                )
                                .await;
                            }
                            let _ = settle_daily_progress(
                                &workspace,
                                &req.task_id,
                                &progress_date,
                                StopKind::TransientFailure,
                                &err_str,
                            );
                            return None;
                        }
                        Err(qe) => {
                            tracing::warn!("Failed to enqueue rerun for {}: {qe:#}", req.task_id);
                        }
                    }
                }
                None => {}
            }
            let _ = settle_daily_progress(
                &workspace,
                &req.task_id,
                &progress_date,
                StopKind::ExplicitFailure,
                &err_str,
            );
            let chat_id_val: i64 = match req.incoming.chat_id.parse() {
                Ok(v) => v,
                Err(_) => {
                    tracing::error!(
                        "Unparseable chat_id '{}' for task {}",
                        req.incoming.chat_id,
                        req.task_id
                    );
                    return None;
                }
            };
            let chat = teloxide::types::ChatId(chat_id_val);
            let error_msg = format!("**Scheduled task failed:** {}", e);
            let _ = send_schedule_reply(
                &req.owning_telegram_bot,
                chat,
                &error_msg,
                rustfox::platform::telegram::MessageFormat::Auto,
                &agent.memory,
            )
            .await;
            return None;
        }
    };

    let chat_id_val: i64 = match req.incoming.chat_id.parse() {
        Ok(v) => v,
        Err(_) => {
            tracing::error!(
                "Unparseable chat_id '{}' for task {}",
                req.incoming.chat_id,
                req.task_id
            );
            return stop;
        }
    };
    let chat = teloxide::types::ChatId(chat_id_val);
    if let Err(e) = send_schedule_reply(
        &req.owning_telegram_bot,
        chat,
        &response,
        rustfox::platform::telegram::MessageFormat::Auto,
        &agent.memory,
    )
    .await
    {
        tracing::error!("Failed to send scheduled response: {}", e);
        if let Some(hint) = rustfox::platform::telegram::not_started_hint(
            req.owning_telegram_bot.as_deref(),
            &req.incoming.bot_id,
            &e.to_string(),
        )
        .await
        {
            tracing::warn!("Task {}: {hint}", req.task_id);
            if let Err(e) = req
                .task_store
                .update_run(&run_id, Some(&response), Some(&hint), "failed")
                .await
            {
                tracing::warn!("Failed to mark run {run_id} undelivered: {e:#}");
            }
        }
    }
    stop
}

/// After a scheduled turn, start pending user inputs so they are not stranded
/// (ADR-0020 Decision 8 / Decision 5). Reuses the Telegram spawn loop from 1a.
fn handoff_pending_user_after_schedule(
    agent: &Arc<Agent>,
    req: &rustfox::agent::ScheduledJobRequest,
    inputs: Vec<rustfox::turn_gate::QueuedInput>,
    hold_gen: u64,
) {
    let key = rustfox::agent::session_key(&req.incoming.bot_id, &req.incoming.user_id);
    let hold =
        rustfox::turn_gate::InteractiveHold::new(Arc::clone(&agent.turn_gate), key, hold_gen);
    let Some(bot) = req.owning_telegram_bot.clone() else {
        tracing::warn!(
            bot_id = %req.incoming.bot_id,
            user_id = %req.incoming.user_id,
            n = inputs.len(),
            "scheduled finish→User with no owning Telegram bot; spawning bare agent turns"
        );
        spawn_bare_user_turns(
            Arc::clone(agent),
            req.incoming.bot_id.clone(),
            req.incoming.user_id.clone(),
            inputs,
            hold,
        );
        return;
    };
    let Ok(uid) = req.incoming.user_id.parse::<u64>() else {
        tracing::warn!(
            user_id = %req.incoming.user_id,
            "scheduled finish→User: unparseable user_id; spawning bare agent turns"
        );
        spawn_bare_user_turns(
            Arc::clone(agent),
            req.incoming.bot_id.clone(),
            req.incoming.user_id.clone(),
            inputs,
            hold,
        );
        return;
    };
    let chat_id = inputs
        .first()
        .and_then(|i| i.chat_id.parse::<i64>().ok())
        .or_else(|| req.incoming.chat_id.parse::<i64>().ok());
    let Some(cv) = chat_id else {
        tracing::warn!(
            chat_id = %req.incoming.chat_id,
            "scheduled finish→User: unparseable chat_id; spawning bare agent turns"
        );
        spawn_bare_user_turns(
            Arc::clone(agent),
            req.incoming.bot_id.clone(),
            req.incoming.user_id.clone(),
            inputs,
            hold,
        );
        return;
    };
    rustfox::platform::telegram::spawn_telegram_turn_loop(
        (*bot).clone(),
        Arc::clone(agent),
        req.incoming.bot_id.clone(),
        uid,
        teloxide::types::ChatId(cv),
        rustfox::platform::telegram::MessageFormat::Auto,
        inputs,
        hold,
    );
}

/// Minimal finish→User path when Telegram UI is unavailable: process pending
/// inputs through the agent and keep calling `finish_user` until Idle/Scheduled.
fn spawn_bare_user_turns(
    agent: Arc<Agent>,
    bot_id: String,
    user_id: String,
    inputs: Vec<rustfox::turn_gate::QueuedInput>,
    hold: rustfox::turn_gate::InteractiveHold,
) {
    tokio::spawn(async move {
        let key = rustfox::agent::session_key(&bot_id, &user_id);
        let mut batch = inputs;
        loop {
            let mut iter = batch.into_iter();
            let Some(first) = iter.next() else {
                break;
            };
            let rest: Vec<_> = iter.collect();
            agent.turn_gate.restore_pending(&key, rest).await;

            let incoming = rustfox::platform::IncomingMessage {
                platform: "telegram".into(),
                bot_id: bot_id.clone(),
                user_id: user_id.clone(),
                chat_id: first.chat_id.clone(),
                user_name: first.user_name.clone(),
                text: first.text.clone(),
                attachments: first.attachments.clone(),
                schedule_id: None,
                device_id: first.device_id.clone(),
                device_room: first.device_room.clone(),
                device_fw: first.device_fw.clone(),
                voice_origin: first.voice_origin,
                voice_spoken_lang: first.voice_spoken_lang.clone(),
                event_fired: false,
                background_task_id: None,
            };
            let stop = match agent
                .process_message_outcome(&incoming, None, None, ToolUiMode::Minimal, None, None)
                .await
            {
                Ok(outcome) => Some(outcome.stop),
                Err(e) => {
                    tracing::error!(error = %e, %key, "bare user turn after schedule failed");
                    None
                }
            };
            first.cleanup().await;

            match hold.finish(stop).await {
                rustfox::turn_gate::Next::User { inputs, .. } => batch = inputs,
                rustfox::turn_gate::Next::StepLimit { n } => {
                    tracing::warn!(%key, n, "bare user turn hit step-limit; queue kept idle");
                    break;
                }
                rustfox::turn_gate::Next::Idle | rustfox::turn_gate::Next::Scheduled => break,
            }
        }
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    // ADR-0046 / #289: --version / -V print and exit before any
    // bot / scheduler / instance lock (safe probe; never starts a stray).
    if std::env::args()
        .skip(1)
        .any(|a| rustfox::instance_lock::is_version_flag(&a))
    {
        rustfox::instance_lock::print_version();
        return Ok(());
    }

    // Resolve home early so the tracing file sink matches config home
    // (RUSTFOX_HOME / [general].home / ~/.rustfox) before Config::load.
    let log_home = {
        let cfg_path = rustfox::home::resolve_config_path(
            std::env::var("RUSTFOX_CONFIG_PATH").ok().as_deref(),
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            dirs::home_dir().as_deref(),
        );
        if let Ok(content) = std::fs::read_to_string(&cfg_path) {
            rustfox::home::home_for_config_text(&content).ok()
        } else {
            None
        }
        .unwrap_or_else(|| {
            rustfox::home::resolve_home(
                std::env::var("RUSTFOX_HOME").ok().as_deref(),
                None,
                dirs::home_dir().as_deref(),
            )
            .unwrap_or_else(|_| PathBuf::from(".rustfox"))
        })
    };

    // Initialize logging: stdout + `{home}/logs/rustfox.log` (ADR-0031).
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,rustfox=debug".into());
    let stdout_layer = tracing_subscriber::fmt::layer();
    match rustfox::log_file::RotatingFileWriter::open(
        &log_home,
        rustfox::log_file::LOG_ROTATE_MAX_BYTES,
    ) {
        Ok(file_writer) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(file_writer);
            tracing_subscriber::registry()
                .with(env_filter)
                .with(stdout_layer)
                .with(file_layer)
                .init();
        }
        Err(e) => {
            tracing_subscriber::registry()
                .with(env_filter)
                .with(stdout_layer)
                .init();
            warn!(
                "log file sink unavailable ({}): {e}; continuing with stdout only",
                rustfox::log_file::log_file_path(&log_home).display()
            );
        }
    }

    // Check for --setup / service verbs / --service before normal bot start
    if let Some(cmd) = setup::parse_args() {
        match cmd {
            setup::Command::Version => {
                rustfox::instance_lock::print_version();
                return Ok(());
            }
            setup::Command::Setup { cli } => {
                let cfg_path = rustfox::home::resolve_config_path(
                    std::env::var("RUSTFOX_CONFIG_PATH").ok().as_deref(),
                    &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                    dirs::home_dir().as_deref(),
                );
                let config_dir = cfg_path
                    .parent()
                    .map(|d| d.to_path_buf())
                    .unwrap_or_else(|| {
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                    });
                return setup::wizard::run(&config_dir, cli).await;
            }
            setup::Command::Service { action } => {
                setup::service::handle(action)?;
                return Ok(());
            }
            setup::Command::Run => {
                // Explicit foreground alias — same path as bare `rustfox`.
            }
        }
    }

    // If we reach here, it's a normal bot start — resolve config path
    let config_path = rustfox::home::resolve_config_path(
        std::env::var("RUSTFOX_CONFIG_PATH").ok().as_deref(),
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        dirs::home_dir().as_deref(),
    );

    info!("Loading configuration from: {}", config_path.display());
    let mut config = Config::load(&config_path)
        .with_context(|| format!("Failed to load config from {}", config_path.display()))?;

    // ADR-0046 / #289: exclusive flock on fox-home for normal bot start only.
    // Held until process exit (RAII). Service verbs / --setup return above.
    let fox_home = config.resolved_home().cloned().unwrap_or_else(|| {
        dirs::home_dir()
            .map(|h| h.join(".rustfox"))
            .unwrap_or_else(|| PathBuf::from(".rustfox"))
    });
    let _instance_lock = rustfox::instance_lock::try_acquire(&fox_home)?;

    // Slice 3: host secret bridge (store + pending) shared by MCP / tools / portal.
    let (secret_bridge, secret_backend) = {
        let home = config.resolved_home().cloned().unwrap_or_else(|| {
            dirs::home_dir()
                .map(|h| h.join(".rustfox"))
                .unwrap_or_else(|| std::path::PathBuf::from(".rustfox"))
        });
        // Issue #156: older wizards sealed beside config.toml, not in home.
        let config_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        match rustfox::secret_store::import_config_dir_vault(config_dir, &home) {
            Ok((n, conflicts)) => {
                if n > 0 {
                    info!("  Copied {n} secret(s) from the vault beside config.toml");
                }
                for name in conflicts {
                    warn!(
                        "  Secret `{name}` differs between vaults: using the home vault value, \
                         ignoring the vault beside config.toml"
                    );
                }
            }
            Err(e) => warn!("  Old vault beside config.toml not imported: {e:#}"),
        }
        match rustfox::secret_store::open(&home) {
            Ok((store, backend)) => {
                info!("  Secret store: {:?}", backend);
                let pending =
                    std::sync::Arc::new(rustfox::secret_store::PendingSecretRegistry::default());
                let bridge = std::sync::Arc::new(rustfox::secret_store::SecretBridge::new(
                    std::sync::Arc::from(store),
                    pending,
                ));
                let portal_base = format!("http://127.0.0.1:{}/", config.portal.port);
                bridge.set_portal_base(portal_base);
                (bridge, Some(backend))
            }
            Err(e) => {
                warn!("  Secret store unavailable ({e}); using in-memory FakeSecretStore");
                let bridge = std::sync::Arc::new(rustfox::secret_store::SecretBridge::new(
                    std::sync::Arc::new(rustfox::secret_store::FakeSecretStore::new()),
                    std::sync::Arc::new(rustfox::secret_store::PendingSecretRegistry::default()),
                ));
                (bridge, None)
            }
        }
    };
    // P0: one-time migrate plaintext [[bots]].bot_token → SecretStore + scrub config.
    // Only when a durable backend is available — never scrub into an in-memory Fake.
    if secret_backend.is_some() {
        match rustfox::secret_store::migrate_plaintext_bot_tokens(
            &config_path,
            secret_bridge.store().as_ref(),
        ) {
            Ok(n) if n > 0 => {
                info!("  Migrated {n} plaintext credential(s) into SecretStore (config scrubbed)");
                config =
                    Config::load(&config_path).context("reload config after bot-token migrate")?;
            }
            Ok(_) => {}
            Err(e) => {
                warn!("  Bot-token SecretStore migrate skipped: {e:#}");
            }
        }
    } else {
        warn!("  Bot-token migrate skipped (no durable SecretStore backend)");
    }

    // ADR-0041: seal plaintext MCP auth_token / credential headers → secret:NAME.
    if secret_backend.is_some() {
        match rustfox::mcp_presets::migrate_plaintext_mcp_credentials(
            &config_path,
            secret_bridge.store().as_ref(),
        ) {
            Ok(n) if n > 0 => {
                info!(
                    "  Migrated {n} plaintext MCP credential(s) into SecretStore (config scrubbed)"
                );
                config = Config::load(&config_path)
                    .context("reload config after MCP credential migrate")?;
            }
            Ok(_) => {}
            Err(e) => {
                warn!("  MCP credential SecretStore migrate skipped: {e:#}");
            }
        }
    }

    // ADR 0016: resolve `secret:openrouter.api_key` before providers are built.
    // Also pulls a Portal-saved key when [fallback] names openrouter and the
    // legacy table is empty (#438).
    rustfox::secret_store::resolve_openrouter_api_key(&mut config, &secret_bridge)?;
    // Resolve `secret:` on every [[provider]] api_key (openrouter, opencode, xai, …)
    // so a literal `secret:` is never sent as Bearer (#438).
    rustfox::secret_store::resolve_provider_api_keys(&mut config, &secret_bridge)?;

    // Build provider registry from config
    let (provider_sections, default_provider, fallback_chain) = config
        .build_providers()
        .context("Failed to resolve providers / default_provider")?;
    let registry = Arc::new(
        provider::build_registry(
            &provider_sections,
            &default_provider,
            config.parse_retry_limit(),
            config.rate_limit_retry_limit(),
        )
        .context("Failed to build LLM provider registry")?,
    );
    info!(
        "  Providers: {} (default: {}, fallback: {} model(s))",
        registry.provider_count(),
        registry.default_provider_name(),
        fallback_chain.len()
    );
    // #438: a chain entry whose provider is not registered fails boot by name.
    // Call time uses the same check (no silent skip).
    let missing = rustfox::llm::unregistered_fallback_backups(registry.as_ref(), &fallback_chain);
    if !missing.is_empty() {
        anyhow::bail!(
            "[fallback] backup(s) not registered: {} — not skipped",
            missing.join(", ")
        );
    }

    // Spawn background task to warm context_window_cache for all providers
    {
        let registry_clone = Arc::clone(&registry);
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            for name in registry_clone.provider_names() {
                if let Some(provider) = registry_clone.get_provider(&name) {
                    let model = provider.default_model();
                    if let Some(ctx) = provider.fetch_context_window(&client, model).await {
                        let mut cache = provider.config().context_window_cache.write().await;
                        *cache = Some(ctx);
                        tracing::info!(
                            "Context window cache: {} / {} = {} tokens",
                            name,
                            model,
                            ctx
                        );
                    }
                }
            }
        });
    }

    info!("Configuration loaded successfully");
    let default_provider_obj = registry
        .get_provider(registry.default_provider_name())
        .expect("default provider must exist");
    info!(
        "  Model: {}/{}",
        registry.default_provider_name(),
        default_provider_obj.default_model()
    );
    info!("  Sandbox: {}", config.sandbox.allowed_directory.display());
    if let Some(home) = &config.resolved_home {
        info!("  Home: {}", home.display());
    }
    info!("  Bots: {}", config.bots.len());
    for b in &config.bots {
        info!("    bot id={} allowed_users={:?}", b.id, b.allowed_user_ids);
    }
    info!("  MCP servers: {}", config.mcp_servers.len());
    let langsmith = std::sync::Arc::new(rustfox::langsmith::LangSmithClient::new(
        config.langsmith.as_ref(),
    ));
    if langsmith.is_enabled() {
        info!(
            "  LangSmith: enabled (project: {})",
            config.langsmith.as_ref().unwrap().project
        );
    } else {
        info!("  LangSmith: disabled (no [langsmith] config)");
    }

    // Build embedding config if configured
    let embedding_config =
        config
            .embedding
            .as_ref()
            .map(|cfg| rustfox::memory::embeddings::EmbeddingConfig {
                api_key: cfg.api_key.clone(),
                base_url: cfg.base_url.clone(),
                model: cfg.model.clone(),
                dimensions: cfg.dimensions,
            });

    // Initialize memory store (SQLite + vector embeddings)
    let memory = MemoryStore::open(
        &config.memory.database_path,
        embedding_config,
        config.memory.clone(),
    )
    .context("Failed to initialize memory store")?;
    info!("  Database: {}", config.memory.database_path.display());

    // Refresh any expiring OAuth tokens before connecting to MCP servers
    let http_client = reqwest::Client::new();
    let mut mcp_server_configs = config.mcp_servers.clone();
    let refreshed =
        rustfox::mcp::refresh_expiring_tokens(&mut mcp_server_configs, &config_path, &http_client)
            .await;
    if refreshed > 0 {
        info!("  Refreshed {refreshed} expiring MCP OAuth token(s) at startup");
    }

    // MCP manager ready; connect_all runs after Telegram notify callback is wired
    // so missing `secret:NAME` env refs can notify allowlisted users (Slice 3).
    let mcp_manager = McpManager::new().with_secret_bridge(std::sync::Arc::clone(&secret_bridge));

    // Seed bundled skills/agents from embedded data into the home directory.
    if let Err(e) = rustfox::skills::embed::seed_skills(&config.skills.directory).await {
        warn!("Skill seeding failed: {e}");
    }
    if let Err(e) = rustfox::skills::embed::seed_agents(&config.agents.directory).await {
        warn!("Agent seeding failed: {e}");
    }
    // Write a home-side lock recording content hashes for future diff/audit.
    if let Some(home) = &config.resolved_home {
        let _ =
            rustfox::skills::seed::write_lock("skills-lock.json", &config.skills.directory, home);
        let _ =
            rustfox::skills::seed::write_lock("agents-lock.json", &config.agents.directory, home);
    }

    // Load skills from the instance directory.
    let skills =
        load_skills_from_dir(&config.skills.directory, config.skills.directory.clone()).await?;
    info!("  Skills: {}", skills.len());

    // Load agents from the instance directory.
    let agents =
        load_skills_from_dir(&config.agents.directory, config.agents.directory.clone()).await?;
    info!("  Agents: {}", agents.len());

    // Create ScheduledTaskStore sharing the existing SQLite connection
    let task_store = rustfox::scheduler::reminders::ScheduledTaskStore::new(memory.connection());
    match task_store.adopt_default_schedules(&config.bots).await {
        Ok(n) if n > 0 => warn!(
            "  Moved {n} scheduled task(s) from bot 'default' to '{}' (no [[bots]] id 'default')",
            Config::shim_bot(&config.bots).id.trim()
        ),
        Ok(_) => {}
        Err(e) => warn!("  Default schedule move failed: {e:#}"),
    }
    match task_store.adopt_web_schedules(&config.bots).await {
        Ok(n) if n > 0 => warn!(
            "  Moved {n} portal-chat scheduled task(s) to the owner DM on bot '{}' (#163)",
            Config::shim_bot(&config.bots).id.trim()
        ),
        Ok(_) => {}
        Err(e) => warn!("  Portal-chat schedule move failed: {e:#}"),
    }

    // Dead-letter re-run queue (ADR-0013) shares the same connection.
    let rerun_queue = rustfox::scheduler::reruns::RerunQueue::new(memory.connection());
    match rerun_queue.reset_inflight_on_boot().await {
        Ok(n) if n > 0 => info!("  Rerun queue: reset {n} in-flight row(s) after restart"),
        Ok(_) => {}
        Err(e) => warn!("  Rerun queue boot reset failed: {e:#}"),
    }

    // ADR-0024: reconcile zombie `running` rows left by crash/kill.
    match task_store
        .fail_all_running(rustfox::scheduler::reminders::INTERRUPTED_BY_RESTART)
        .await
    {
        Ok(n) if n > 0 => info!(
            "  Scheduled runs: marked {n} leftover running row(s) failed (interrupted by restart)"
        ),
        Ok(_) => {}
        Err(e) => warn!("  Scheduled-run startup reconcile failed: {e:#}"),
    }

    // Create scheduler as Arc so Agent can hold it and closures can reference it
    let scheduler = Arc::new(Scheduler::new().await?);

    // One teloxide::Bot per [[bots]] entry. Schedule runs and approval replies
    // use the bot id stored on the row, never a different bot's token.
    // Conversation history and cancel keys stay isolated per bot_id (§7.3).
    let telegram_api_base =
        rustfox::config::telegram_api_base_url(config.telegram.api_base_url.as_deref());
    let telegram_api_url =
        reqwest::Url::parse(&format!("{telegram_api_base}/")).unwrap_or_else(|_| {
            reqwest::Url::parse(&format!(
                "{}/",
                rustfox::utils::rich_sender::DEFAULT_API_BASE
            ))
            .expect("default Telegram API base is valid")
        });
    if config.telegram.api_base_url.is_some() {
        info!("  Telegram Bot API base: {telegram_api_base} (from [telegram].api_base_url)");
    }

    let store_for_bots = secret_bridge.store();
    let bot_runtimes: Vec<(String, Arc<teloxide::Bot>, Vec<u64>)> = config
        .bots
        .iter()
        .map(|b| {
            let token =
                rustfox::secret_store::resolve_bot_token(store_for_bots.as_ref(), &b.bot_token)
                    .with_context(|| format!("resolve bot token for bots[].id={}", b.id))?;
            // Seed redaction set so accidental echo in tool output is scrubbed.
            if let Some(name) = rustfox::secret_store::parse_secret_ref(&b.bot_token) {
                let _ = secret_bridge.get(name);
            }
            let bot = teloxide::Bot::new(&token).set_api_url(telegram_api_url.clone());
            Ok::<_, anyhow::Error>((b.id.clone(), Arc::new(bot), b.allowed_user_ids.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    let shim = Config::shim_bot(&config.bots);
    let bot = bot_runtimes
        .iter()
        .find(|(id, _, _)| id == &shim.id)
        .map(|(_, b, _)| Arc::clone(b))
        .expect("shim bot must exist in bot_runtimes");
    let telegram_bots = Arc::new(std::sync::RwLock::new(
        bot_runtimes
            .iter()
            .map(|(id, b, _)| (id.clone(), Arc::clone(b)))
            .collect::<std::collections::HashMap<_, _>>(),
    ));

    // Slice 3: missing-secret Telegram notify to allowlisted users (shim bot).
    {
        let notify_bot = (*bot).clone();
        let allow = shim.allowed_user_ids.clone();
        secret_bridge.set_notify(std::sync::Arc::new(move |name, claim_url| {
            let bot = notify_bot.clone();
            let allow = allow.clone();
            let name = name.to_string();
            let claim_url = claim_url.to_string();
            tokio::spawn(async move {
                rustfox::platform::telegram::notify_secret_request(&bot, &allow, &name, &claim_url)
                    .await;
            });
        }));
    }

    // Initialize MCP connections (after notify is live for missing-secret UX).
    mcp_manager.connect_all(&mcp_server_configs).await;

    // Channel for dispatching scheduled job work from fire closures to background runner
    let (job_tx, mut job_rx) =
        tokio::sync::mpsc::unbounded_channel::<rustfox::agent::ScheduledJobRequest>();

    let cancel_registry = std::sync::Arc::new(rustfox::cancel_registry::CancelRegistry::new());
    let sender: Arc<dyn rustfox::platform::sender::PlatformSender> = Arc::new(
        rustfox::platform::telegram::TelegramAdapter::new((*bot).clone())
            .with_outbound(memory.clone()),
    );
    let skills_rw = Arc::new(tokio::sync::RwLock::new(skills.clone()));
    let agents_rw = Arc::new(tokio::sync::RwLock::new(agents.clone()));
    let restart_pending = Arc::new(AtomicBool::new(false));
    let soul_updated = Arc::new(AtomicBool::new(false));

    let mut tool_registry = rustfox::tool_registry::ToolRegistry::new();
    let (bg_tools, bg_slot) = rustfox::background_tools::BackgroundTools::pair();
    tool_registry.register(Box::new(bg_tools));
    tool_registry.register(Box::new(rustfox::builtin_tools::BuiltinTools::new(
        config.skills.directory.clone(),
        skills_rw.clone(),
        restart_pending.clone(),
        soul_updated.clone(),
    )));
    tool_registry.register(Box::new(rustfox::memory_tools::MemoryTools::new(
        memory.clone(),
    )));
    // Late-bound seam so the scheduling tools can arm/disarm through the
    // Agent's `arm_task`/`disarm_task` (persisting the live job id — issue
    // #109). The Agent is constructed below, so the holder is filled then.
    let scheduling_ops = Arc::new(rustfox::scheduler::schedule::OnceScheduling::new());
    tool_registry.register(Box::new(
        rustfox::scheduling_tools::SchedulingTools::new(
            task_store.clone(),
            Arc::clone(&scheduler),
            scheduling_ops.clone() as Arc<dyn rustfox::scheduler::schedule::SchedulingOps>,
            job_tx.clone(),
            Arc::clone(&bot),
            Arc::clone(&telegram_bots),
            rerun_queue.clone(),
        )
        .with_default_tz(
            rustfox::scheduler::timezone::resolve_schedule_timezone(
                config.schedule_timezone_config(),
            )
            .expect("schedule timezone")
            .tz,
        )
        .with_telegram_owner(
            rustfox::platform::normalize_bot_id(&shim.id).to_string(),
            shim.allowed_user_ids
                .first()
                .map(u64::to_string)
                .unwrap_or_default(),
        ),
    ));
    tool_registry.register(Box::new(rustfox::skill_tools::SkillTools::new(
        config.skills.directory.clone(),
        config.agents.directory.clone(),
        skills_rw.clone(),
        agents_rw.clone(),
    )));
    let sandbox_mode_handle = std::sync::Arc::new(std::sync::RwLock::new(config.sandbox.mode));
    tool_registry.register(Box::new(
        rustfox::command_tool::CommandTool::new(
            config.sandbox.allowed_directory.clone(),
            cancel_registry.clone(),
        )
        .with_mode_handle(std::sync::Arc::clone(&sandbox_mode_handle))
        .with_secrets(
            std::sync::Arc::clone(&secret_bridge),
            config.sandbox.secret_env.clone(),
        ),
    ));
    let switchbot_tools = rustfox::switchbot::SwitchBotTools::from_config(
        config.switchbot.clone(),
        secret_bridge.store(),
    );
    tool_registry.register(Box::new(switchbot_tools.clone()));

    // Arc::new_cyclic so Agent can store Weak<Self> for job closure captures (breaks Arc cycle)
    let agent = Arc::new_cyclic(|weak| {
        Agent::new(
            config.clone(),
            registry.clone(),
            mcp_manager,
            memory.clone(),
            skills,
            agents,
            task_store.clone(),
            Arc::clone(&scheduler),
            weak.clone(),
            job_tx.clone(),
            Arc::clone(&langsmith),
            config_path.clone(),
            cancel_registry.clone(),
            tool_registry,
            sender.clone(),
            Arc::clone(&bot),
            Arc::clone(&telegram_bots),
            restart_pending.clone(),
            soul_updated.clone(),
        )
    });

    // The agent now exists: give the scheduling tools the real arm/disarm ops.
    scheduling_ops.set(Arc::new(
        rustfox::scheduler::schedule::AgentOpsScheduling::new(Arc::clone(&agent)),
    ));
    let _ = bg_slot.set(Arc::downgrade(&agent));

    // Spawn background runner: receives ScheduledJobRequest, calls process_message, persists result, sends reply
    // ADR-0020 / ADR-0052: claim the scheduled lane before the agent run and
    // release it after. The job waits to *start* until the interactive lane is
    // idle. Once running, inbound chat starts that lane in parallel and is
    // not a steer into this loop (#338).
    let agent_for_runner = Arc::clone(&agent);
    let queue_for_runner = rerun_queue.clone();
    let lane_wait_secs = config.scheduler_lane_wait_timeout_secs();
    tokio::spawn(async move {
        while let Some(req) = job_rx.recv().await {
            let agent = Arc::clone(&agent_for_runner);
            let key = rustfox::agent::session_key(&req.incoming.bot_id, &req.incoming.user_id);
            // #450: the wait is capped. Timing out does not take the lane and
            // does not call finish_scheduled. The loop keeps draining.
            let acquired = match agent
                .turn_gate
                .begin_scheduled_bounded(
                    &key,
                    rustfox::turn_gate::ScheduledLaneWait {
                        timeout: std::time::Duration::from_secs(lane_wait_secs),
                        task_id: &req.task_id,
                        log_every: rustfox::turn_gate::LANE_WAIT_LOG_EVERY,
                    },
                )
                .await
            {
                rustfox::turn_gate::LaneWaitOutcome::Acquired => {
                    rustfox::scheduler::reminders::log_started_scheduled_task(&req.task_id);
                    let _stop =
                        run_one_scheduled_job(Arc::clone(&agent), queue_for_runner.clone(), &req)
                            .await;
                    true
                }
                rustfox::turn_gate::LaneWaitOutcome::TimedOut { waited_secs } => {
                    if let Err(e) = rustfox::scheduler::reminders::record_skipped_lane_busy(
                        &req.task_store,
                        &req.task_id,
                        waited_secs,
                        req.existing_run_id.as_deref(),
                    )
                    .await
                    {
                        tracing::warn!("Failed to persist scheduled task run record: {}", e);
                    }
                    false
                }
            };

            // #335: the run row is finalized inside `run_one_scheduled_job`
            // (`update_run` on every terminal path). Advance `next_run_at`
            // only after that, from this task's cron + timezone. `scheduled_for`
            // is the armed tick so a timer that woke early does not store the
            // fire that just happened. A re-run has no tick and uses `now`.
            // A lane-wait skip consumed this tick too, so the column still advances.
            if req.is_recurring {
                let cursor = req.scheduled_for.unwrap_or_else(chrono::Utc::now);
                if let Err(e) = req
                    .task_store
                    .advance_next_run_after_fire(&req.task_id, cursor)
                    .await
                {
                    tracing::warn!(
                        "Failed to advance next_run_at for {} after fire: {e:#}",
                        req.task_id
                    );
                }
            }

            if !acquired {
                continue;
            }

            match agent.turn_gate.finish_scheduled(&key).await {
                rustfox::turn_gate::Next::User { inputs, gen, .. } => {
                    handoff_pending_user_after_schedule(&agent, &req, inputs, gen);
                }
                rustfox::turn_gate::Next::StepLimit { n } => {
                    if let (Some(bot), Ok(cv)) = (
                        req.owning_telegram_bot.as_ref(),
                        req.incoming.chat_id.parse::<i64>(),
                    ) {
                        let _ = rustfox::platform::telegram::send_markdown_message(
                            bot,
                            teloxide::types::ChatId(cv),
                            &rustfox::turn_gate::step_limit_text(n),
                            rustfox::platform::telegram::MessageFormat::Auto,
                            &agent.memory,
                        )
                        .await;
                    } else {
                        tracing::warn!(
                            %key,
                            n,
                            "step-limit after schedule with no Telegram bot to notify; queue kept"
                        );
                    }
                }
                rustfox::turn_gate::Next::Idle | rustfox::turn_gate::Next::Scheduled => {}
            }
        }
    });

    // #450: warn when scheduled jobs are queued and no llm_call has started
    // for longer than the lane-wait cap. Log only — do not message the user.
    {
        let gate = Arc::clone(&agent.turn_gate);
        let cap_secs = lane_wait_secs;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(rustfox::turn_gate::LANE_WATCHDOG_POLL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut warned = false;
            loop {
                interval.tick().await;
                let waiting = gate.has_waiting_scheduled().await;
                let silent_secs = rustfox::llm::llm_call_silent_secs();
                let due =
                    rustfox::turn_gate::scheduled_lane_watchdog_due(waiting, silent_secs, cap_secs);
                if due && !warned {
                    rustfox::turn_gate::warn_scheduled_lane_watchdog(silent_secs, cap_secs);
                    warned = true;
                } else if !due {
                    warned = false;
                }
            }
        });
    }

    // ADR-0069: in-flight background jobs do not resume. Queued rows stay
    // queued until this process admits a new one or the user cancels them.
    if let Err(err) = agent.notify_interrupted_background().await {
        tracing::warn!(error = %err, "background restart reconcile failed");
    }

    // ADR-0067: boot resume is this startup call, not the hourly watchdog's
    // skipped first tick and not the builtin `heartbeat` liveness cron.
    restore_incomplete_scheduled(&agent, true).await;
    {
        let agent_for_restore = Arc::clone(&agent);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                rustfox::scheduler::auto_resume::RESTORE_TICK_SECS,
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await; // startup path already ran
            loop {
                interval.tick().await;
                restore_incomplete_scheduled(&agent_for_restore, false).await;
            }
        });
    }

    // Spawn dead-letter watchdog (ADR-0013): hourly sweep of pending_reruns.
    // System-level interval job — deliberately NOT a user scheduled_task row
    // (can't be edited/deleted by accident, doesn't pollute the task list).
    {
        let queue = rerun_queue.clone();
        let store = task_store.clone();
        let tx = job_tx.clone();
        let bots_for_watch = Arc::clone(&telegram_bots);
        let stale_timeout_secs = config.scheduler_run_timeout_secs();
        let memory_for_watch = memory.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(3600));
            interval.tick().await; // skip first immediate tick
            loop {
                interval.tick().await;
                // 1. Due re-fires.
                let due = match queue.due().await {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::warn!("Rerun watchdog due-scan failed: {e:#}");
                        Vec::new()
                    }
                };
                for row in due {
                    // ADR-0013 / ADR-0040: shared claim+dispatch (also used by
                    // human Retry sync kick). Clone bots so RwLockReadGuard is
                    // not held across await.
                    let bots = {
                        let guard = bots_for_watch.read().unwrap_or_else(|err| err.into_inner());
                        guard.clone()
                    };
                    if let Err(e) = rustfox::agent::Agent::claim_and_dispatch_rerun(
                        &queue, &store, &tx, &bots, &row,
                    )
                    .await
                    {
                        tracing::warn!("Rerun watchdog dispatch failed for {}: {e:#}", row.id);
                    }
                }
                // 2. Age out unanswered awaiting_user rows (one-line DM each).
                match queue.expire_awaiting().await {
                    Ok(ids) => {
                        for id in ids {
                            tracing::info!("Rerun {id} expired unanswered → abandoned");
                            let delivery = match queue.get(&id).await {
                                Ok(Some(row)) => match store.get_by_id(&row.task_id).await {
                                    Ok(Some(task)) => {
                                        let guard = bots_for_watch
                                            .read()
                                            .unwrap_or_else(|err| err.into_inner());
                                        let owner = rustfox::scheduler::reminders::owning_bot(
                                            &task.bot_id,
                                            &guard,
                                        )
                                        .cloned();
                                        (task.chat_id.parse::<i64>().ok(), owner)
                                    }
                                    _ => (None, None),
                                },
                                _ => (None, None),
                            };
                            if let (Some(cv), owner) = delivery {
                                let note = format!(
                                    "Scheduled re-run gate expired unanswered — abandoned (queue id: `{id}`)."
                                );
                                let _ = send_schedule_reply(
                                    &owner,
                                    teloxide::types::ChatId(cv),
                                    &note,
                                    rustfox::platform::telegram::MessageFormat::Auto,
                                    &memory_for_watch,
                                )
                                .await;
                            }
                        }
                    }
                    Err(e) => tracing::warn!("Rerun expiry failed: {e:#}"),
                }
                // 3. Purge old terminal rows.
                if let Err(e) = queue.purge_terminal().await {
                    tracing::warn!("Rerun purge failed: {e:#}");
                }
                // 4. ADR-0024 stale-run watchdog: running rows older than timeout.
                let timeout_secs = stale_timeout_secs;
                match store
                    .fail_stale_running(
                        timeout_secs,
                        rustfox::scheduler::reminders::STALE_RUNNING_ROW,
                    )
                    .await
                {
                    Ok(flipped) => {
                        for row in flipped {
                            tracing::warn!(
                                "Stale running scheduled_task_runs {} (task {}) → failed",
                                row.id,
                                row.task_id
                            );
                            if let Ok(Some(task)) = store.get_by_id(&row.task_id).await {
                                let owner = {
                                    let guard = bots_for_watch
                                        .read()
                                        .unwrap_or_else(|err| err.into_inner());
                                    rustfox::scheduler::reminders::owning_bot(&task.bot_id, &guard)
                                        .cloned()
                                };
                                if let Ok(cv) = task.chat_id.parse::<i64>() {
                                    let note = format!(
                                        "**Scheduled run watchdog:** a `running` row older than {timeout_secs}s was marked failed (stale running row).\n\n(task: `{}`, run: `{}`)",
                                        task.id, row.id
                                    );
                                    let _ = send_schedule_reply(
                                        &owner,
                                        teloxide::types::ChatId(cv),
                                        &note,
                                        rustfox::platform::telegram::MessageFormat::Auto,
                                        &memory_for_watch,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                    Err(e) => tracing::warn!("Stale-run watchdog failed: {e:#}"),
                }
            }
        });
    }

    // Spawn background OAuth token refresh task: checks every 30 minutes.
    // `cfgs` is kept across ticks so that updated token_expires_at values
    // are remembered and a freshly-rotated refresh token isn't re-used.
    {
        let mut cfgs = mcp_server_configs.clone();
        let refresh_config_path = config_path.clone();
        let refresh_http_client = http_client.clone();
        tokio::spawn(async move {
            // 30-minute interval — tokens expiring within 5 min are always caught
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(30 * 60));
            interval.tick().await; // skip first immediate tick
            loop {
                interval.tick().await;
                let refreshed = rustfox::mcp::refresh_expiring_tokens(
                    &mut cfgs,
                    &refresh_config_path,
                    &refresh_http_client,
                )
                .await;
                if refreshed > 0 {
                    tracing::info!(
                        "Background token refresh: updated {refreshed} MCP OAuth token(s)"
                    );
                }
            }
        });
    }

    // Register built-in background tasks and start scheduler
    let home = config
        .resolved_home
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let schedule_tz =
        rustfox::scheduler::timezone::resolve_schedule_timezone(config.schedule_timezone_config())?;
    schedule_tz.log_boot();
    register_builtin_tasks(
        &scheduler,
        memory.clone(),
        rustfox::llm::LlmClient::with_request_timeout_secs(
            registry.clone(),
            config.llm_request_timeout_secs(),
        )
        .with_fallback_chain(config.fallback_chain()),
        config.memory.summarize_cron.clone(),
        config.memory.summarize_threshold,
        config.learning.user_model_cron.clone(),
        home,
        schedule_tz.tz,
    )
    .await?;
    scheduler.start().await?;
    info!("  Scheduler: active");
    agent.restore_scheduled_tasks().await;
    info!("  Scheduled tasks: restored from DB");

    // Construct Supervisor with a populated backend Registry so resume /
    // future routing paths can resolve backends rather than failing with
    // "backend not found". Held alive in main's scope so the binding isn't
    // dead-code-eliminated.
    let mut sup_registry = rustfox::supervisor::backend::Registry::new();
    sup_registry.register(std::sync::Arc::new(
        rustfox::supervisor::backend::reasoning::ReasoningBackend::from_agent(
            Arc::clone(&agent),
            "supervisor".to_string(),
            "supervisor".to_string(),
        ),
    ));
    sup_registry.register(std::sync::Arc::new(
        rustfox::supervisor::backend::shell::ShellBackend::new(
            config.sandbox.allowed_directory.clone(),
        ),
    ));

    let supervisor = Arc::new(rustfox::supervisor::Supervisor::new(
        config.supervisor.artifacts_dir.clone(),
        memory.connection(),
        sup_registry,
        config.supervisor.risk.clone(),
    ));
    agent.attach_supervisor(Arc::clone(&supervisor)).await;
    match supervisor.resumable_task_ids().await {
        Ok(ids) if !ids.is_empty() => info!(
            "  Supervisor: {} resumable task(s) found at startup",
            ids.len()
        ),
        Ok(_) => info!("  Supervisor: ready (registry has reasoning + shell backends)"),
        Err(e) => warn!("  Supervisor: failed to enumerate resumable tasks: {e}"),
    }

    // Portal UI and/or the device WebSocket share one Axum bind+port (ADR-0056).
    // Device-only mode is API-only: no SPA. Tokens are still issued from
    // Portal Settings, so a headless fox needs them created while the portal
    // is on (or with both flags on).
    let portal_shutdown = tokio_util::sync::CancellationToken::new();
    let portal_on = config.portal.enabled;
    let device_on = config.device_ws.enabled;
    if portal_on || device_on {
        let portal_agent: std::sync::Arc<dyn rustfox::portal::AgentOps> = agent.clone();
        let portal_state = rustfox::portal::PortalState::new(
            portal_agent,
            memory.clone(),
            task_store.clone(),
            config.portal.clone(),
            config_path.clone(),
            config.resolved_home().cloned(),
        )
        .with_schedule_tz(
            rustfox::scheduler::timezone::resolve_schedule_timezone(
                config.schedule_timezone_config(),
            )
            .expect("schedule timezone"),
        )
        .with_secret_store(secret_bridge.store())
        .with_pending_secrets(secret_bridge.pending())
        .with_sandbox_mode(std::sync::Arc::clone(&sandbox_mode_handle))
        .with_switchbot(switchbot_tools)
        .with_voice(agent.voice_runtime.clone());
        if portal_on {
            rustfox::portal::auth::ensure_startup_token(&portal_state);
        }
        let started = if portal_on {
            rustfox::portal::serve(portal_state, portal_shutdown.clone()).await
        } else {
            rustfox::portal::serve_device_api_only(portal_state, portal_shutdown.clone()).await
        };
        if let Err(e) = started {
            // Best-effort: a bind failure must not kill the bot.
            tracing::error!(
                "HTTP server failed to start (portal={portal_on}, device_ws={device_on}): {e}"
            );
        }
    }

    // Run N Telegram dispatchers (one per [[bots]] entry) with signal-driven
    // graceful shutdown. Each run() notifies its own allowlist on startup.
    // Tool-call UI must leave on the bot that owns the turn, not only the shim.
    {
        let mut senders: std::collections::HashMap<
            String,
            std::sync::Arc<dyn rustfox::platform::sender::PlatformSender>,
        > = std::collections::HashMap::new();
        for (id, dispatch_bot, _) in &bot_runtimes {
            let adapter =
                rustfox::platform::telegram::TelegramAdapter::new(dispatch_bot.as_ref().clone())
                    .with_outbound(memory.clone());
            senders.insert(id.clone(), std::sync::Arc::new(adapter));
        }
        agent.set_bot_senders(senders).await;
    }

    info!("Starting {} Telegram dispatcher(s)...", bot_runtimes.len());

    let shutdown_bots = bot_runtimes.clone();
    let mut join_set = tokio::task::JoinSet::new();
    for (bot_id, dispatch_bot, allowlist) in bot_runtimes {
        let dispatch_agent = Arc::clone(&agent);
        let id_for_log = bot_id.clone();
        join_set.spawn(async move {
            info!(bot_id = %id_for_log, "Telegram dispatcher starting");
            let result =
                platform::telegram::run(dispatch_agent, allowlist, dispatch_bot, bot_id).await;
            (id_for_log, result)
        });
    }

    // Set up signal handlers (SIGINT via ctrl_c for portability, SIGTERM via unix signal)
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to create SIGTERM handler");

    #[cfg(unix)]
    let terminate = sigterm.recv();
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("SIGINT received, shutting down...");
        }
        _ = terminate => {
            info!("SIGTERM received, shutting down...");
        }
        Some(joined) = join_set.join_next() => {
            match joined {
                Ok((id, Ok(()))) => {
                    warn!(bot_id = %id, "Telegram dispatcher exited unexpectedly; shutting down");
                }
                Ok((id, Err(e))) => {
                    tracing::error!(bot_id = %id, error = %e, "Telegram dispatcher failed; shutting down");
                }
                Err(e) => {
                    tracing::error!(error = %e, "Telegram dispatcher task panicked; shutting down");
                }
            }
        }
    };

    // Per-bot shutdown notify (each bot's own allowlist)
    for (id, dispatch_bot, allowlist) in &shutdown_bots {
        info!(bot_id = %id, "Sending shutdown notification");
        platform::telegram::notify_shutdown(dispatch_bot, allowlist).await;
    }

    // Abort any remaining dispatchers and wait for them to finish.
    join_set.abort_all();
    while join_set.join_next().await.is_some() {}

    // Brief grace period for message delivery
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    portal_shutdown.cancel();

    info!("Shutdown complete.");

    Ok(())
}
