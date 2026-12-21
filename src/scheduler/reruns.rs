//! Dead-letter re-run queue for scheduled tasks (ADR-0013).
//!
//! When a scheduled run dies on a *transient* LLM failure (429/5xx — after
//! the ADR-0009 provider budget and the ADR-0012 fallback chain were both
//! spent), the job is worth re-firing *later*, not resending now: upstream
//! shared-pool congestion runs in tens of minutes.
//!
//! Two-strike semantics (Kan's grill answer Q3):
//!   first death  → `queued`, the watchdog auto re-fires it once (attempts=1);
//!   second death → `awaiting_user`, a DM asks Kan — never auto again.
//! Re-fire is a full agent-loop replay (LLM state is not resumable), which is
//! why the second strike hands over to a human: side-effect judgement
//! ("did it half-publish?") is not something the queue can make.
//!
//! `pending_reruns` is *control state*. `scheduled_task_runs` stays
//! append-only audit evidence and is never rewritten by this module.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

/// Default wait before a queued re-fire becomes eligible.
pub const ELIGIBILITY_DELAY_MINUTES: i64 = 30;
/// Scheduled auto-resume rows (ADR-0067). Not the transient 429/5xx queue.
/// `due()` and `reset_inflight_on_boot` skip this prefix so those rows do not
/// inherit the +30 minute delay.
pub const AUTO_RESUME_REASON_PREFIX: &str = "auto-resume: ";

/// ADR-0075 Decision 10. Timeout and max-iterations auto-continues share this
/// cap. #467: at most 2 auto-resumes per chain; attempts never reset.
pub const MAX_AUTO_CONTINUES: i64 = 2;

/// True when this chain has already used its auto-continues.
pub fn auto_continue_capped(attempts: i64) -> bool {
    attempts >= MAX_AUTO_CONTINUES
}

/// True when `reason` was written by the scheduled auto-resume path.
pub fn is_auto_resume_reason(reason: &str) -> bool {
    reason.starts_with(AUTO_RESUME_REASON_PREFIX)
}

/// Prefix a stop detail once. Already-prefixed text is unchanged.
pub fn prefix_auto_resume_reason(detail: &str) -> String {
    if is_auto_resume_reason(detail) {
        detail.to_string()
    } else {
        format!("{AUTO_RESUME_REASON_PREFIX}{detail}")
    }
}
/// Awaiting-user rows abandoned (with a one-line DM) after this many days.
pub const AWAITING_USER_EXPIRY_DAYS: i64 = 7;
/// Terminal rows (done/abandoned/superseded) are purged after this many days.
pub const TERMINAL_RETENTION_DAYS: i64 = 30;

/// Queue row states. Mirrors CHECK constraint in the schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerunState {
    Queued,
    AwaitingUser,
    Abandoned,
    Done,
    Superseded,
}

impl RerunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::AwaitingUser => "awaiting_user",
            Self::Abandoned => "abandoned",
            Self::Done => "done",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingRerun {
    pub id: String,
    pub task_id: String,
    pub original_run_id: String,
    pub fail_reason: String,
    pub attempts: i64,
    pub state: RerunState,
    pub next_eligible_at: String,
    pub created_at: String,
}

/// Shared-connection handle, same pattern as [`ScheduledTaskStore`].
#[derive(Clone)]
pub struct RerunQueue {
    conn: Arc<Mutex<Connection>>,
}

