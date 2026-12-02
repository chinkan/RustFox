use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Marker used to exclude non-user rows (e.g. system/builtin identities)
/// from owner-scoped listings. Kept as a constant so future callers can
/// extend the convention without re-deriving it.
pub const SYSTEM_USER_PREFIX: &str = "__system";

/// ADR-0024: wall-clock timeout failure reason on a scheduled run.
pub const RUN_TIMEOUT_ERROR: &str = "run timeout";
/// ADR-0024: startup reconcile reason for zombie `running` rows.
pub const INTERRUPTED_BY_RESTART: &str = "interrupted by restart";
/// ADR-0024: stale-run watchdog reason (distinct from live timeout).
pub const STALE_RUNNING_ROW: &str = "stale running row";
/// #450: the job fired and gave up waiting for the lane. Not `running`.
pub const SKIPPED_LANE_BUSY: &str = "skipped_lane_busy";

/// The job never started. Logs the lane-wait timeout and writes a terminal
/// `skipped_lane_busy` row. An event that already inserted `running` is
/// updated in place so that row does not stay `running`.
pub async fn record_skipped_lane_busy(
    store: &ScheduledTaskStore,
    task_id: &str,
    waited_secs: u64,
    existing_run_id: Option<&str>,
) -> Result<()> {
    warn!(
        waited_secs,
        task_id = %task_id,
        "scheduled_run timeout waiting for lane"
    );
    let error = format!("lane busy after {waited_secs}s");
    if let Some(id) = existing_run_id {
        return store
            .update_run(id, None, Some(&error), SKIPPED_LANE_BUSY)
            .await;
    }
    let run_id = uuid::Uuid::new_v4().to_string();
    let run_at = Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    store
        .insert_run(
            &run_id,
            task_id,
            &run_at,
            None,
            Some(&error),
            SKIPPED_LANE_BUSY,
        )
        .await
}

/// Emitted only after the scheduled lane is acquired (#450).
pub fn log_started_scheduled_task(task_id: &str) {
    info!(task_id = %task_id, "started scheduled task");
}

/// Assign rows that predate `bot_id` to the default bot. Does not drop them.
/// Returns how many rows were updated. Safe to call on every open.
pub fn migrate_unscoped_schedules(conn: &Connection) -> Result<usize> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(scheduled_tasks)")
        .context("scheduled_tasks schema")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .context("read scheduled_tasks columns")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collect scheduled_tasks columns")?;
    if !cols.iter().any(|c| c == "bot_id") {
        conn.execute_batch("ALTER TABLE scheduled_tasks ADD COLUMN bot_id TEXT;")
            .context("add scheduled_tasks.bot_id")?;
    }
    let n = conn
        .execute(
            "UPDATE scheduled_tasks SET bot_id = ?1 WHERE bot_id IS NULL OR bot_id = ''",
            rusqlite::params![crate::platform::DEFAULT_BOT_ID],
        )
        .context("backfill scheduled_tasks.bot_id")?;
    if n > 0 {
        info!(
            "Assigned {n} scheduled task(s) with no bot_id to the default bot ({})",
            crate::platform::DEFAULT_BOT_ID
        );
    }
    Ok(n)
}

/// ADR-0022 option C: add `timezone` column and backfill NULL rows only.
/// Recurring → UTC; one-shot → system local (ignores config override).
/// Idempotent. Fire times must not change.
pub fn migrate_schedule_timezones(conn: &Connection) -> Result<()> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(scheduled_tasks)")
        .context("scheduled_tasks schema")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .context("read scheduled_tasks columns")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collect scheduled_tasks columns")?;
    if !cols.iter().any(|c| c == "timezone") {
        conn.execute_batch("ALTER TABLE scheduled_tasks ADD COLUMN timezone TEXT;")
            .context("add scheduled_tasks.timezone")?;
    }

    let system_tz = crate::scheduler::timezone::detect_system_tz().unwrap_or(chrono_tz::UTC);
    let system_name = system_tz.name().to_string();

    // Warn if we fell back to UTC while chrono::Local may not be UTC.
    let local_offset = chrono::Local::now().offset().local_minus_utc();
    if system_tz == chrono_tz::UTC && local_offset != 0 {
        let mut stmt = conn
            .prepare(
                "SELECT id, description FROM scheduled_tasks
                 WHERE (timezone IS NULL OR timezone = '')
                   AND trigger_type = 'one_shot'
                   AND trigger_value NOT LIKE '%Z'
                   AND trigger_value NOT LIKE '%+%'
                   AND trigger_value NOT LIKE '%-%-%T%:%:%-%'",
            )
            .ok();
        if let Some(ref mut stmt) = stmt {
            let rows: Vec<(String, String)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .ok()
                .and_then(|m| m.collect::<rusqlite::Result<Vec<_>>>().ok())
                .unwrap_or_default();
            for (id, desc) in rows {
                tracing::warn!(
                    "Could not resolve system IANA timezone while migrating one-shot task {id} ({desc}); stamped UTC — verify fire time in the portal"
                );
            }
        }
    }

    let recurring_n = conn
        .execute(
            "UPDATE scheduled_tasks SET timezone = 'UTC'
             WHERE (timezone IS NULL OR timezone = '') AND trigger_type = 'recurring'",
            [],
        )
        .context("backfill recurring timezone")?;
    if recurring_n > 0 {
        info!(
            "Assigned timezone UTC to {recurring_n} existing recurring task(s); edit a task in the portal to change it."
        );
    }

    // Count naive vs absolute one-shots before update
    let mut naive_n = 0usize;
    let mut abs_n = 0usize;
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, trigger_value FROM scheduled_tasks
                 WHERE (timezone IS NULL OR timezone = '') AND trigger_type = 'one_shot'",
            )
            .context("select one-shot for tz migrate")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (_id, tv) in &rows {
            if chrono::DateTime::parse_from_rfc3339(tv).is_ok() {
                abs_n += 1;
            } else {
                naive_n += 1;
            }
        }
    }

    let one_shot_n = conn
        .execute(
            "UPDATE scheduled_tasks SET timezone = ?1
             WHERE (timezone IS NULL OR timezone = '') AND trigger_type = 'one_shot'",
            rusqlite::params![system_name],
        )
        .context("backfill one-shot timezone")?;
    if one_shot_n > 0 {
        info!(
            "Assigned timezone {system_name} to {one_shot_n} existing one-shot task(s) ({naive_n} naive, {abs_n} absolute)."
        );
    }

    // Any remaining NULL (unknown trigger_type) → system local
    let _ = conn.execute(
        "UPDATE scheduled_tasks SET timezone = ?1 WHERE timezone IS NULL OR timezone = ''",
        rusqlite::params![system_name],
    );

    Ok(())
}

/// #333: `expected_artifact` + `artifact_grace_secs`. Idempotent.
/// Existing rows stay NULL / 900 so completion stays on the compat path
/// until an operator sets a glob. This does not backfill live task globs.
pub fn migrate_schedule_artifact_columns(conn: &Connection) -> Result<()> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(scheduled_tasks)")
        .context("scheduled_tasks schema")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .context("read scheduled_tasks columns")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collect scheduled_tasks columns")?;
    if !cols.iter().any(|c| c == "expected_artifact") {
        conn.execute_batch("ALTER TABLE scheduled_tasks ADD COLUMN expected_artifact TEXT;")
            .context("add scheduled_tasks.expected_artifact")?;
    }
    if !cols.iter().any(|c| c == "artifact_grace_secs") {
        conn.execute_batch(
            "ALTER TABLE scheduled_tasks ADD COLUMN artifact_grace_secs INTEGER NOT NULL DEFAULT 900;",
        )
        .context("add scheduled_tasks.artifact_grace_secs")?;
    }
    Ok(())
}

/// #154: with no `default` bot configured, `bot_id = 'default'` rows have no
/// owner and never send. Move them to the shim bot. Returns rows moved.
pub fn adopt_default_schedules(
    conn: &Connection,
    bots: &[crate::config::BotConfig],
) -> Result<usize> {
    let default = crate::platform::DEFAULT_BOT_ID;
    if bots.is_empty()
        || bots
            .iter()
            .any(|b| crate::platform::normalize_bot_id(&b.id) == default)
    {
        return Ok(0);
    }
    let shim = crate::platform::normalize_bot_id(&crate::config::Config::shim_bot(bots).id);
    conn.execute(
        "UPDATE scheduled_tasks SET bot_id = ?1 WHERE bot_id = ?2",
        rusqlite::params![shim, default],
    )
    .context("move default scheduled tasks to shim bot")
}

/// Rows written by a portal web-chat turn (#163) carry a non-numeric
/// chat_id that Telegram can never deliver to. Hand them to the shim
/// bot's owner DM. Returns how many rows moved.
pub fn adopt_web_schedules(conn: &Connection, bots: &[crate::config::BotConfig]) -> Result<usize> {
    if bots.is_empty() {
        return Ok(0);
    }
    let shim = crate::config::Config::shim_bot(bots);
    let Some(owner) = shim.allowed_user_ids.first() else {
        return Ok(0);
    };
    conn.execute(
        "UPDATE scheduled_tasks SET bot_id = ?1, user_id = ?2, chat_id = ?2
         WHERE chat_id = '' OR chat_id GLOB '*[^0-9-]*'",
        rusqlite::params![
            crate::platform::normalize_bot_id(&shim.id),
            owner.to_string()
        ],
    )
    .context("move web-chat scheduled tasks to shim bot owner")
}

/// Telegram (or any) handle for the bot that owns the run.
/// Never falls back to a different bot.
pub fn owning_bot<'a, T>(
    owner_bot_id: &str,
    bots: &'a std::collections::HashMap<String, T>,
) -> Option<&'a T> {
    bots.get(crate::platform::normalize_bot_id(owner_bot_id))
}