impl RerunQueue {
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self { conn }
    }

    pub fn connection(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.conn)
    }

    /// Enqueue a dead run for later auto re-fire. Any live row for the same
    /// task is superseded first (latest definition wins — prompts are edited
    /// via portal/tools between strikes). Returns the new row id.
    pub async fn enqueue(
        &self,
        task_id: &str,
        original_run_id: &str,
        fail_reason: &str,
    ) -> Result<String> {
        self.insert_row(task_id, original_run_id, fail_reason, "queued", 0)
            .await
    }

    /// Enqueue a run that stays a human gate (unverified result, failed-twice):
    /// `awaiting_user` from birth, so the watchdog never auto re-fires it.
    /// Scheduled timeout and max-iterations use [`Self::enqueue_auto_resume`]
    /// (ADR-0067) instead of this gate.
    pub async fn enqueue_manual(
        &self,
        task_id: &str,
        original_run_id: &str,
        fail_reason: &str,
    ) -> Result<String> {
        self.insert_row(task_id, original_run_id, fail_reason, "awaiting_user", 1)
            .await
    }

    async fn insert_row(
        &self,
        task_id: &str,
        original_run_id: &str,
        fail_reason: &str,
        state: &str,
        attempts: i64,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let conn = self.conn.lock().await;
        Self::supersede_live_locked(&conn, task_id)?;
        conn.execute(
            "INSERT INTO pending_reruns
             (id, task_id, original_run_id, fail_reason, attempts, state, next_eligible_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                    datetime('now', ?7))",
            rusqlite::params![
                id,
                task_id,
                original_run_id,
                fail_reason,
                attempts,
                state,
                format!("+{ELIGIBILITY_DELAY_MINUTES} minutes")
            ],
        )
        .context("Failed to insert rerun row")?;
        Ok(id)
    }

    /// Supersede every live (`queued`|`awaiting_user`) row for `task_id`.
    /// Used by enqueue (latest definition wins) and by a successful scheduled
    /// run so a later cron cannot stale-replay leftover queue rows.
    pub async fn supersede_live_for_task(&self, task_id: &str) -> Result<usize> {
        let conn = self.conn.lock().await;
        Self::supersede_live_locked(&conn, task_id)
    }

    fn supersede_live_locked(conn: &Connection, task_id: &str) -> Result<usize> {
        conn.execute(
            "UPDATE pending_reruns
             SET state = 'superseded', updated_at = datetime('now')
             WHERE task_id = ?1 AND state IN ('queued', 'awaiting_user')",
            rusqlite::params![task_id],
        )
        .context("Failed to supersede live rerun rows")
    }

    /// Rows safe to auto-fire once: `queued`, never yet dispatched (`attempts=0`),
    /// and past eligibility. Human `retry()` resets `attempts=0` so a retried
    /// row can enter this set again. After `mark_dispatched`, `attempts>0` so
    /// the same row cannot double-fire while in-flight or after eligibility
    /// elapses mid-run.
    pub async fn due(&self) -> Result<Vec<PendingRerun>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, original_run_id, fail_reason, attempts, state,
                        next_eligible_at, created_at
                 FROM pending_reruns
                 WHERE state = 'queued'
                   AND attempts = 0
                   AND next_eligible_at <= datetime('now')
                   AND fail_reason NOT LIKE ?1
                 ORDER BY next_eligible_at",
            )
            .context("Failed to prepare due query")?;
        let pattern = format!("{AUTO_RESUME_REASON_PREFIX}%");
        let rows = stmt
            .query_map(rusqlite::params![pattern], Self::row_to_pending)
            .context("Failed to query due reruns")?;
        rows.collect::<Result<Vec<_>, _>>()
            .context("Failed to deserialize due reruns")
    }

    /// Watchdog claims a row *before* send: bump attempts + push eligibility.
    /// Combined with `due()`'s `attempts = 0` filter this is the in-flight
    /// lock — a crash between claim and outcome is healed by
    /// `reset_inflight_on_boot` (attempts back to 0 so the auto budget is not
    /// silently burned).
    pub async fn mark_dispatched(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE pending_reruns
             SET attempts = attempts + 1,
                 next_eligible_at = datetime('now', ?2),
                 updated_at = datetime('now')
             WHERE id = ?1 AND state = 'queued'",
            rusqlite::params![id, format!("+{ELIGIBILITY_DELAY_MINUTES} minutes")],
        )
        .context("Failed to bump rerun attempts")?;
        Ok(())
    }

    pub async fn mark_done(&self, id: &str) -> Result<()> {
        self.transition(id, RerunState::Done).await
    }

    pub async fn mark_awaiting_user(&self, id: &str, reason: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE pending_reruns
             SET state = 'awaiting_user', fail_reason = ?2, updated_at = datetime('now')
             WHERE id = ?1",
            rusqlite::params![id, reason],
        )
        .context("Failed to move rerun to awaiting_user")?;
        Ok(())
    }

    pub async fn mark_abandoned(&self, id: &str) -> Result<()> {
        self.transition(id, RerunState::Abandoned).await
    }

    async fn transition(&self, id: &str, state: RerunState) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE pending_reruns SET state = ?2, updated_at = datetime('now') WHERE id = ?1",
            rusqlite::params![id, state.as_str()],
        )
        .with_context(|| format!("Failed to set rerun state {}", state.as_str()))?;
        Ok(())
    }

    /// Human gate `retry`: reset to queued with a fresh attempt budget.
    /// ADR-0040: eligibility is **now** (not +30m) so sync kick / due() can
    /// fire immediately. Auto `enqueue` keeps the 30m congestion delay.
    pub async fn retry(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE pending_reruns
                 SET state = 'queued', attempts = 0,
                     next_eligible_at = datetime('now'), updated_at = datetime('now')
                 WHERE id = ?1 AND state IN ('awaiting_user', 'abandoned')",
                rusqlite::params![id],
            )
            .context("Failed to retry rerun")?;
        Ok(n > 0)
    }

    /// Human gate `cancel`: abandon explicitly.
    pub async fn cancel(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE pending_reruns
                 SET state = 'abandoned', updated_at = datetime('now')
                 WHERE id = ?1 AND state IN ('queued', 'awaiting_user')",
                rusqlite::params![id],
            )
            .context("Failed to cancel rerun")?;
        Ok(n > 0)
    }

    pub async fn get(&self, id: &str) -> Result<Option<PendingRerun>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, original_run_id, fail_reason, attempts, state,
                        next_eligible_at, created_at
                 FROM pending_reruns WHERE id = ?1",
            )
            .context("Failed to prepare get query")?;
        let mut rows = stmt
            .query_map(rusqlite::params![id], Self::row_to_pending)
            .context("Failed to query rerun")?;
        match rows.next() {
            Some(Ok(r)) => Ok(Some(r)),
            Some(Err(e)) => Err(e).context("Failed to deserialize rerun"),
            None => Ok(None),
        }
    }

    pub async fn list_active(&self) -> Result<Vec<PendingRerun>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, original_run_id, fail_reason, attempts, state,
                        next_eligible_at, created_at
                 FROM pending_reruns
                 WHERE state IN ('queued', 'awaiting_user')
                 ORDER BY updated_at DESC",
            )
            .context("Failed to prepare list query")?;
        let rows = stmt
            .query_map([], Self::row_to_pending)
            .context("Failed to list reruns")?;
        rows.collect::<Result<Vec<_>, _>>()
            .context("Failed to deserialize reruns")
    }

    /// `awaiting_user` rows nobody answered within the expiry window →
    /// abandoned (returns ids so the caller can DM one-liners).
    pub async fn expire_awaiting(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id FROM pending_reruns
                     WHERE state = 'awaiting_user'
                       AND updated_at <= datetime('now', '-{AWAITING_USER_EXPIRY_DAYS} days')"
            ))
            .context("Failed to prepare expire query")?;
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .context("Failed to scan expiring reruns")?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        for id in &ids {
            conn.execute(
                "UPDATE pending_reruns SET state = 'abandoned', updated_at = datetime('now')
                 WHERE id = ?1",
                rusqlite::params![id],
            )
            .context("Failed to abandon expired rerun")?;
        }
        Ok(ids)
    }

    /// Purge terminal rows older than the retention window.
    pub async fn purge_terminal(&self) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                &format!(
                    "DELETE FROM pending_reruns
                     WHERE state IN ('done', 'abandoned', 'superseded')
                       AND updated_at <= datetime('now', '-{TERMINAL_RETENTION_DAYS} days')"
                ),
                [],
            )
            .context("Failed to purge terminal reruns")?;
        Ok(n)
    }

    /// Crash safety at boot: a queued row with `attempts>0` means we claimed
    /// it via `mark_dispatched` but never persisted an outcome (process died
    /// mid-run, or dispatch send failed after the claim). Reset `attempts=0`
    /// and push eligibility forward so `due()` can auto-fire it once — without
    /// this, the consumed attempt would either stall forever (`due` requires
    /// attempts=0) or, on a later failure path that still looked at the
    /// counter, quietly upgrade to "ask the human" for a re-fire that never
    /// actually ran.
    pub async fn reset_inflight_on_boot(&self) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE pending_reruns
                 SET attempts = 0, next_eligible_at = datetime('now', ?1), updated_at = datetime('now')
                 WHERE state = 'queued' AND attempts > 0
                   AND fail_reason NOT LIKE ?2",
                rusqlite::params![
                    format!("+{ELIGIBILITY_DELAY_MINUTES} minutes"),
                    format!("{AUTO_RESUME_REASON_PREFIX}%")
                ],
            )
            .context("Failed to reset inflight reruns")?;
        Ok(n)
    }

    /// Queue a scheduled auto-resume that is eligible immediately.
    /// Supersedes other `queued` rows for the task. Does not touch
    /// `awaiting_user` (an open human gate stays).
    ///
    /// The new row keeps the highest `attempts` of the rows it supersedes
    /// (ADR-0075). It never starts again at 0 when a chain already has a count.
    /// A chain that is already at [`MAX_AUTO_CONTINUES`] becomes `awaiting_user`
    /// instead of a fresh queued row.
    pub async fn enqueue_auto_resume(
        &self,
        task_id: &str,
        original_run_id: &str,
        detail: &str,
    ) -> Result<String> {
        let fail_reason = prefix_auto_resume_reason(detail);
        let conn = self.conn.lock().await;
        let carried: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(attempts), 0) FROM pending_reruns
                 WHERE task_id = ?1 AND state = 'queued'",
                rusqlite::params![task_id],
                |row| row.get(0),
            )
            .context("Failed to read carried auto-resume attempts")?;
        if auto_continue_capped(carried) {
            conn.execute(
                "UPDATE pending_reruns
                 SET state = 'awaiting_user', updated_at = datetime('now')
                 WHERE task_id = ?1 AND state = 'queued'",
                rusqlite::params![task_id],
            )
            .context("Failed to stop a capped auto-resume chain")?;
            anyhow::bail!("auto-resume cap reached");
        }
        conn.execute(
            "UPDATE pending_reruns
             SET state = 'superseded', updated_at = datetime('now')
             WHERE task_id = ?1 AND state = 'queued'",
            rusqlite::params![task_id],
        )
        .context("Failed to supersede queued rows before auto-resume")?;
        let id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO pending_reruns
             (id, task_id, original_run_id, fail_reason, attempts, state, next_eligible_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'queued', datetime('now'))",
            rusqlite::params![id, task_id, original_run_id, fail_reason, carried],
        )
        .context("Failed to insert auto-resume row")?;
        Ok(id)
    }

    /// Make an existing row the immediate auto-resume continue key.
    /// Eligibility is now, not +30 minutes. `attempts` is left as it is
    /// (ADR-0075: requeue must not reset the count to 0).
    pub async fn requeue_auto_resume(&self, id: &str, detail: &str) -> Result<()> {
        let fail_reason = prefix_auto_resume_reason(detail);
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE pending_reruns
             SET state = 'queued', fail_reason = ?2,
                 next_eligible_at = datetime('now'), updated_at = datetime('now')
             WHERE id = ?1",
            rusqlite::params![id, fail_reason],
        )
        .context("Failed to requeue auto-resume")?;
        Ok(())
    }

    /// Point a control row at a newer run. `attempts` is not changed.
    pub async fn rebind_original_run(&self, id: &str, original_run_id: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE pending_reruns
             SET original_run_id = ?2, updated_at = datetime('now')
             WHERE id = ?1",
            rusqlite::params![id, original_run_id],
        )
        .context("Failed to rebind rerun original_run_id")?;
        Ok(())
    }

    /// A claimed auto-resume whose eligibility was pushed forward and has not
    /// been requeued. The tick leaves it with its worker. Startup may heal it.
    /// This is not the attempts counter: that counter never goes back to 0.
    pub async fn auto_resume_claim_inflight(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().await;
        let ahead: Option<i64> = conn
            .query_row(
                "SELECT next_eligible_at > datetime('now') FROM pending_reruns WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .optional()
            .context("Failed to read auto-resume eligibility")?;
        Ok(ahead.unwrap_or(0) != 0)
    }

    /// Open human gate for this task (`awaiting_user`), if any.
    pub async fn open_human_gate(&self, task_id: &str) -> Result<Option<PendingRerun>> {
        self.one_by_state(task_id, RerunState::AwaitingUser.as_str())
            .await
    }

    /// Live `queued` row for this task, if any.
    pub async fn queued_for_task(&self, task_id: &str) -> Result<Option<PendingRerun>> {
        self.one_by_state(task_id, RerunState::Queued.as_str())
            .await
    }

    async fn one_by_state(&self, task_id: &str, state: &str) -> Result<Option<PendingRerun>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, original_run_id, fail_reason, attempts, state,
                        next_eligible_at, created_at
                 FROM pending_reruns
                 WHERE task_id = ?1 AND state = ?2
                 ORDER BY updated_at DESC
                 LIMIT 1",
            )
            .context("Failed to prepare live-row query")?;
        let mut rows = stmt
            .query(rusqlite::params![task_id, state])
            .context("Failed to query live row")?;
        match rows.next()? {
            Some(row) => Ok(Some(Self::row_to_pending(row)?)),
            None => Ok(None),
        }
    }

    /// `queued` or `awaiting_user` still controls this task.
    pub async fn has_live_control_row(&self, task_id: &str) -> Result<bool> {
        let conn = self.conn.lock().await;
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pending_reruns
                 WHERE task_id = ?1 AND state IN ('queued', 'awaiting_user')",
                rusqlite::params![task_id],
                |row| row.get(0),
            )
            .context("Failed to count live rerun rows")?;
        Ok(n > 0)
    }

    /// Queued scheduled auto-resume rows. The hourly watchdog does not see these.
    pub async fn list_auto_resume_queued(&self) -> Result<Vec<PendingRerun>> {
        let conn = self.conn.lock().await;
        let pattern = format!("{AUTO_RESUME_REASON_PREFIX}%");
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, original_run_id, fail_reason, attempts, state,
                        next_eligible_at, created_at
                 FROM pending_reruns
                 WHERE state = 'queued' AND fail_reason LIKE ?1
                 ORDER BY created_at",
            )
            .context("Failed to prepare auto-resume list")?;
        let rows = stmt
            .query_map(rusqlite::params![pattern], Self::row_to_pending)
            .context("Failed to query auto-resume rows")?;
        rows.collect::<Result<Vec<_>, _>>()
            .context("Failed to deserialize auto-resume rows")
    }

    fn row_to_pending(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingRerun> {
        let state_str: String = row.get(5)?;
        let state = match state_str.as_str() {
            "queued" => RerunState::Queued,
            "awaiting_user" => RerunState::AwaitingUser,
            "abandoned" => RerunState::Abandoned,
            "done" => RerunState::Done,
            "superseded" => RerunState::Superseded,
            other => {
                tracing::warn!("Unknown rerun state '{other}', treating as queued");
                RerunState::Queued
            }
        };
        Ok(PendingRerun {
            id: row.get(0)?,
            task_id: row.get(1)?,
            original_run_id: row.get(2)?,
            fail_reason: row.get(3)?,
            attempts: row.get(4)?,
            state,
            next_eligible_at: row.get(6)?,
            created_at: row.get(7)?,
        })
    }
}

/// Compact JSON view for tool output (`rerun_queue list`).
#[derive(Serialize)]
pub struct RerunSummary {
    pub id: String,
    pub task_id: String,
    pub attempts: i64,
    pub state: &'static str,
    pub next_eligible_at: String,
    pub fail_reason: String,
}

impl From<&PendingRerun> for RerunSummary {
    fn from(r: &PendingRerun) -> Self {
        Self {
            id: r.id.clone(),
            task_id: r.task_id.clone(),
            attempts: r.attempts,
            state: r.state.as_str(),
            next_eligible_at: r.next_eligible_at.clone(),
            fail_reason: r.fail_reason.chars().take(200).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn queue_with_tasks() -> (RerunQueue, Arc<Mutex<Connection>>) {
        let conn: Arc<Mutex<Connection>> =
            Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
        {
            let c = conn.lock().await;
            c.execute_batch(
                "CREATE TABLE scheduled_tasks (
                    id TEXT PRIMARY KEY, scheduler_job_id TEXT, user_id TEXT NOT NULL,
                    chat_id TEXT NOT NULL, platform TEXT NOT NULL, trigger_type TEXT NOT NULL,
                    trigger_value TEXT NOT NULL, prompt TEXT NOT NULL, description TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'active',
                    created_at TEXT NOT NULL DEFAULT (datetime('now')), next_run_at TEXT, deleted_at TEXT);
                 CREATE TABLE scheduled_task_runs (
                    id TEXT PRIMARY KEY, task_id TEXT NOT NULL, run_at TEXT NOT NULL,
                    response TEXT, error TEXT, status TEXT NOT NULL DEFAULT 'completed',
                    created_at TEXT NOT NULL DEFAULT (datetime('now')));
                 CREATE TABLE pending_reruns (
                    id TEXT PRIMARY KEY, task_id TEXT NOT NULL, original_run_id TEXT NOT NULL,
                    fail_reason TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                    state TEXT NOT NULL DEFAULT 'queued', next_eligible_at TEXT NOT NULL,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')),
                    updated_at TEXT NOT NULL DEFAULT (datetime('now')));",
            )
            .unwrap();
        }
        (RerunQueue::new(Arc::clone(&conn)), conn)
    }

    async fn seed_task(conn: &Arc<Mutex<Connection>>, id: &str, status: &str, deleted: bool) {
        let c = conn.lock().await;
        c.execute(
            "INSERT INTO scheduled_tasks (id,user_id,chat_id,platform,trigger_type,trigger_value,prompt,description,status,deleted_at)
             VALUES (?1,'42','100','telegram','recurring','0 0 * * *','p','desc',?2,?3)",
            rusqlite::params![id, status, if deleted { Some("x".to_string()) } else { None }],
        )
        .unwrap();
        c.execute(
            "INSERT INTO scheduled_task_runs (id,task_id,run_at,status,error) VALUES (?1,?2,'2026-01-01T00:00:00','failed','boom')",
            rusqlite::params![format!("run-{id}"), id],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn enqueue_creates_queued_row_30min_out() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "429 too many").await.unwrap();
        let r = q.get(&id).await.unwrap().unwrap();
        assert_eq!(r.state, RerunState::Queued);
        assert_eq!(r.attempts, 0);
        assert_eq!(r.fail_reason, "429 too many");
        let c = conn.lock().await;
        let mins: f64 = c
            .query_row(
                "SELECT (julianday(next_eligible_at)-julianday('now'))*24*60 FROM pending_reruns WHERE id=?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (15.0..45.0).contains(&mins),
            "eligibility ~30m out, got {mins}m"
        );
    }

    #[tokio::test]
    async fn enqueue_supersedes_previous_live_row() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let first = q.enqueue("t1", "run-t1", "e1").await.unwrap();
        let second = q.enqueue("t1", "run-t1", "e2").await.unwrap();
        assert_ne!(first, second);
        assert_eq!(
            q.get(&first).await.unwrap().unwrap().state,
            RerunState::Superseded
        );
        assert_eq!(
            q.get(&second).await.unwrap().unwrap().state,
            RerunState::Queued
        );
        assert_eq!(
            q.list_active().await.unwrap().len(),
            1,
            "only latest stays live"
        );
    }