/// UTC instant written to `scheduled_tasks.next_run_at`. Naive on purpose:
/// the column has no offset, and readers treat this form as UTC.
pub fn format_next_run_instant(next: DateTime<Utc>) -> String {
    next.format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// Parse a stored `next_run_at`. Naive timestamps are UTC — the same clock
/// [`format_next_run_instant`] writes — not the task's wall time. Offset
/// forms (`Z`, `+08:00`) are accepted so a legacy value still compares.
pub fn parse_stored_next_run_at(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc())
}

/// Recompute `next_run_at` for every active recurring row from its own cron
/// and timezone (#335). Paused, one-shot, and deleted rows are left alone.
/// An unparseable cron is a drift warning only: the row stays `active`.
/// Idempotent. Returns how many rows changed.
pub fn backfill_active_recurring_next_run_at(
    conn: &Connection,
    now: DateTime<Utc>,
) -> Result<usize> {
    let tasks = {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {SCHEDULED_TASK_COLUMNS} FROM scheduled_tasks
                 WHERE status = 'active' AND deleted_at IS NULL AND trigger_type = 'recurring'"
            ))
            .context("Failed to prepare next_run_at backfill")?;
        let rows = stmt
            .query_map([], row_to_scheduled_task)
            .context("Failed to query recurring tasks for next_run_at backfill")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to read recurring tasks for next_run_at backfill")?
    };
    let mut updated = 0usize;
    for task in tasks {
        let Some(next) = compute_next_run_at(&task, now) else {
            warn!(
                "next_run_at drift: task {} ({}) cron '{}' timezone '{}' could not be recomputed; left unchanged and not treated as stopped",
                task.id, task.description, task.trigger_value, task.timezone
            );
            continue;
        };
        let formatted = format_next_run_instant(next);
        if task.next_run_at.as_deref() == Some(formatted.as_str()) {
            continue;
        }
        conn.execute(
            "UPDATE scheduled_tasks SET next_run_at = ?1 WHERE id = ?2",
            rusqlite::params![formatted, task.id],
        )
        .with_context(|| format!("Failed to backfill next_run_at for {}", task.id))?;
        updated += 1;
    }
    if updated > 0 {
        info!("Recomputed next_run_at for {updated} active recurring task(s)");
    }
    Ok(updated)
}

/// Next cron fire strictly after `after` for a 6-field expression
/// (sec min hour day month weekday) — uses [`crate::agent::parse_scheduler_cron`]
/// so the value we persist as `next_run_at` matches what the live job will
/// actually do.
///
/// Returns `None` for an unparseable expression (callers treat that as
/// "no known next run" rather than failing).
pub fn next_cron_occurrence(expr: &str, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    // Legacy UTC helper; prefer [`crate::scheduler::timezone::next_fire`].
    crate::scheduler::timezone::next_fire(expr, chrono_tz::UTC, after)
}

/// Compute the authoritative next fire instant for a task as of `after`
/// (issue #111, Part A):
/// - one-shot → its parsed trigger instant (in the past once it has fired,
///   which is honest — a fired one-shot is retired separately);
/// - recurring → the next cron occurrence strictly after `after`;
/// - anything else → `None`.
pub fn compute_next_run_at(task: &ScheduledTask, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let tz = crate::scheduler::timezone::parse_task_tz(&task.timezone).ok()?;
    match task.trigger_type.as_str() {
        "one_shot" => crate::agent::parse_one_shot_target(&task.trigger_value, tz).ok(),
        "recurring" => crate::scheduler::timezone::next_fire(&task.trigger_value, tz, after),
        _ => None,
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ScheduledTask {
    pub id: String,
    pub scheduler_job_id: Option<String>,
    pub user_id: String,
    pub chat_id: String,
    pub platform: String,
    pub trigger_type: String,
    pub trigger_value: String,
    pub prompt: String,
    pub description: String,
    pub status: String,
    pub created_at: String,
    pub next_run_at: Option<String>,
    /// Soft-delete stamp (T3 / ADR-0011a R6). `None` = live row. A portal
    /// DELETE sets this instead of removing the row, so run history and the
    /// definition survive as evidence.
    pub deleted_at: Option<String>,
    /// `[[bots]]` id that owns this schedule. Required. Old rows are migrated
    /// to [`crate::platform::DEFAULT_BOT_ID`]; new rows must set it explicitly.
    pub bot_id: String,
    /// IANA timezone for this task (ADR-0022). Always set on new rows.
    pub timezone: String,
    /// Glob (relative to the RustFox home, or absolute with a literal
    /// directory prefix). `None` keeps the pre-#333 completion path.
    pub expected_artifact: Option<String>,
    /// Lookback for a matching file's mtime. Default 900. The checker never
    /// uses a window tighter than 300s (#333).
    pub artifact_grace_secs: i64,
}

const SCHEDULED_TASK_COLUMNS: &str =
    "id, scheduler_job_id, user_id, chat_id, platform, trigger_type, \
     trigger_value, prompt, description, status, created_at, next_run_at, deleted_at, \
     bot_id, timezone, expected_artifact, artifact_grace_secs";

fn row_to_scheduled_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledTask> {
    let expected_raw: Option<String> = row.get(15)?;
    let expected_artifact = expected_raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let grace: Option<i64> = row.get(16)?;
    Ok(ScheduledTask {
        id: row.get(0)?,
        scheduler_job_id: row.get(1)?,
        user_id: row.get(2)?,
        chat_id: row.get(3)?,
        platform: row.get(4)?,
        trigger_type: row.get(5)?,
        trigger_value: row.get(6)?,
        prompt: row.get(7)?,
        description: row.get(8)?,
        status: row.get(9)?,
        created_at: row.get(10)?,
        next_run_at: row.get(11)?,
        deleted_at: row.get(12)?,
        bot_id: row.get(13)?,
        timezone: row
            .get::<_, Option<String>>(14)?
            .unwrap_or_else(|| "UTC".into()),
        expected_artifact,
        artifact_grace_secs: grace
            .unwrap_or(crate::scheduler::completion::DEFAULT_ARTIFACT_GRACE_SECS),
    })
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ScheduledTaskRun {
    pub id: String,
    pub task_id: String,
    pub run_at: String,
    pub response: Option<String>,
    pub error: Option<String>,
    pub status: String,
    pub created_at: String,
}

#[derive(Clone)]
#[allow(dead_code)]
pub struct ScheduledTaskStore {
    conn: Arc<Mutex<Connection>>,
}

#[allow(dead_code)]
impl ScheduledTaskStore {
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self { conn }
    }

    pub fn connection(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.conn)
    }

    /// See [`adopt_default_schedules`].
    pub async fn adopt_default_schedules(
        &self,
        bots: &[crate::config::BotConfig],
    ) -> Result<usize> {
        adopt_default_schedules(&*self.conn.lock().await, bots)
    }

    /// See [`adopt_web_schedules`].
    pub async fn adopt_web_schedules(&self, bots: &[crate::config::BotConfig]) -> Result<usize> {
        adopt_web_schedules(&*self.conn.lock().await, bots)
    }

    pub async fn create(&self, task: &ScheduledTask) -> Result<()> {
        if task.bot_id.trim().is_empty() {
            anyhow::bail!("scheduled task requires bot_id");
        }
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO scheduled_tasks
             (id, scheduler_job_id, user_id, chat_id, platform, trigger_type,
              trigger_value, prompt, description, status, created_at, next_run_at,
              deleted_at, bot_id, timezone, expected_artifact, artifact_grace_secs)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            rusqlite::params![
                task.id,
                task.scheduler_job_id,
                task.user_id,
                task.chat_id,
                task.platform,
                task.trigger_type,
                task.trigger_value,
                task.prompt,
                task.description,
                task.status,
                task.created_at,
                task.next_run_at,
                task.deleted_at,
                task.bot_id,
                task.timezone,
                task.expected_artifact,
                task.artifact_grace_secs,
            ],
        )
        .context("Failed to insert scheduled task")?;
        Ok(())
    }

    pub async fn list_active_for_user(&self, user_id: &str) -> Result<Vec<ScheduledTask>> {
        let conn = self.conn.lock().await;
        self.query_tasks(
            &conn,
            "WHERE user_id = ?1 AND status = 'active' AND deleted_at IS NULL",
            rusqlite::params![user_id],
        )
    }

    /// Owner-scoped listing that survives the *composite* run-scoped id used
    /// when a scheduled task executes itself (`user_id = "{owner}:{task_id}"`,
    /// see `Agent::build_fire_closure`).
    ///
    /// The naive `list_active_for_user` scopes on a literal `user_id`, so a
    /// scheduled run's self-listing matches nothing (it searches for
    /// `"owner:task_id"`) while a portal-created task is keyed on a different
    /// id entirely (`"web"` vs the Telegram owner). This predicate matches:
    ///
    /// 1. the row whose `id` equals the queried composite task id (the task
    ///    listing itself — `sankey` is `` when the caller passed a base id);
    /// 2. every row whose owner is the base id (covers a scheduled run asking
    ///    for its siblings, and the plain Telegram caller);
    /// 3. every row whose owner is the portal identity (`"web"…`) or an
    ///    owner-less/system identity (`"system"`, `__system…`) — the "bot-wide
    ///    view" that management tools need.
    ///
    /// A telegram owner that merely *starts with* `"web"` (e.g. `"webmaster"`)
    /// does not match (3) because the predicate anchors at the prefix.
    pub async fn list_active_for_owner_scope(
        &self,
        queried_user_id: &str,
    ) -> Result<Vec<ScheduledTask>> {
        // A scheduled run carries "{owner}:{task_id}", so enumerating it from
        // inside its own task must still resolve back to the owner's rows and
        // to the task itself.
        let (base_owner, composite_task_id) = match queried_user_id.split_once(':') {
            Some((owner, task_id)) => (owner, task_id),
            None => (queried_user_id, ""),
        };
        let conn = self.conn.lock().await;
        self.query_tasks(
            &conn,
            "WHERE status = 'active' AND deleted_at IS NULL
               AND ( id = ?1
                     OR user_id = ?2
                     OR substr(user_id, 1, 6) = 'web'
                     OR substr(user_id, 1, 6) = 'system'
                     OR substr(user_id, 1, 8) = ?3 )",
            rusqlite::params![composite_task_id, base_owner, SYSTEM_USER_PREFIX],
        )
    }

    pub async fn list_all_active(&self) -> Result<Vec<ScheduledTask>> {
        let conn = self.conn.lock().await;
        self.query_tasks(
            &conn,
            "WHERE status = 'active' AND deleted_at IS NULL",
            rusqlite::params![],
        )
    }

    /// Active + paused tasks for every bot. The portal Tasks page filters this
    /// to configured bots (#417). Per-bot commands keep [`Self::list_browsable_for_bot`].
    pub async fn list_browsable(&self) -> Result<Vec<ScheduledTask>> {
        let conn = self.conn.lock().await;
        self.query_tasks(
            &conn,
            "WHERE status IN ('active', 'paused') AND deleted_at IS NULL",
            rusqlite::params![],
        )
    }

    /// Active + paused tasks — what a single bot's chat should show so a
    /// paused task can be re-enabled instead of vanishing.
    /// Command listing: only this bot's active and paused rows.
    pub async fn list_browsable_for_bot(&self, bot_id: &str) -> Result<Vec<ScheduledTask>> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;
        self.query_tasks(
            &conn,
            "WHERE status IN ('active', 'paused') AND deleted_at IS NULL AND bot_id = ?1",
            rusqlite::params![bot_id],
        )
    }

    /// Active rows for one bot. Commands use this; there is no cross-bot list.
    pub async fn list_active_for_bot(&self, bot_id: &str) -> Result<Vec<ScheduledTask>> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;
        self.query_tasks(
            &conn,
            "WHERE status = 'active' AND deleted_at IS NULL AND bot_id = ?1",
            rusqlite::params![bot_id],
        )
    }

    pub async fn set_status(&self, id: &str, status: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE scheduled_tasks SET status = ?1 WHERE id = ?2",
            rusqlite::params![status, id],
        )
        .context("Failed to update task status")?;
        Ok(())
    }

    /// Store the bot that will deliver this task (#417). Returns rows affected.
    pub async fn update_bot_id(&self, id: &str, bot_id: &str) -> Result<usize> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE scheduled_tasks SET bot_id = ?1 WHERE id = ?2 AND deleted_at IS NULL",
                rusqlite::params![bot_id, id],
            )
            .context("Failed to update task bot_id")?;
        Ok(n)
    }

    pub async fn update_scheduler_job_id(&self, id: &str, job_id: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE scheduled_tasks SET scheduler_job_id = ?1 WHERE id = ?2",
            rusqlite::params![job_id, id],
        )
        .context("Failed to update scheduler_job_id")?;
        Ok(())
    }

    pub async fn get_by_id(&self, id: &str) -> Result<Option<ScheduledTask>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {SCHEDULED_TASK_COLUMNS} FROM scheduled_tasks WHERE id = ?1"
            ))
            .context("Failed to prepare get_by_id query")?;
        let mut rows = stmt
            .query_map(rusqlite::params![id], row_to_scheduled_task)
            .context("Failed to query task by id")?;
        match rows.next() {
            Some(Ok(task)) => Ok(Some(task)),
            Some(Err(e)) => Err(e).context("Failed to deserialize task"),
            None => Ok(None),
        }
    }

    /// ADR-0021 restore heal: pad a legacy 5-field recurring cron with
    /// seconds `0`, in place and in the DB. `Err` means the stored cron is
    /// invalid and the caller must leave the row unarmed. A failed DB write
    /// only warns — the in-memory value is still normalised so the job arms.
    pub async fn normalize_stored_cron(&self, task: &mut ScheduledTask) -> Result<()> {
        if task.trigger_type != "recurring" {
            return Ok(());
        }
        let n = crate::agent::normalize_cron_expr(&task.trigger_value)?;
        if n != task.trigger_value {
            tracing::info!(
                "Normalised 5-field cron for task {}: '{}' → '{}'",
                task.id,
                task.trigger_value,
                n
            );
            if let Err(e) = self
                .update_task_fields(&task.id, None, Some(&n), None, None, None)
                .await
            {
                tracing::warn!("Could not persist normalised cron for {}: {e}", task.id);
            }
            task.trigger_value = n;
        }
        Ok(())
    }

    /// Partial update for the portal task editor (T3). `None` arguments are
    /// left untouched (COALESCE); `next_run = Some(x)` writes `x` (which may
    /// be NULL to clear it for recurring edits). Returns rows affected
    /// (0 = id not found or already soft-deleted).
    pub async fn update_task_fields(
        &self,
        id: &str,
        prompt: Option<&str>,
        trigger_value: Option<&str>,
        description: Option<&str>,
        next_run: Option<Option<&str>>,
        timezone: Option<&str>,
    ) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE scheduled_tasks
                 SET prompt        = COALESCE(?1, prompt),
                     trigger_value = COALESCE(?2, trigger_value),
                     description   = COALESCE(?3, description),
                     next_run_at   = CASE WHEN ?4 THEN ?5 ELSE next_run_at END,
                     timezone      = COALESCE(?6, timezone)
                 WHERE id = ?7 AND deleted_at IS NULL",
                rusqlite::params![
                    prompt,
                    trigger_value,
                    description,
                    next_run.is_some(),
                    next_run.flatten(),
                    timezone,
                    id
                ],
            )
            .context("Failed to update task fields")?;
        Ok(n)
    }

    /// Set or clear the completion glob and/or its grace window (#333).
    /// `expected_artifact`: `None` leaves the column, `Some(None)` clears it,
    /// `Some(Some(glob))` stores it. `grace_secs`: `None` leaves the column.
    pub async fn update_artifact_expectation(
        &self,
        id: &str,
        expected_artifact: Option<Option<&str>>,
        grace_secs: Option<i64>,
    ) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE scheduled_tasks
                 SET expected_artifact = CASE WHEN ?1 THEN ?2 ELSE expected_artifact END,
                     artifact_grace_secs = CASE WHEN ?3 THEN ?4 ELSE artifact_grace_secs END
                 WHERE id = ?5 AND deleted_at IS NULL",
                rusqlite::params![
                    expected_artifact.is_some(),
                    expected_artifact.flatten(),
                    grace_secs.is_some(),
                    grace_secs,
                    id
                ],
            )
            .context("Failed to update artifact expectation")?;
        Ok(n)
    }

    /// Soft delete (T3 / ADR-0011a R6): stamp `deleted_at`, keep the row and
    /// its entire `scheduled_task_runs` history. Returns rows affected.
    pub async fn soft_delete(&self, id: &str) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE scheduled_tasks SET deleted_at = datetime('now'), status = 'cancelled'
                 WHERE id = ?1 AND deleted_at IS NULL",
                rusqlite::params![id],
            )
            .context("Failed to soft-delete task")?;
        Ok(n)
    }

    /// Retire a successfully-fired one-shot task (issue #109, related
    /// observation). Without this, a one-shot that ran stays `active` forever,
    /// inflating listings and risking mis-restore. Idempotent and a no-op for
    /// recurring rows: returns `true` only when an active one-shot row was
    /// actually transitioned to `completed`.
    pub async fn retire_completed_one_shot(&self, id: &str, trigger_type: &str) -> Result<bool> {
        if trigger_type != "one_shot" {
            return Ok(false);
        }
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE scheduled_tasks SET status = 'completed'
                 WHERE id = ?1 AND status = 'active' AND trigger_type = 'one_shot'",
                rusqlite::params![id],
            )
            .context("Failed to retire one-shot task")?;
        Ok(n > 0)
    }

    pub async fn update_next_run_at(&self, id: &str, next_run_at: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE scheduled_tasks SET next_run_at = ?1 WHERE id = ?2",
            rusqlite::params![next_run_at, id],
        )
        .context("Failed to update next_run_at")?;
        Ok(())
    }

    /// Recompute and persist `next_run_at` for `id` from its own trigger and
    /// the current time (issue #111, Part A). Called on every arm so the stored
    /// value is the true next fire instant, not the raw cron string / NULL that
    /// one of the create paths used to write. Idempotent; no-op when the trigger
    /// is unparseable (leaves the previous value in place rather than lying).
    pub async fn refresh_next_run_at(&self, id: &str) -> Result<()> {
        let Some(task) = self.get_by_id(id).await? else {
            return Ok(());
        };
        let Some(next) = compute_next_run_at(&task, Utc::now()) else {
            return Ok(());
        };
        self.update_next_run_at(id, &format_next_run_instant(next))
            .await
    }

    /// After a recurring fire's run row is finalized (#335), persist the
    /// following occurrence. `fired_at` is the tick the scheduler armed, not
    /// wall-clock `now`: the timer often runs ~1s early, and `now` then names
    /// the tick that just fired.
    ///
    /// Uses this task's cron and timezone. Does not move the column backwards
    /// (an older overlapping run must not clobber a later fire). One-shots,
    /// paused, and deleted rows are left unchanged. An unparseable cron warns
    /// and does not change `status`.
    pub async fn advance_next_run_after_fire(
        &self,
        id: &str,
        fired_at: DateTime<Utc>,
    ) -> Result<()> {
        let Some(task) = self.get_by_id(id).await? else {
            return Ok(());
        };
        if task.trigger_type != "recurring" || task.deleted_at.is_some() || task.status != "active"
        {
            return Ok(());
        }
        let Some(next) = compute_next_run_at(&task, fired_at) else {
            warn!(
                "next_run_at drift: task {} ({}) cron '{}' timezone '{}' could not be advanced after fire; left unchanged and not treated as stopped",
                task.id, task.description, task.trigger_value, task.timezone
            );
            return Ok(());
        };
        if let Some(existing) = task
            .next_run_at
            .as_deref()
            .and_then(parse_stored_next_run_at)
        {
            if existing >= next {
                return Ok(());
            }
        }
        self.update_next_run_at(id, &format_next_run_instant(next))
            .await
    }

    /// See [`backfill_active_recurring_next_run_at`].
    pub async fn backfill_active_recurring_next_run_at(&self, now: DateTime<Utc>) -> Result<usize> {
        let conn = self.conn.lock().await;
        backfill_active_recurring_next_run_at(&conn, now)
    }

    pub async fn insert_run(
        &self,
        id: &str,
        task_id: &str,
        run_at: &str,
        response: Option<&str>,
        error: Option<&str>,
        status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO scheduled_task_runs (id, task_id, run_at, response, error, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, task_id, run_at, response, error, status],
        )
        .context("Failed to insert scheduled task run")?;
        Ok(())
    }

    pub async fn update_run(
        &self,
        id: &str,
        response: Option<&str>,
        error: Option<&str>,
        status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE scheduled_task_runs SET response = ?1, error = ?2, status = ?3 WHERE id = ?4",
            rusqlite::params![response, error, status, id],
        )
        .context("Failed to update scheduled task run")?;
        Ok(())
    }

    /// True when this task has a `running` audit row.
    pub async fn has_running_for_task(&self, task_id: &str) -> Result<bool> {
        self.running_count(task_id, None).await.map(|n| n > 0)
    }

    /// True when some `running` row other than `this_run_id` exists.
    pub async fn has_other_running(&self, task_id: &str, this_run_id: &str) -> Result<bool> {
        self.running_count(task_id, Some(this_run_id))
            .await
            .map(|n| n > 0)
    }

    async fn running_count(&self, task_id: &str, except_run: Option<&str>) -> Result<i64> {
        let conn = self.conn.lock().await;
        let n = if let Some(except) = except_run {
            conn.query_row(
                "SELECT COUNT(*) FROM scheduled_task_runs
                 WHERE task_id = ?1 AND status = 'running' AND id != ?2",
                rusqlite::params![task_id, except],
                |row| row.get(0),
            )
        } else {
            conn.query_row(
                "SELECT COUNT(*) FROM scheduled_task_runs
                 WHERE task_id = ?1 AND status = 'running'",
                rusqlite::params![task_id],
                |row| row.get(0),
            )
        }
        .context("count running scheduled_task_runs")?;
        Ok(n)
    }

    /// ADR-0024 startup reconcile: every `running` row → `failed`.
    /// Local single-process: no live cross-process run to preserve.
    pub async fn fail_all_running(&self, reason: &str) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE scheduled_task_runs SET status = 'failed', error = ?1 WHERE status = 'running'",
                rusqlite::params![reason],
            )
            .context("Failed to reconcile running scheduled_task_runs")?;
        Ok(n)
    }

    /// ADR-0024 stale-run watchdog: `running` rows older than `timeout_secs`
    /// → `failed`. Returns the rows flipped (for owner warnings).
    pub async fn fail_stale_running(
        &self,
        timeout_secs: u64,
        reason: &str,
    ) -> Result<Vec<ScheduledTaskRun>> {
        let conn = self.conn.lock().await;
        let age = format!("-{timeout_secs} seconds");
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, run_at, response, error, status, created_at
                 FROM scheduled_task_runs
                 WHERE status = 'running'
                   AND created_at <= datetime('now', ?1)",
            )
            .context("Failed to prepare stale-running query")?;
        let stale = stmt
            .query_map(rusqlite::params![age], |row| {
                Ok(ScheduledTaskRun {
                    id: row.get(0)?,
                    task_id: row.get(1)?,
                    run_at: row.get(2)?,
                    response: row.get(3)?,
                    error: row.get(4)?,
                    status: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })
            .context("Failed to map stale-running rows")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to collect stale-running rows")?;
        drop(stmt);

        let mut flipped = Vec::with_capacity(stale.len());
        for row in stale {
            let n = conn
                .execute(
                    "UPDATE scheduled_task_runs
                     SET status = 'failed', error = ?1
                     WHERE id = ?2 AND status = 'running'",
                    rusqlite::params![reason, row.id],
                )
                .context("Failed to fail stale running row")?;
            if n > 0 {
                flipped.push(ScheduledTaskRun {
                    status: "failed".to_string(),
                    error: Some(reason.to_string()),
                    ..row
                });
            }
        }
        Ok(flipped)
    }

    pub async fn get_task_runs(
        &self,
        task_id: &str,
        limit: usize,
    ) -> Result<Vec<ScheduledTaskRun>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, run_at, response, error, status, created_at
                 FROM scheduled_task_runs
                 WHERE task_id = ?1
                 ORDER BY run_at DESC
                 LIMIT ?2",
            )
            .context("Failed to prepare get_task_runs query")?;
        let runs = stmt
            .query_map(rusqlite::params![task_id, limit as i64], |row| {
                Ok(ScheduledTaskRun {
                    id: row.get(0)?,
                    task_id: row.get(1)?,
                    run_at: row.get(2)?,
                    response: row.get(3)?,
                    error: row.get(4)?,
                    status: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })
            .context("Failed to map rows")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to collect rows")?;
        Ok(runs)
    }

    // Private helper — executes SELECT with a WHERE clause fragment.
    // Takes &Connection directly (caller already holds the lock).
    fn query_tasks(
        &self,
        conn: &Connection,
        where_clause: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<ScheduledTask>> {
        let sql = format!(
            "SELECT {SCHEDULED_TASK_COLUMNS} FROM scheduled_tasks {where_clause} ORDER BY created_at ASC"
        );
        let mut stmt = conn.prepare(&sql).context("Failed to prepare query")?;
        let tasks = stmt
            .query_map(params, row_to_scheduled_task)
            .context("Failed to map rows")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to collect rows")?;
        Ok(tasks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryStore;

    fn make_task(id: &str, user_id: &str, trigger_type: &str) -> ScheduledTask {
        ScheduledTask {
            id: id.to_string(),
            scheduler_job_id: None,
            user_id: user_id.to_string(),
            chat_id: "123456".to_string(),
            platform: "telegram".to_string(),
            trigger_type: trigger_type.to_string(),
            trigger_value: "2099-01-01T09:00:00".to_string(),
            prompt: "Say hello!".to_string(),
            description: "Test task".to_string(),
            status: "active".to_string(),
            created_at: "2026-01-01T00:00:00".to_string(),
            next_run_at: Some("2099-01-01T09:00:00".to_string()),
            deleted_at: None,
            bot_id: crate::platform::DEFAULT_BOT_ID.to_string(),
            timezone: "UTC".to_string(),
            expected_artifact: None,
            artifact_grace_secs: crate::scheduler::completion::DEFAULT_ARTIFACT_GRACE_SECS,
        }
    }

    #[tokio::test]
    async fn artifact_expectation_roundtrips_and_blank_reads_as_unset() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let mut task = make_task("art", "u", "recurring");
        task.expected_artifact = Some("workspace/newsheet/frontpage-*.jpg".into());
        task.artifact_grace_secs = 300;
        store.create(&task).await.unwrap();
        let got = store.get_by_id("art").await.unwrap().unwrap();
        assert_eq!(
            got.expected_artifact.as_deref(),
            Some("workspace/newsheet/frontpage-*.jpg")
        );
        assert_eq!(got.artifact_grace_secs, 300);

        let mut blank = make_task("blank", "u", "one_shot");
        blank.expected_artifact = Some("   ".into());
        store.create(&blank).await.unwrap();
        let got = store.get_by_id("blank").await.unwrap().unwrap();
        assert!(got.expected_artifact.is_none());
        assert_eq!(
            got.artifact_grace_secs,
            crate::scheduler::completion::DEFAULT_ARTIFACT_GRACE_SECS
        );

        let n = store
            .update_artifact_expectation("art", Some(None), Some(1200))
            .await
            .unwrap();
        assert_eq!(n, 1);
        let got = store.get_by_id("art").await.unwrap().unwrap();
        assert!(got.expected_artifact.is_none());
        assert_eq!(got.artifact_grace_secs, 1200);
    }

    #[test]
    fn migrate_artifact_columns_adds_and_is_idempotent() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_tasks (
                id TEXT PRIMARY KEY,
                timezone TEXT NOT NULL DEFAULT 'UTC'
            );",
        )
        .unwrap();
        migrate_schedule_artifact_columns(&conn).unwrap();
        migrate_schedule_artifact_columns(&conn).unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(scheduled_tasks)").unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(cols.iter().any(|c| c == "expected_artifact"));
        assert!(cols.iter().any(|c| c == "artifact_grace_secs"));
    }

    /// ADR-0021: restore rewrites a 5-field row, leaves a 6-field row alone,
    /// and refuses a 7-field row.
    #[tokio::test]
    async fn normalize_stored_cron_heals_five_skips_six_rejects_seven() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let mut five = make_task("five", "u", "recurring");
        five.trigger_value = "0 9 * * *".into();
        let mut six = make_task("six", "u", "recurring");
        six.trigger_value = "0 0 4 * * *".into();
        let mut seven = make_task("seven", "u", "recurring");
        seven.trigger_value = "0 0 9 * * * 2026".into();
        for t in [&five, &six, &seven] {
            store.create(t).await.unwrap();
        }

        store.normalize_stored_cron(&mut five).await.unwrap();
        assert_eq!(five.trigger_value, "0 0 9 * * *");
        let row = store.get_by_id("five").await.unwrap().unwrap();
        assert_eq!(row.trigger_value, "0 0 9 * * *");

        store.normalize_stored_cron(&mut six).await.unwrap();
        assert_eq!(six.trigger_value, "0 0 4 * * *");

        assert!(store.normalize_stored_cron(&mut seven).await.is_err());
        let row = store.get_by_id("seven").await.unwrap().unwrap();
        assert_eq!(row.trigger_value, "0 0 9 * * * 2026");
    }

    #[tokio::test]
    async fn test_create_and_list() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let task = make_task("task-1", "user-1", "one_shot");
        store.create(&task).await.unwrap();

        let tasks = store.list_active_for_user("user-1").await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "task-1");
    }

    #[tokio::test]
    async fn test_list_only_returns_active() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        store
            .create(&make_task("task-a", "user-2", "one_shot"))
            .await
            .unwrap();
        store
            .create(&make_task("task-b", "user-2", "one_shot"))
            .await
            .unwrap();
        store.set_status("task-b", "cancelled").await.unwrap();

        let tasks = store.list_active_for_user("user-2").await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "task-a");
    }

    #[tokio::test]
    async fn test_list_all_active_excludes_completed() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        store
            .create(&make_task("t1", "user-a", "recurring"))
            .await
            .unwrap();
        store
            .create(&make_task("t2", "user-b", "one_shot"))
            .await
            .unwrap();
        store.set_status("t2", "completed").await.unwrap();

        let all = store.list_all_active().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "t1");
    }

    #[tokio::test]
    async fn test_update_scheduler_job_id() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        store
            .create(&make_task("task-x", "user-3", "one_shot"))
            .await
            .unwrap();
        store
            .update_scheduler_job_id("task-x", "sched-uuid-123")
            .await
            .unwrap();

        let tasks = store.list_all_active().await.unwrap();
        assert_eq!(tasks[0].scheduler_job_id.as_deref(), Some("sched-uuid-123"));
    }

    // ---- Regression: issue #111, Part A (next_run_at reflects true fire) ----

    /// A recurring cron trigger yields a concrete, *future* instant — never the
    /// raw expression string the Telegram tool used to store.
    #[tokio::test]
    async fn refresh_next_run_at_computes_real_cron_instant() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let mut task = make_task("rec", "80180742", "recurring");
        task.trigger_value = "0 0 4 * * *".to_string(); // 04:00:00 daily
        task.next_run_at = Some("0 0 4 * * *".to_string()); // legacy: raw expr
        store.create(&task).await.unwrap();

        store.refresh_next_run_at("rec").await.unwrap();

        let stored = store.get_by_id("rec").await.unwrap().unwrap();
        let val = stored.next_run_at.expect("next_run_at must be set");
        assert_ne!(val, "0 0 4 * * *", "raw cron string must not survive");
        let parsed = chrono::NaiveDateTime::parse_from_str(&val, "%Y-%m-%dT%H:%M:%S")
            .expect("next_run_at must be a timestamp");
        assert!(
            parsed.and_utc() > chrono::Utc::now(),
            "recurring next_run_at must be in the future, got {parsed}"
        );
    }

    /// An armed one-shot records its exact trigger instant.
    #[tokio::test]
    async fn refresh_next_run_at_for_one_shot_is_trigger_instant() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let mut task = make_task("os", "u", "one_shot");
        task.trigger_value = "2099-01-01T09:00:00".to_string();
        task.next_run_at = None;
        store.create(&task).await.unwrap();

        store.refresh_next_run_at("os").await.unwrap();

        let stored = store.get_by_id("os").await.unwrap().unwrap();
        // Naive local parsed then converted to UTC; just assert it round-trips
        // to the same wall-clock instant the trigger names.
        let val = stored.next_run_at.expect("one-shot next_run_at set");
        // Naive local 2099-01-01T09:00:00 (HKT) converts to 2099-01-01T01:00:00Z;
        // the date component is stable across the tz conversion.
        assert!(val.starts_with("2099-01-01"), "unexpected: {val}");
        chrono::NaiveDateTime::parse_from_str(&val, "%Y-%m-%dT%H:%M:%S")
            .expect("one-shot next_run_at must be a timestamp");
    }

    #[test]
    fn next_cron_occurrence_is_strictly_after_reference() {
        let after = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let next = next_cron_occurrence("0 0 4 * * *", after).expect("daily cron has a next");
        assert!(next > after, "next occurrence must be after the reference");
        assert_eq!(next.date_naive(), after.date_naive()); // 04:00 same day
    }

    #[test]
    fn next_cron_occurrence_none_for_garbage() {
        let after = chrono::Utc::now();
        assert!(next_cron_occurrence("not a cron", after).is_none());
    }

    /// Pin croner 4 migration behaviour: 6-field next occurrence stays the
    /// same as croner 2.x, and 5-field expressions still fail to parse
    /// (Seconds::Required), matching the old with_seconds_required() gate.
    #[test]
    fn next_cron_occurrence_pins_6_field_and_rejects_5_field() {
        let after = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // 6-field daily 04:00 → same day 04:00:00Z
        let next = next_cron_occurrence("0 0 4 * * *", after).expect("6-field");
        assert_eq!(next.to_rfc3339(), "2026-01-01T04:00:00+00:00");
        // 6-field weekday morning → first Monday 09:00 after Thu 2026-01-01
        let next_mon = next_cron_occurrence("0 0 9 * * MON", after).expect("weekday");
        assert_eq!(next_mon.to_rfc3339(), "2026-01-05T09:00:00+00:00");
        // Raw 5-field must not parse under Seconds::Required ...
        assert!(next_cron_occurrence("0 9 * * *", after).is_none());
        // ... but ADR-0021 normalisation pads it to the next 09:00:00 UTC.
        let padded = crate::agent::normalize_cron_expr("0 9 * * *").unwrap();
        assert_eq!(padded, "0 0 9 * * *");
        let next_9 = next_cron_occurrence(&padded, after).expect("padded");
        assert_eq!(next_9.to_rfc3339(), "2026-01-01T09:00:00+00:00");
        // Sloppy step form tokio-cron-scheduler documents (`1/10`) still works
        let next_sloppy = next_cron_occurrence("0 1/10 * * * *", after).expect("sloppy step");
        assert_eq!(next_sloppy.to_rfc3339(), "2026-01-01T00:01:00+00:00");
    }

    /// The core #111-Part-A property: each fire advances `next_run_at` to the
    /// following occurrence. Deterministic (no wall clock): feeding the previous
    /// next-run back in must yield a strictly later instant.
    #[test]
    fn compute_next_run_at_advances_on_each_fire() {
        let mut task = make_task("rec", "u", "recurring");
        task.trigger_value = "0 0 4 * * *".to_string();
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let first = compute_next_run_at(&task, t0).expect("first next");
        let second = compute_next_run_at(&task, first).expect("second next");
        assert!(first > t0);
        assert!(second > first, "next_run_at must advance after each fire");
        assert_eq!(
            (second - first).num_days(),
            1,
            "daily cron advances by a day"
        );
    }

    /// #335: a cron fire's completion must persist the *following* occurrence
    /// in the task's own timezone. The live timer often stamps the run ~1s
    /// before the tick; using that wall clock stores the tick that just
    /// fired and the column stays stale.
    #[tokio::test]
    async fn cron_fire_completion_writes_next_run_at_using_task_timezone() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let mut task = make_task("hkt-daily", "user", "recurring");
        task.trigger_value = "0 0 9 * * *".to_string();
        task.timezone = "Asia/Hong_Kong".to_string();
        // Write-once arm left the 09:00 HKT tick (01:00Z) behind.
        task.next_run_at = Some("2026-10-30T01:00:00".to_string());
        store.create(&task).await.unwrap();

        store
            .insert_run(
                "run-1",
                "hkt-daily",
                "2026-10-30T00:59:59",
                None,
                None,
                "running",
            )
            .await
            .unwrap();
        store
            .update_run("run-1", Some("ok"), None, "completed")
            .await
            .unwrap();

        let fired_at = chrono::DateTime::parse_from_rfc3339("2026-10-30T01:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let early = fired_at - chrono::Duration::seconds(1);
        let stuck = compute_next_run_at(&task, early).expect("early wall clock has a next");
        assert_eq!(
            stuck, fired_at,
            "1s before the tick still names this fire, which is why fire-start refresh stays stale"
        );

        store
            .advance_next_run_after_fire("hkt-daily", fired_at)
            .await
            .unwrap();

        let stored = store.get_by_id("hkt-daily").await.unwrap().unwrap();
        assert_eq!(
            stored.next_run_at.as_deref(),
            Some("2026-10-31T01:00:00"),
            "next fire is 09:00 Asia/Hong_Kong the next day, not 09:00 UTC and not the tick that just fired"
        );
        assert_eq!(stored.status, "active");
    }

    /// Same cron text in UTC must not be rewritten onto Hong Kong wall time.
    #[tokio::test]
    async fn advance_next_run_after_fire_keeps_utc_task_on_utc_clock() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let mut task = make_task("utc-daily", "user", "recurring");
        task.trigger_value = "0 0 9 * * *".to_string();
        task.timezone = "UTC".to_string();
        task.next_run_at = Some("2026-10-30T09:00:00".to_string());
        store.create(&task).await.unwrap();

        let fired_at = chrono::DateTime::parse_from_rfc3339("2026-10-30T09:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        store
            .advance_next_run_after_fire("utc-daily", fired_at)
            .await
            .unwrap();

        let stored = store.get_by_id("utc-daily").await.unwrap().unwrap();
        assert_eq!(stored.next_run_at.as_deref(), Some("2026-10-31T09:00:00"));
    }

    /// An older fire must not move `next_run_at` backwards after a later one.
    #[tokio::test]
    async fn advance_next_run_after_fire_does_not_move_backwards() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let mut task = make_task("utc-daily", "user", "recurring");
        task.trigger_value = "0 0 4 * * *".to_string();
        task.timezone = "UTC".to_string();
        task.next_run_at = Some("2026-11-01T04:00:00".to_string());
        store.create(&task).await.unwrap();

        let older = chrono::DateTime::parse_from_rfc3339("2026-10-30T04:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        store
            .advance_next_run_after_fire("utc-daily", older)
            .await
            .unwrap();

        let stored = store.get_by_id("utc-daily").await.unwrap().unwrap();
        assert_eq!(stored.next_run_at.as_deref(), Some("2026-11-01T04:00:00"));
    }

    /// Startup pass: active recurring rows are recomputed; paused, one-shot,
    /// and unparseable rows are left alone and stay active.
    #[tokio::test]
    async fn backfill_recomputes_only_active_recurring_in_each_timezone() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-31T03:07:48Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let mut utc = make_task("utc", "user", "recurring");
        utc.trigger_value = "0 0 4 * * *".to_string();
        utc.timezone = "UTC".to_string();
        utc.next_run_at = Some("2026-10-30T04:00:00".to_string());
        store.create(&utc).await.unwrap();

        let mut hkt = make_task("hkt", "user", "recurring");
        hkt.trigger_value = "0 0 9 * * *".to_string();
        hkt.timezone = "Asia/Hong_Kong".to_string();
        hkt.next_run_at = Some("2026-10-30T01:00:00".to_string());
        store.create(&hkt).await.unwrap();

        let mut paused = make_task("paused", "user", "recurring");
        paused.trigger_value = "0 0 4 * * *".to_string();
        paused.status = "paused".to_string();
        paused.next_run_at = Some("2026-10-01T04:00:00".to_string());
        store.create(&paused).await.unwrap();

        let mut once = make_task("once", "user", "one_shot");
        once.trigger_value = "2027-01-15T02:00:00".to_string();
        once.timezone = "UTC".to_string();
        once.next_run_at = Some("2027-01-15T02:00:00".to_string());
        store.create(&once).await.unwrap();

        let mut bad = make_task("bad", "user", "recurring");
        bad.trigger_value = "not a cron".to_string();
        bad.next_run_at = Some("2026-10-01T00:00:00".to_string());
        store.create(&bad).await.unwrap();

        let n = store
            .backfill_active_recurring_next_run_at(now)
            .await
            .unwrap();
        assert_eq!(n, 2);

        let utc = store.get_by_id("utc").await.unwrap().unwrap();
        assert_eq!(utc.next_run_at.as_deref(), Some("2026-10-31T04:00:00"));
        assert_eq!(utc.status, "active");

        let hkt = store.get_by_id("hkt").await.unwrap().unwrap();
        // 03:07Z is 11:07 HKT, so the next 09:00 HKT is the following day.
        assert_eq!(hkt.next_run_at.as_deref(), Some("2026-11-01T01:00:00"));
        assert_eq!(hkt.status, "active");

        let paused = store.get_by_id("paused").await.unwrap().unwrap();
        assert_eq!(paused.next_run_at.as_deref(), Some("2026-10-01T04:00:00"));
        assert_eq!(paused.status, "paused");

        let once = store.get_by_id("once").await.unwrap().unwrap();
        assert_eq!(once.next_run_at.as_deref(), Some("2027-01-15T02:00:00"));
        assert_eq!(once.status, "active");

        let bad = store.get_by_id("bad").await.unwrap().unwrap();
        assert_eq!(bad.next_run_at.as_deref(), Some("2026-10-01T00:00:00"));
        assert_eq!(bad.status, "active");
    }

    /// A fired one-shot's next-run is its (now past) trigger — honest, and it is
    /// retired separately, so no infinite-future lie.
    #[test]
    fn compute_next_run_at_one_shot_is_its_target_not_future() {
        let mut task = make_task("os", "u", "one_shot");
        task.trigger_value = "2020-01-01T00:00:00".to_string();
        let after = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let next = compute_next_run_at(&task, after).expect("one-shot has a target");
        assert!(next < after, "a past one-shot trigger stays in the past");
        // Same instant the trigger names (local 2020-01-01T00:00:00 → UTC),
        // not a recomputed/advanced value.
        assert_eq!(
            next,
            crate::agent::parse_one_shot_target("2020-01-01T00:00:00", chrono_tz::UTC).unwrap()
        );
    }

    // ---- Regression: issue #109, Bug 1 (owner-scoped listing) ----

    /// A portal-created task (`user_id = "web"`, `platform = "portal"`) must be
    /// visible to the Telegram owner's listing. Before the fix, the tool
    /// scoped on a literal `user_id` and omitted it (20 vs 21).
    #[tokio::test]
    async fn test_owner_scope_includes_portal_tasks() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let tg = make_task("tg-1", "80180742", "one_shot");
        store.create(&tg).await.unwrap();
        let mut portal = make_task("portal-1", "web", "recurring");
        portal.platform = "portal".to_string();
        store.create(&portal).await.unwrap();

        // Ordinary Telegram caller: base id == queried id.
        let tasks = store.list_active_for_owner_scope("80180742").await.unwrap();
        let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"tg-1"), "own task must be listed: {ids:?}");
        assert!(
            ids.contains(&"portal-1"),
            "portal-created task must not be invisible: {ids:?}"
        );
        assert_eq!(tasks.len(), 2);
    }

    /// A scheduled run's own execution context carries a composite
    /// `user_id = "{owner}:{task_id}"`. Its self-listing must be non-empty
    /// (previously the literal-`user_id` predicate matched nothing and the
    /// tool answered "No active scheduled tasks.").
    #[tokio::test]
    async fn test_owner_scope_scheduled_run_self_listing_is_non_empty() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let task = make_task("debe2062-aaaa", "80180742", "recurring");
        store.create(&task).await.unwrap();

        let self_ctx = "80180742:debe2062-aaaa".to_string();
        let tasks = store.list_active_for_owner_scope(&self_ctx).await.unwrap();
        assert!(
            !tasks.is_empty(),
            "a scheduled run must be able to see its own task"
        );
        assert!(tasks.iter().any(|t| t.id == "debe2062-aaaa"));
    }

    /// The bot-wide listing must not leak a task belonging to an *unrelated*
    /// Telegram user (isolation between base owners is preserved), while still
    /// surfacing portal + system rows.
    #[tokio::test]
    async fn test_owner_scope_excludes_other_telegram_users() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        store
            .create(&make_task("mine", "80180742", "one_shot"))
            .await
            .unwrap();
        store
            .create(&make_task("someone-else", "99999999", "one_shot"))
            .await
            .unwrap();
        store
            .create(&make_task("portal", "web", "one_shot"))
            .await
            .unwrap();
        store
            .create(&make_task("sys", "system:watchdog", "one_shot"))
            .await
            .unwrap();

        let tasks = store.list_active_for_owner_scope("80180742").await.unwrap();
        let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"mine"));
        assert!(ids.contains(&"portal"));
        assert!(ids.contains(&"sys"));
        assert!(
            !ids.contains(&"someone-else"),
            "another Telegram user's tasks must stay hidden: {ids:?}"
        );
    }

    /// A Telegram owner whose id merely starts with `"web"` must not be treated
    /// as the portal identity (the predicate is anchored, not a bare LIKE).
    #[tokio::test]
    async fn test_owner_scope_web_prefix_is_anchored_not_greedy() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        store
            .create(&make_task("webmaster-task", "webmaster", "one_shot"))
            .await
            .unwrap();
        store
            .create(&make_task("portal-task", "web", "one_shot"))
            .await
            .unwrap();

        let tasks = store.list_active_for_owner_scope("80180742").await.unwrap();
        let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"portal-task"), "portal identity matches");
        assert!(
            !ids.contains(&"webmaster-task"),
            "an unrelated 'webmaster' owner must not be swept in: {ids:?}"
        );
    }

    /// Routing identity stays on the owning bot (cancel / TurnGate). LLM
    /// history for the fire is a separate schedule conversation (ADR-0059).
    #[tokio::test]
    async fn scheduled_incoming_stays_on_the_owning_bot() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let mut task = make_task("run-1", "owner", "recurring");
        task.bot_id = "researcher".into();
        task.platform = "telegram".into();
        task.prompt = "check the calendar".into();
        let incoming = crate::agent::Agent::scheduled_incoming(&task);
        assert_eq!(incoming.bot_id, "researcher");
        assert_eq!(incoming.user_id, "owner");
        assert_eq!(incoming.platform, "telegram");
        assert_eq!(incoming.chat_id, task.chat_id);
        let conv = memory
            .get_or_create_conversation(&incoming.platform, &incoming.bot_id, &incoming.user_id)
            .await
            .unwrap();
        let other = memory
            .get_or_create_conversation("telegram", "main", "owner")
            .await
            .unwrap();
        assert_ne!(conv, other);
        memory
            .save_message(
                &conv,
                &crate::llm::ChatMessage {
                    role: "assistant".into(),
                    content: Some(crate::llm::MessageContent::from_text("researcher-result")),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                },
            )
            .await
            .unwrap();
        let own = memory.load_messages(&conv).await.unwrap();
        let foreign = memory.load_messages(&other).await.unwrap();
        assert!(own.iter().any(|m| m
            .content
            .as_ref()
            .is_some_and(|c| c.as_text().contains("researcher-result"))));
        assert!(foreign.iter().all(|m| m
            .content
            .as_ref()
            .map(|c| c.as_text())
            .unwrap_or_default()
            .is_empty()
            || !m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text().contains("researcher-result"))));
    }

    #[tokio::test]
    async fn create_rejects_blank_bot_id() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let mut task = make_task("no-bot", "user-1", "one_shot");
        task.bot_id.clear();
        let err = store.create(&task).await.unwrap_err().to_string();
        assert!(err.contains("bot_id"), "{err}");
    }

    #[tokio::test]
    async fn list_active_for_bot_hides_the_other_bot() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let mut a = make_task("a", "owner", "recurring");
        a.bot_id = "alpha".into();
        let mut b = make_task("b", "owner", "recurring");
        b.bot_id = "beta".into();
        store.create(&a).await.unwrap();
        store.create(&b).await.unwrap();
        let alpha = store.list_active_for_bot("alpha").await.unwrap();
        assert_eq!(alpha.len(), 1);
        assert_eq!(alpha[0].id, "a");
        let browsable = store.list_browsable_for_bot("beta").await.unwrap();
        assert_eq!(browsable.len(), 1);
        assert_eq!(browsable[0].id, "b");
    }

    #[tokio::test]
    async fn old_rows_without_bot_id_migrate_to_the_default_bot() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_tasks (
                id TEXT PRIMARY KEY, scheduler_job_id TEXT, user_id TEXT NOT NULL,
                chat_id TEXT NOT NULL, platform TEXT NOT NULL, trigger_type TEXT NOT NULL,
                trigger_value TEXT NOT NULL, prompt TEXT NOT NULL, description TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                created_at TEXT NOT NULL DEFAULT (datetime('now')), next_run_at TEXT,
                deleted_at TEXT);
             INSERT INTO scheduled_tasks
                (id, user_id, chat_id, platform, trigger_type, trigger_value, prompt, description)
             VALUES ('legacy', 'owner', '1', 'telegram', 'recurring', '0 0 4 * * *', 'hi', 'legacy');",
        )
        .unwrap();
        let n = migrate_unscoped_schedules(&conn).unwrap();
        assert_eq!(n, 1);
        let bot_id: String = conn
            .query_row(
                "SELECT bot_id FROM scheduled_tasks WHERE id = 'legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bot_id, crate::platform::DEFAULT_BOT_ID);
        assert_eq!(migrate_unscoped_schedules(&conn).unwrap(), 0);
    }

    /// #154: three configs — single default, multi with default, multi without.
    #[test]
    fn adopt_default_schedules_only_without_a_default_bot() {
        fn bot(id: &str) -> crate::config::BotConfig {
            crate::config::BotConfig {
                id: id.into(),
                bot_token: format!("tok-{id}"),
                allowed_user_ids: vec![1],
                persona: "main".into(),
                system_prompt_file: None,
                model: None,
                tools: None,
                fully_silent: false,
            }
        }
        fn db() -> Connection {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(
                "CREATE TABLE scheduled_tasks (id TEXT PRIMARY KEY, bot_id TEXT);
                 INSERT INTO scheduled_tasks VALUES ('old', 'default'), ('r', 'researcher');",
            )
            .unwrap();
            conn
        }
        fn owner(conn: &Connection, id: &str) -> String {
            conn.query_row(
                "SELECT bot_id FROM scheduled_tasks WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        }

        for ids in [vec!["default"], vec!["main", "default", "researcher"]] {
            let conn = db();
            let bots: Vec<_> = ids.iter().map(|id| bot(id)).collect();
            assert_eq!(adopt_default_schedules(&conn, &bots).unwrap(), 0);
            assert_eq!(owner(&conn, "old"), "default");
        }

        let conn = db();
        let bots = [bot("researcher"), bot("main")];
        assert_eq!(adopt_default_schedules(&conn, &bots).unwrap(), 1);
        assert_eq!(owner(&conn, "old"), "main");
        assert_eq!(owner(&conn, "r"), "researcher");
        assert_eq!(adopt_default_schedules(&conn, &bots).unwrap(), 0);
    }

    #[test]
    fn adopt_web_schedules_moves_non_numeric_chats_to_owner() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_tasks (id TEXT PRIMARY KEY, bot_id TEXT, user_id TEXT, chat_id TEXT);
             INSERT INTO scheduled_tasks VALUES
               ('web', 'default', 'web', 'web'),
               ('dm', 'researcher', '7', '7'),
               ('grp', 'researcher', '7', '-1001');",
        )
        .unwrap();
        let mut main = crate::config::BotConfig {
            id: "main".into(),
            bot_token: "tok".into(),
            allowed_user_ids: vec![42, 7],
            persona: "main".into(),
            system_prompt_file: None,
            model: None,
            tools: None,
            fully_silent: false,
        };
        let row = |id: &str| -> (String, String, String) {
            conn.query_row(
                "SELECT bot_id, user_id, chat_id FROM scheduled_tasks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(
            adopt_web_schedules(&conn, std::slice::from_ref(&main)).unwrap(),
            1
        );
        assert_eq!(row("web"), ("main".into(), "42".into(), "42".into()));
        assert_eq!(row("dm"), ("researcher".into(), "7".into(), "7".into()));
        assert_eq!(
            row("grp"),
            ("researcher".into(), "7".into(), "-1001".into())
        );
        assert_eq!(
            adopt_web_schedules(&conn, std::slice::from_ref(&main)).unwrap(),
            0
        );
        main.allowed_user_ids.clear();
        assert_eq!(adopt_web_schedules(&conn, &[main]).unwrap(), 0);
    }

    #[test]
    fn approval_reply_uses_only_the_owning_bot() {
        let mut bots = std::collections::HashMap::new();
        bots.insert("main".to_string(), "token-main");
        bots.insert("researcher".to_string(), "token-researcher");
        assert_eq!(
            owning_bot("researcher", &bots).copied(),
            Some("token-researcher")
        );
        assert_eq!(owning_bot("missing", &bots), None);
        assert_ne!(owning_bot("researcher", &bots).copied(), Some("token-main"));
    }

    #[tokio::test]
    async fn test_retire_completed_one_shot_is_idempotent_and_recurring_safe() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        store
            .create(&make_task("os", "u", "one_shot"))
            .await
            .unwrap();
        store
            .create(&make_task("rec", "u", "recurring"))
            .await
            .unwrap();

        // Recurring rows are never retired.
        assert!(!store
            .retire_completed_one_shot("rec", "recurring")
            .await
            .unwrap());
        // One-shot: first call retires, second is a no-op.
        assert!(store
            .retire_completed_one_shot("os", "one_shot")
            .await
            .unwrap());
        assert!(!store
            .retire_completed_one_shot("os", "one_shot")
            .await
            .unwrap());

        let os = store.get_by_id("os").await.unwrap().unwrap();
        assert_eq!(os.status, "completed");
        let rec = store.get_by_id("rec").await.unwrap().unwrap();
        assert_eq!(rec.status, "active");
    }

    #[tokio::test]
    async fn test_insert_and_get_task_runs() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        // Create parent task first for FOREIGN KEY
        let task = make_task("task-1", "user-1", "one_shot");
        store.create(&task).await.unwrap();

        store
            .insert_run(
                "run-1",
                "task-1",
                "2026-07-13T10:00:00",
                Some("hello"),
                None,
                "completed",
            )
            .await
            .unwrap();
        store
            .insert_run(
                "run-2",
                "task-1",
                "2026-07-13T11:00:00",
                None,
                Some("error"),
                "failed",
            )
            .await
            .unwrap();

        let runs = store.get_task_runs("task-1", 10).await.unwrap();
        assert_eq!(runs.len(), 2);
        // Most recent first
        assert_eq!(runs[0].id, "run-2");
        assert_eq!(runs[1].id, "run-1");
        assert_eq!(runs[0].response, None);
        assert_eq!(runs[0].error.as_deref(), Some("error"));
        assert_eq!(runs[1].response.as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn test_get_task_runs_empty() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        let runs = store.get_task_runs("nonexistent", 10).await.unwrap();
        assert!(runs.is_empty());
    }

    #[tokio::test]
    async fn test_update_run() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());

        // Create parent task first for FOREIGN KEY
        let task = make_task("task-x", "user-1", "one_shot");
        store.create(&task).await.unwrap();

        store
            .insert_run(
                "run-x",
                "task-x",
                "2026-07-13T12:00:00",
                None,
                None,
                "running",
            )
            .await
            .unwrap();

        store
            .update_run("run-x", Some("result"), None, "completed")
            .await
            .unwrap();

        let runs = store.get_task_runs("task-x", 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].response.as_deref(), Some("result"));
        assert_eq!(runs[0].status, "completed");
    }

    #[tokio::test]
    async fn fail_all_running_flips_every_running_row() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let task = make_task("task-recon", "user-1", "cron");
        store.create(&task).await.unwrap();

        store
            .insert_run(
                "r1",
                "task-recon",
                "2026-10-01T00:00:00",
                None,
                None,
                "running",
            )
            .await
            .unwrap();
        store
            .insert_run(
                "r2",
                "task-recon",
                "2026-10-02T00:00:00",
                None,
                None,
                "running",
            )
            .await
            .unwrap();
        store
            .insert_run(
                "r3",
                "task-recon",
                "2026-10-03T00:00:00",
                Some("ok"),
                None,
                "completed",
            )
            .await
            .unwrap();

        let n = store
            .fail_all_running(INTERRUPTED_BY_RESTART)
            .await
            .unwrap();
        assert_eq!(n, 2);

        let runs = store.get_task_runs("task-recon", 10).await.unwrap();
        let by_id: std::collections::HashMap<_, _> =
            runs.into_iter().map(|r| (r.id.clone(), r)).collect();
        assert_eq!(by_id["r1"].status, "failed");
        assert_eq!(by_id["r1"].error.as_deref(), Some(INTERRUPTED_BY_RESTART));
        assert_eq!(by_id["r2"].status, "failed");
        assert_eq!(by_id["r3"].status, "completed");
    }

    #[tokio::test]
    async fn fail_stale_running_only_ages_past_timeout() {
        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let task = make_task("task-stale", "user-1", "cron");
        store.create(&task).await.unwrap();

        // Insert a fresh running row (created_at = now) — should NOT flip.
        store
            .insert_run(
                "fresh",
                "task-stale",
                "2026-10-12T00:00:00",
                None,
                None,
                "running",
            )
            .await
            .unwrap();

        // Backdate one row to be older than timeout.
        {
            let conn = store.conn.lock().await;
            conn.execute(
                "INSERT INTO scheduled_task_runs (id, task_id, run_at, response, error, status, created_at)
                 VALUES ('old', 'task-stale', '2026-10-01T00:00:00', NULL, NULL, 'running', datetime('now', '-2 hours'))",
                [],
            )
            .unwrap();
        }

        let flipped = store
            .fail_stale_running(900, STALE_RUNNING_ROW)
            .await
            .unwrap();
        assert_eq!(flipped.len(), 1);
        assert_eq!(flipped[0].id, "old");
        assert_eq!(flipped[0].error.as_deref(), Some(STALE_RUNNING_ROW));

        let runs = store.get_task_runs("task-stale", 10).await.unwrap();
        let by_id: std::collections::HashMap<_, _> =
            runs.into_iter().map(|r| (r.id.clone(), r)).collect();
        assert_eq!(by_id["old"].status, "failed");
        assert_eq!(by_id["fresh"].status, "running");
    }

    /// ADR-0022: old schema → column added; recurring UTC; one-shots system local;
    /// second run is a no-op; fire instants unchanged for recurring UTC rows.
    #[test]
    fn migrate_schedule_timezones_option_c() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_tasks (
                id TEXT PRIMARY KEY, scheduler_job_id TEXT, user_id TEXT NOT NULL,
                chat_id TEXT NOT NULL, platform TEXT NOT NULL, trigger_type TEXT NOT NULL,
                trigger_value TEXT NOT NULL, prompt TEXT NOT NULL, description TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                created_at TEXT NOT NULL DEFAULT (datetime('now')), next_run_at TEXT,
                deleted_at TEXT, bot_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO scheduled_tasks
                (id, user_id, chat_id, platform, trigger_type, trigger_value, prompt, description, bot_id)
             VALUES
                ('r1', 'u', '1', 'telegram', 'recurring', '0 0 9 * * *', 'p', 'recurring utc', 'default'),
                ('o1', 'u', '1', 'telegram', 'one_shot', '2099-01-01T09:00:00', 'p', 'naive', 'default'),
                ('o2', 'u', '1', 'telegram', 'one_shot', '2099-01-01T09:00:00Z', 'p', 'absolute', 'default');",
        )
        .unwrap();

        let system_tz = crate::scheduler::timezone::detect_system_tz().unwrap_or(chrono_tz::UTC);
        let system_name = system_tz.name().to_string();

        // Pre-migration fire for recurring (UTC evaluation, as today).
        use chrono::TimeZone;
        let after = chrono::Utc.with_ymd_and_hms(2026, 10, 6, 0, 0, 0).unwrap();
        let pre_recurring =
            crate::scheduler::timezone::next_fire("0 0 9 * * *", chrono_tz::UTC, after);

        migrate_schedule_timezones(&conn).unwrap();

        let tz_r: String = conn
            .query_row(
                "SELECT timezone FROM scheduled_tasks WHERE id='r1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tz_r, "UTC");
        let tz_o1: String = conn
            .query_row(
                "SELECT timezone FROM scheduled_tasks WHERE id='o1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tz_o1, system_name);
        let tz_o2: String = conn
            .query_row(
                "SELECT timezone FROM scheduled_tasks WHERE id='o2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tz_o2, system_name);

        // Fire time unchanged for recurring stamped UTC.
        let post_recurring =
            crate::scheduler::timezone::next_fire("0 0 9 * * *", chrono_tz::UTC, after);
        assert_eq!(pre_recurring, post_recurring);

        // Naive one-shot fire in stamped system zone matches parse with that zone.
        let naive_fire =
            crate::agent::parse_one_shot_target("2099-01-01T09:00:00", system_tz).unwrap();
        let task = ScheduledTask {
            id: "o1".into(),
            scheduler_job_id: None,
            user_id: "u".into(),
            chat_id: "1".into(),
            platform: "telegram".into(),
            trigger_type: "one_shot".into(),
            trigger_value: "2099-01-01T09:00:00".into(),
            prompt: "p".into(),
            description: "naive".into(),
            status: "active".into(),
            created_at: "2026-01-01T00:00:00".into(),
            next_run_at: None,
            deleted_at: None,
            bot_id: "default".into(),
            timezone: system_name.clone(),
            expected_artifact: None,
            artifact_grace_secs: crate::scheduler::completion::DEFAULT_ARTIFACT_GRACE_SECS,
        };
        assert_eq!(compute_next_run_at(&task, after), Some(naive_fire));

        // Idempotent: second run changes nothing.
        migrate_schedule_timezones(&conn).unwrap();
        let tz_r2: String = conn
            .query_row(
                "SELECT timezone FROM scheduled_tasks WHERE id='r1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tz_r2, "UTC");

        // Explicit post-migration row keeps its value (simulate already set).
        conn.execute(
            "INSERT INTO scheduled_tasks
                (id, user_id, chat_id, platform, trigger_type, trigger_value, prompt, description, bot_id, timezone)
             VALUES ('r2', 'u', '1', 'telegram', 'recurring', '0 0 10 * * *', 'p', 'explicit', 'default', 'Asia/Hong_Kong')",
            [],
        )
        .unwrap();
        migrate_schedule_timezones(&conn).unwrap();
        let tz_explicit: String = conn
            .query_row(
                "SELECT timezone FROM scheduled_tasks WHERE id='r2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tz_explicit, "Asia/Hong_Kong");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn logs_and_db_distinguish_missed_fire_lane_skip_and_started_failure() {
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::Layer;

        struct Capture(Arc<Mutex<Vec<String>>>);
        struct VisitMsg<'a>(&'a mut String);
        impl Visit for VisitMsg<'_> {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write;
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                use std::fmt::Write;
                let _ = write!(self.0, "{}={value} ", field.name());
            }
            fn record_u64(&mut self, field: &Field, value: u64) {
                use std::fmt::Write;
                let _ = write!(self.0, "{}={value} ", field.name());
            }
        }
        impl<S: tracing::Subscriber> Layer<S> for Capture {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut buf = String::new();
                event.record(&mut VisitMsg(&mut buf));
                self.0.lock().expect("lines").push(buf);
            }
        }

        let memory = MemoryStore::open_in_memory().unwrap();
        let store = ScheduledTaskStore::new(memory.connection());
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&lines)));
        let _guard = tracing::subscriber::set_default(subscriber);

        let absent = store.get_task_runs("absent-task", 10).await.unwrap();
        assert!(absent.is_empty(), "did not fire: no run row");

        crate::scheduler::log_scheduled_task_fired("lane-busy-task");
        record_skipped_lane_busy(&store, "lane-busy-task", 1800, None)
            .await
            .unwrap();

        crate::scheduler::log_scheduled_task_fired("started-failed-task");
        log_started_scheduled_task("started-failed-task");
        store
            .insert_run(
                "run-c",
                "started-failed-task",
                "2026-11-29T00:00:00",
                None,
                None,
                "running",
            )
            .await
            .unwrap();
        store
            .update_run("run-c", None, Some("boom"), "failed")
            .await
            .unwrap();

        let logged = lines.lock().expect("lines").clone();
        let text = logged.join("\n");
        assert!(
            logged.iter().all(|line| !line.contains("absent-task")),
            "did not fire: no log line, got {text}"
        );
        assert!(
            logged
                .iter()
                .any(|line| line.contains("Running scheduled task: lane-busy-task")),
            "fired, got {text}"
        );
        assert!(
            logged.iter().any(|line| {
                line.contains("scheduled_run timeout waiting for lane")
                    && line.contains("lane-busy-task")
                    && line.contains("waited_secs=1800")
            }),
            "got {text}"
        );
        assert!(
            logged.iter().all(|line| {
                !(line.contains("started scheduled task") && line.contains("lane-busy-task"))
            }),
            "lane skip must not look started, got {text}"
        );
        let skipped = store.get_task_runs("lane-busy-task", 10).await.unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].status, SKIPPED_LANE_BUSY);
        assert_ne!(skipped[0].status, "running");
        assert_ne!(skipped[0].status, "failed");

        assert!(
            text.contains("Running scheduled task: started-failed-task"),
            "got {text}"
        );
        assert!(
            text.contains("started scheduled task") && text.contains("task_id=started-failed-task"),
            "started, got {text}"
        );
        let failed = store
            .get_task_runs("started-failed-task", 10)
            .await
            .unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].status, "failed");
        assert_ne!(failed[0].status, SKIPPED_LANE_BUSY);
    }
}