    #[tokio::test]
    async fn due_respects_eligibility_boundary() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "e").await.unwrap();
        assert!(
            q.due().await.unwrap().is_empty(),
            "30m in the future → not due"
        );
        {
            let c = conn.lock().await;
            c.execute("UPDATE pending_reruns SET next_eligible_at = datetime('now','-1 minute') WHERE id=?1", rusqlite::params![id]).unwrap();
        }
        let due = q.due().await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id);
    }

    #[tokio::test]
    async fn two_strike_lifecycle() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "first 429").await.unwrap();
        q.mark_dispatched(&id).await.unwrap();
        assert_eq!(q.get(&id).await.unwrap().unwrap().attempts, 1);
        // Second strike → ask the human, stays terminal-ish until they answer.
        q.mark_awaiting_user(&id, "429 again").await.unwrap();
        let r = q.get(&id).await.unwrap().unwrap();
        assert_eq!(r.state, RerunState::AwaitingUser);
        assert_eq!(r.fail_reason, "429 again");
        // awaiting_user rows never auto re-fire.
        {
            let c = conn.lock().await;
            c.execute("UPDATE pending_reruns SET next_eligible_at = datetime('now','-1 minute') WHERE id=?1", rusqlite::params![id]).unwrap();
        }
        assert!(
            q.due().await.unwrap().is_empty(),
            "awaiting_user must not be due"
        );
    }

    #[tokio::test]
    async fn success_marks_done() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "e").await.unwrap();
        q.mark_dispatched(&id).await.unwrap();
        q.mark_done(&id).await.unwrap();
        assert_eq!(q.get(&id).await.unwrap().unwrap().state, RerunState::Done);
        assert!(q.list_active().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn human_retry_resets_attempts_and_requeues() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "e").await.unwrap();
        q.mark_dispatched(&id).await.unwrap();
        q.mark_awaiting_user(&id, "again").await.unwrap();
        assert!(q.retry(&id).await.unwrap());
        let r = q.get(&id).await.unwrap().unwrap();
        assert_eq!(r.state, RerunState::Queued);
        assert_eq!(
            r.attempts, 0,
            "fresh auto-attempt budget after human says retry"
        );
        // ADR-0040: human retry is due immediately (not +30m like enqueue).
        let due = q.due().await.unwrap();
        assert_eq!(due.len(), 1, "human retry must be eligible now");
        assert_eq!(due[0].id, id);
        let mins: f64 = {
            let c = conn.lock().await;
            c.query_row(
                "SELECT (julianday(next_eligible_at)-julianday('now'))*24*60 FROM pending_reruns WHERE id=?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(
            mins <= 0.05,
            "human retry eligibility must be ~now, got {mins}m offset"
        );
    }

    #[tokio::test]
    async fn enqueue_still_delayed_30m_after_human_retry_semantics() {
        // Guard: auto first-strike enqueue keeps +30m (ADR-0040 Q8).
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "429").await.unwrap();
        assert!(
            q.due().await.unwrap().is_empty(),
            "auto enqueue must not be due immediately"
        );
        let mins: f64 = {
            let c = conn.lock().await;
            c.query_row(
                "SELECT (julianday(next_eligible_at)-julianday('now'))*24*60 FROM pending_reruns WHERE id=?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(
            (15.0..45.0).contains(&mins),
            "enqueue eligibility ~30m out, got {mins}m"
        );
    }

    #[tokio::test]
    async fn human_retry_and_cancel_on_done_rows_are_noops() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "e").await.unwrap();
        q.mark_done(&id).await.unwrap();
        assert!(!q.retry(&id).await.unwrap(), "done is not retryable");
        assert!(!q.cancel(&id).await.unwrap(), "done is not cancellable");
    }

    #[tokio::test]
    async fn cancel_from_queued_abandons() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "e").await.unwrap();
        assert!(q.cancel(&id).await.unwrap());
        assert_eq!(
            q.get(&id).await.unwrap().unwrap().state,
            RerunState::Abandoned
        );
    }

    #[tokio::test]
    async fn expire_awaiting_after_seven_days() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "e").await.unwrap();
        q.mark_awaiting_user(&id, "again").await.unwrap();
        assert!(
            q.expire_awaiting().await.unwrap().is_empty(),
            "not yet expired"
        );
        {
            let c = conn.lock().await;
            c.execute(
                "UPDATE pending_reruns SET updated_at = datetime('now','-8 days') WHERE id=?1",
                rusqlite::params![id],
            )
            .unwrap();
        }
        let expired = q.expire_awaiting().await.unwrap();
        assert_eq!(expired, vec![id.clone()]);
        assert_eq!(
            q.get(&id).await.unwrap().unwrap().state,
            RerunState::Abandoned
        );
    }

    #[tokio::test]
    async fn purge_terminal_removes_old_dead_rows_only() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let old_done = q.enqueue("t1", "run-t1", "e").await.unwrap();
        q.mark_done(&old_done).await.unwrap();
        let live = q.enqueue("t1", "run-t1", "e2").await.unwrap();
        {
            let c = conn.lock().await;
            c.execute(
                "UPDATE pending_reruns SET updated_at = datetime('now','-40 days') WHERE id=?1",
                rusqlite::params![old_done],
            )
            .unwrap();
        }
        let n = q.purge_terminal().await.unwrap();
        assert_eq!(n, 1);
        assert!(q.get(&old_done).await.unwrap().is_none());
        assert!(
            q.get(&live).await.unwrap().is_some(),
            "live rows untouched by purge"
        );
    }

    #[tokio::test]
    async fn crash_reset_clears_inflight_attempts() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let dispatched = q.enqueue("t1", "run-t1", "e").await.unwrap();
        q.mark_dispatched(&dispatched).await.unwrap(); // attempts=1, process died before outcome
        let queued = q.enqueue("t1", "run-t1", "e2").await.unwrap(); // supersedes dispatched!
        _ = queued;
        // Fresh scenario: dispatched row is now superseded, so reset a new one:
        let id = q.enqueue("t1", "run-t1", "e3").await.unwrap();
        q.mark_dispatched(&id).await.unwrap();
        let n = q.reset_inflight_on_boot().await.unwrap();
        assert!(n >= 1);
        let r = q.get(&id).await.unwrap().unwrap();
        assert_eq!(r.attempts, 0, "phantom attempt must not survive boot reset");
        assert_eq!(r.state, RerunState::Queued);
    }

    #[tokio::test]
    async fn get_by_id_on_missing_returns_none_and_store_still_works() {
        let (q, _conn) = queue_with_tasks().await;
        assert!(q.get("nope").await.unwrap().is_none());
        // FK sanity: enqueue against a task that has a run row is fine even
        // if the task is inactive — eligibility filters at dispatch time.
        let id = q.enqueue("ghost", "run-x", "e").await.unwrap();
        assert!(q.get(&id).await.unwrap().is_some());
    }

    /// P0 #1: after claim, the row must not re-enter `due()` even if eligibility
    /// is forced into the past (long in-flight run / crash-before-outcome).
    #[tokio::test]
    async fn due_excludes_dispatched_row_even_when_eligibility_elapsed() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        let id = q.enqueue("t1", "run-t1", "e").await.unwrap();
        {
            let c = conn.lock().await;
            c.execute(
                "UPDATE pending_reruns SET next_eligible_at = datetime('now','-1 minute') WHERE id=?1",
                rusqlite::params![id],
            )
            .unwrap();
        }
        assert_eq!(
            q.due().await.unwrap().len(),
            1,
            "fresh queued attempts=0 is due"
        );
        q.mark_dispatched(&id).await.unwrap();
        assert_eq!(q.get(&id).await.unwrap().unwrap().attempts, 1);
        {
            let c = conn.lock().await;
            // Simulate a long run: eligibility window elapsed while still in-flight.
            c.execute(
                "UPDATE pending_reruns SET next_eligible_at = datetime('now','-1 minute') WHERE id=?1",
                rusqlite::params![id],
            )
            .unwrap();
        }
        assert!(
            q.due().await.unwrap().is_empty(),
            "attempts>0 must never auto-fire again until human retry or boot reset"
        );
    }

    /// P0 #2: a successful cron (no rerun_id) must clear leftover live rows so
    /// the next watchdog tick cannot stale-replay them.
    #[tokio::test]
    async fn success_supersede_clears_live_rows_for_task() {
        let (q, conn) = queue_with_tasks().await;
        seed_task(&conn, "t1", "active", false).await;
        seed_task(&conn, "t2", "active", false).await;
        let awaiting = q.enqueue_manual("t1", "run-t1", "max iter").await.unwrap();
        // Sibling queued row for the same task (bypass enqueue so both stay live).
        let queued = "queued-sibling".to_string();
        {
            let c = conn.lock().await;
            c.execute(
                "INSERT INTO pending_reruns
                 (id, task_id, original_run_id, fail_reason, attempts, state, next_eligible_at)
                 VALUES (?1, 't1', 'run-t1b', 'stale 429', 0, 'queued', datetime('now','+30 minutes'))",
                rusqlite::params![queued],
            )
            .unwrap();
        }
        let other = q.enqueue("t2", "run-t2", "other").await.unwrap();
        assert_eq!(q.list_active().await.unwrap().len(), 3);
        let n = q.supersede_live_for_task("t1").await.unwrap();
        assert_eq!(n, 2, "both live t1 rows superseded");
        assert_eq!(
            q.get(&queued).await.unwrap().unwrap().state,
            RerunState::Superseded
        );
        assert_eq!(
            q.get(&awaiting).await.unwrap().unwrap().state,
            RerunState::Superseded
        );
        assert_eq!(
            q.get(&other).await.unwrap().unwrap().state,
            RerunState::Queued,
            "other tasks untouched"
        );
        assert!(q
            .list_active()
            .await
            .unwrap()
            .iter()
            .all(|r| r.task_id == "t2"));
    }
}
