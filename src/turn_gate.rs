//! ADR-0020 / ADR-0052: one gate per conversation key (`session_key(bot_id, user_id)`).
//!
//! Two lanes share the key. The **interactive** lane is live chat. Messages that
//! arrive while it is busy wait in a FIFO (cap [`QUEUE_CAP`]) and steer that
//! turn at its next step, or start the next interactive turn when it ends.
//! The **scheduled** lane is one scheduler job. Inbound chat while it runs
//! starts or continues the interactive lane immediately — it is never a steer
//! into the schedule loop and it is not held until the job finishes (#338).
//! A scheduled job still waits to *start* until the interactive lane is idle
//! (ADR-0020 Q8). Nothing is dropped silently: every message is started,
//! accepted, or refused. In-memory only (v1).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::Mutex;

/// How often a scheduled job logs `scheduled_run waiting for lane` (#450).
pub const LANE_WAIT_LOG_EVERY: Duration = Duration::from_secs(60);

/// How often the process checks the lane watchdog (#450). Log only; no user message.
pub const LANE_WATCHDOG_POLL: Duration = Duration::from_secs(60);

use crate::agent::RunStop;
use crate::platform::Attachment;

/// Max messages waiting behind an active turn (PO Q4).
pub const QUEUE_CAP: usize = 10;

/// Bound for one `begin_scheduled_bounded` call (#450).
pub struct ScheduledLaneWait<'a> {
    pub timeout: Duration,
    pub task_id: &'a str,
    /// Repeat the waiting line on this interval. Production uses
    /// [`LANE_WAIT_LOG_EVERY`].
    pub log_every: Duration,
}

/// Result of [`TurnGate::begin_scheduled_bounded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneWaitOutcome {
    Acquired,
    TimedOut { waited_secs: u64 },
}

/// Q4 refusal. A text reply in every tool-UI mode, including `fully_silent`.
pub const QUEUE_FULL_TEXT: &str =
    "⚠️ Too many messages are waiting (10). Please wait until this turn finishes, then send again.";

/// Q6: the auto-started turn also hit the step limit (PO-locked English copy).
pub fn step_limit_text(n: usize) -> String {
    format!(
        "This turn stopped at the step limit; you still have {n} messages waiting. \
         Send another message and I'll continue."
    )
}

/// One user message, already preprocessed (media downloaded) at ingress.
#[derive(Debug, Clone, Default)]
pub struct QueuedInput {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub chat_id: String,
    pub user_name: String,
    /// Telegram message id (for the 👀 reaction / reply).
    pub platform_msg_id: Option<i32>,
    /// Owned download dir; removed once the input has been consumed or cleared.
    pub temp_dir: Option<PathBuf>,
    /// ADR-0056 device adapter metadata. `None` for Telegram-originated input.
    pub device_id: Option<String>,
    pub device_room: Option<String>,
    pub device_fw: Option<String>,
    /// True when this input is a successfully transcribed Telegram voice note.
    /// Survives the queue so the turn that starts from it is voice-origin.
    pub voice_origin: bool,
    /// `yue` or `en` when this voice-origin reply may `sendVoice`. Absent for
    /// typed chat, `zh` / `ja` / `ko`, and unresolved `auto`.
    pub voice_spoken_lang: Option<String>,
}

impl QueuedInput {
    /// Remove the owned temp dir (best effort).
    pub async fn cleanup(&self) {
        if let Some(dir) = &self.temp_dir {
            tokio::fs::remove_dir_all(dir).await.ok();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    User,
    Scheduled,
}

/// Result of [`TurnGate::submit`].
#[derive(Debug)]
pub enum Submit {
    /// Interactive lane was idle (a scheduled lane may still be running).
    /// A user turn is now active. Run it with these inputs (any leftover
    /// queue first, then the new message — arrival order).
    ///
    /// The `u64` is this acquisition's generation. The turn task holds it
    /// until finish so a panic or `/stop` can release only that hold.
    Start((Vec<QueuedInput>, u64)),
    /// Queued behind an active **interactive** turn (👀 mid-run steer / queue UX).
    /// A scheduled lane running beside it does not change this (#338).
    Accepted,
    /// Queue full: not stored (Q4 refusal). The input is handed back.
    /// Boxed so the refusal variant does not inflate every `Submit`.
    Full(Box<QueuedInput>),
}

/// What runs after one lane ends ([`TurnGate::finish_user`] /
/// [`TurnGate::finish_scheduled`]).
#[derive(Debug)]
pub enum Next {
    Idle,
    /// A waiting scheduled run now owns the key (its ticket was released).
    Scheduled,
    /// A new user turn is already active; run it with these inputs.
    User {
        inputs: Vec<QueuedInput>,
        auto_continue: bool,
        /// Generation of the interactive hold that owns this batch.
        gen: u64,
    },
    /// Q6 recursion guard: the auto turn hit the step limit again. The queue
    /// is kept and the gate is idle; tell the user `n` messages are waiting.
    StepLimit {
        n: usize,
    },
}

#[derive(Default)]
struct KeyState {
    /// Interactive (user chat) turn is running.
    user: bool,
    /// Bumped each time the interactive lane is acquired or forcibly released.
    /// A turn task may finish or drop only while this still matches its hold.
    user_gen: u64,
    /// An [`InteractiveHold`] for `user_gen` is alive. `/stop` must not mark
    /// the lane idle while this is set: the turn still has to finish and
    /// clear 👀. A stuck `user=true` with no hold is released by `clear`.
    user_held: bool,
    /// Scheduled turn is running. Independent of `user` (#338).
    scheduled: bool,
    pending: VecDeque<QueuedInput>,
    waiting_scheduled: VecDeque<WaitTicket>,
    next_wait_id: u64,
    auto_continue_used: bool,
    /// Message ids showing 👀 for the active Silent turn. Empty unless
    /// `silent_eyes_active`. Minimal and Verbose never set the flag.
    silent_eyes: Vec<i32>,
    silent_eyes_active: bool,
    /// ADR-0077. True while the start-of-turn residual call is in flight.
    /// Later inbound queues and must not set 👀.
    residual: bool,
    /// Every Telegram message this turn set 👀 on, including non-silent mid-run.
    shown_eyes: Vec<i32>,
}

/// The interactive hold that called finish no longer owns the lane.
/// A newer user turn is left running. An idle lane still hands off a
/// waiting schedule (the same edge as a normal finish).
fn finish_after_lost_hold(st: &mut KeyState) -> Next {
    if st.user {
        return Next::Idle;
    }
    if !st.scheduled {
        if let Some(next) = release_scheduled_ticket(st) {
            return next;
        }
    }
    Next::Idle
}

/// Release this interactive acquisition and, when the scheduled lane is
/// free, hand it to the oldest waiter. Returns whether this call owned it.
fn release_held_user(st: &mut KeyState, gen: u64) -> bool {
    if st.user_gen != gen {
        return false;
    }
    st.user_held = false;
    if !st.user {
        return false;
    }
    st.user = false;
    st.user_gen = st.user_gen.wrapping_add(1);
    if !st.scheduled {
        let _ = release_scheduled_ticket(st);
    }
    true
}

fn mark_user_held(st: &mut KeyState, gen: u64) {
    if st.user && st.user_gen == gen {
        st.user_held = true;
    }
}

enum TryRelease {
    Released,
    NotHeld,
    Busy,
}

struct WaitTicket {
    id: u64,
    tx: tokio::sync::oneshot::Sender<()>,
}

fn lane_holder(st: &KeyState) -> &'static str {
    if st.user {
        "interactive"
    } else {
        "scheduled"
    }
}

fn enqueue_scheduled_waiter(
    st: &mut KeyState,
) -> (u64, &'static str, tokio::sync::oneshot::Receiver<()>) {
    let holder = lane_holder(st);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let id = st.next_wait_id;
    st.next_wait_id = st.next_wait_id.wrapping_add(1);
    st.waiting_scheduled.push_back(WaitTicket { id, tx });
    (id, holder, rx)
}

fn log_lane_wait(task_id: &str, holder: &str, waited_secs: u64) {
    tracing::info!(
        task_id = %task_id,
        holder = %holder,
        waited_secs,
        "scheduled_run waiting for lane"
    );
}

/// True when a scheduled job is queued and no `llm_call` has started for
/// longer than the lane-wait cap (#450).
pub fn scheduled_lane_watchdog_due(waiting: bool, silent_secs: u64, cap_secs: u64) -> bool {
    waiting && silent_secs > cap_secs
}

/// Warn only. Does not message the user and does not release either lane.
pub fn warn_scheduled_lane_watchdog(silent_secs: u64, cap_secs: u64) {
    tracing::warn!(
        silent_secs,
        cap_secs,
        "scheduled_run watchdog: waiting for lane with no llm_call"
    );
}

/// Hand the scheduled lane to the oldest waiter. Caller must only invoke this
/// when `scheduled` is currently false. On success the lane is marked held.
fn release_scheduled_ticket(st: &mut KeyState) -> Option<Next> {
    while let Some(ticket) = st.waiting_scheduled.pop_front() {
        if ticket.tx.send(()).is_ok() {
            st.scheduled = true;
            return Some(Next::Scheduled);
        }
    }
    None
}

/// All state changes happen under one mutex, so nothing can slip in between
/// "turn ended" and "gate idle".
#[derive(Default)]
pub struct TurnGate {
    keys: Mutex<HashMap<String, KeyState>>,
}

impl TurnGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// A user message arrives (non-command, preprocessed).
    ///
    /// Interactive lane idle → [`Submit::Start`], even when a scheduled lane
    /// is running (#338). Interactive lane busy → [`Submit::Accepted`]
    /// (steer/queue). The scheduled lane is never the steer target.
    pub async fn submit(&self, key: &str, input: QueuedInput) -> Submit {
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        if !st.user {
            st.user = true;
            st.user_gen = st.user_gen.wrapping_add(1);
            let gen = st.user_gen;
            st.auto_continue_used = false;
            let mut inputs: Vec<_> = st.pending.drain(..).collect();
            inputs.push(input);
            return Submit::Start((inputs, gen));
        }
        if st.pending.len() >= QUEUE_CAP {
            return Submit::Full(Box::new(input));
        }
        st.pending.push_back(input);
        Submit::Accepted
    }

    /// Claim an idle lane for a residual judgement. Sets `residual` in the
    /// same critical section as the lane so a later inbound cannot start a
    /// second judgement or a background admission.
    pub async fn submit_residual(&self, key: &str, input: QueuedInput) -> Submit {
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        if st.user || st.residual {
            if st.pending.len() >= QUEUE_CAP {
                return Submit::Full(Box::new(input));
            }
            st.pending.push_back(input);
            return Submit::Accepted;
        }
        st.user = true;
        st.user_gen = st.user_gen.wrapping_add(1);
        st.residual = true;
        let gen = st.user_gen;
        let mut inputs: Vec<_> = st.pending.drain(..).collect();
        inputs.push(input);
        Submit::Start((inputs, gen))
    }

    /// Portal has no TurnGate user hold. This flag alone blocks a second residual.
    pub async fn try_begin_residual(&self, key: &str) -> bool {
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        if st.residual {
            return false;
        }
        st.residual = true;
        true
    }

    pub async fn end_residual(&self, key: &str) {
        let mut keys = self.keys.lock().await;
        if let Some(st) = keys.get_mut(key) {
            st.residual = false;
        }
    }

    pub async fn residual_active(&self, key: &str) -> bool {
        let keys = self.keys.lock().await;
        keys.get(key).is_some_and(|st| st.residual)
    }

    pub async fn pending_platform_ids(&self, key: &str) -> Vec<i32> {
        let keys = self.keys.lock().await;
        keys.get(key)
            .map(|st| {
                st.pending
                    .iter()
                    .filter_map(|item| item.platform_msg_id)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn note_shown_eyes(&self, key: &str, message_id: i32) {
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        if !st.shown_eyes.contains(&message_id) {
            st.shown_eyes.push(message_id);
        }
    }

    pub async fn take_shown_eyes(&self, key: &str) -> Vec<i32> {
        let mut keys = self.keys.lock().await;
        keys.get_mut(key)
            .map(|st| std::mem::take(&mut st.shown_eyes))
            .unwrap_or_default()
    }

    /// ADR-0020 Decision 8: claim the scheduled lane.
    ///
    /// Starts immediately when both lanes are idle. Waits while the
    /// interactive lane is busy, or while another scheduled run already holds
    /// the lane. An in-flight scheduled run does **not** block [`submit`]
    /// (ADR-0052 / #338).
    pub async fn begin_scheduled(&self, key: &str) {
        loop {
            let rx = {
                let mut keys = self.keys.lock().await;
                let st = keys.entry(key.to_string()).or_default();
                if !st.user && !st.scheduled {
                    st.scheduled = true;
                    return;
                }
                let (_, _, rx) = enqueue_scheduled_waiter(st);
                rx
            };
            // The releaser set `scheduled` before sending.
            if rx.await.is_ok() {
                return;
            }
            // Sender dropped without handoff — retry.
        }
    }

    /// Claim the scheduled lane, or give up after `wait.timeout` (#450).
    ///
    /// On timeout this task's ticket is removed and `scheduled` stays unset.
    /// Other waiters stay queued. The interactive lane is not preempted.
    /// Logs `scheduled_run waiting for lane` when the wait starts and again
    /// every `wait.log_every` until the cap.
    pub async fn begin_scheduled_bounded(
        &self,
        key: &str,
        wait: ScheduledLaneWait<'_>,
    ) -> LaneWaitOutcome {
        let log_every = if wait.log_every.is_zero() {
            Duration::from_millis(1)
        } else {
            wait.log_every
        };
        let started = tokio::time::Instant::now();
        let deadline = started + wait.timeout;
        let mut announced = false;
        let mut next_log_at = started;

        loop {
            let (id, holder, mut rx) = {
                let mut keys = self.keys.lock().await;
                let st = keys.entry(key.to_string()).or_default();
                if !st.user && !st.scheduled {
                    st.scheduled = true;
                    return LaneWaitOutcome::Acquired;
                }
                enqueue_scheduled_waiter(st)
            };

            if !announced {
                log_lane_wait(wait.task_id, holder, started.elapsed().as_secs());
                announced = true;
                next_log_at = tokio::time::Instant::now() + log_every;
            }

            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    let waited_secs = started.elapsed().as_secs();
                    if self.cancel_wait_ticket(key, id).await {
                        return LaneWaitOutcome::TimedOut { waited_secs };
                    }
                    // The releaser already took this ticket and marked `scheduled`.
                    match rx.await {
                        Ok(()) => return LaneWaitOutcome::Acquired,
                        Err(_) => return LaneWaitOutcome::TimedOut { waited_secs },
                    }
                }
                if next_log_at <= now {
                    let holder_now = self.holder_name(key).await.unwrap_or(holder);
                    log_lane_wait(wait.task_id, holder_now, started.elapsed().as_secs());
                    next_log_at = now + log_every;
                    continue;
                }
                let step = deadline
                    .saturating_duration_since(now)
                    .min(next_log_at.saturating_duration_since(now));
                tokio::select! {
                    biased;
                    res = &mut rx => {
                        if res.is_ok() {
                            return LaneWaitOutcome::Acquired;
                        }
                        break;
                    }
                    _ = tokio::time::sleep(step) => {}
                }
            }
        }
    }

    /// Steer drain for the active **interactive** lane.
    ///
    /// A scheduled run must not call this. Use [`Self::drain_for`] with
    /// [`TurnKind::Scheduled`] to observe that the schedule lane never
    /// receives queued chat (#338).
    pub async fn drain(&self, key: &str) -> Vec<QueuedInput> {
        self.drain_for(key, TurnKind::User).await
    }

    /// Drain queued inputs for `kind`. [`TurnKind::Scheduled`] is always empty:
    /// inbound chat is not a steer into the schedule loop.
    pub async fn drain_for(&self, key: &str, kind: TurnKind) -> Vec<QueuedInput> {
        if kind != TurnKind::User {
            return Vec::new();
        }
        let mut keys = self.keys.lock().await;
        match keys.get_mut(key) {
            Some(st) if st.user => st.pending.drain(..).collect(),
            _ => Vec::new(),
        }
    }

    /// The interactive lane ended with `stop` (`None` = the turn errored).
    ///
    /// Does not clear a scheduled lane that is still running. A waiting
    /// schedule is released only when the scheduled lane is free, and it
    /// still starts before leftover pending (ADR-0020 Decision 5.1).
    ///
    /// Callers that acquired the lane through [`Submit::Start`] should use
    /// [`Self::finish_user_gen`] so a `/stop` that already released the hold
    /// cannot clobber a newer turn.
    pub async fn finish_user(&self, key: &str, stop: Option<RunStop>) -> Next {
        self.finish_user_inner(key, stop, None).await
    }

    /// [`Self::finish_user`] for the task that holds `gen`.
    ///
    /// A mismatched generation means `/stop` or a panic `Drop` already
    /// released this hold. A newer interactive turn is left alone. If the
    /// lane is idle, a waiting schedule is still handed off.
    pub async fn finish_user_gen(&self, key: &str, stop: Option<RunStop>, gen: u64) -> Next {
        self.finish_user_inner(key, stop, Some(gen)).await
    }

    async fn finish_user_inner(&self, key: &str, stop: Option<RunStop>, hold: Option<u64>) -> Next {
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        if hold.is_some_and(|gen| st.user_gen != gen) {
            return finish_after_lost_hold(st);
        }
        let was_user = st.user;
        st.user = false;
        let user_max_iter = was_user && stop == Some(RunStop::MaxIterations);
        if matches!(stop, Some(RunStop::FinalResponse | RunStop::Cancelled)) {
            st.auto_continue_used = false;
        }

        if !st.scheduled {
            if let Some(next) = release_scheduled_ticket(st) {
                if hold.is_some() {
                    st.user_held = false;
                }
                return next;
            }
        }

        if st.pending.is_empty() {
            if hold.is_some() {
                st.user_held = false;
            }
            return Next::Idle;
        }
        if user_max_iter && st.auto_continue_used {
            if hold.is_some() {
                st.user_held = false;
            }
            return Next::StepLimit {
                n: st.pending.len(),
            };
        }
        st.auto_continue_used = user_max_iter;
        st.user = true;
        let gen = st.user_gen;
        Next::User {
            inputs: st.pending.drain(..).collect(),
            auto_continue: user_max_iter,
            gen,
        }
    }

    /// The scheduled lane ended. Does not clear an interactive lane that is
    /// still running, and does not take its pending queue (#338).
    ///
    /// When the interactive lane is idle, leftover pending (messages that
    /// waited behind a schedule that was itself waiting on chat — Decision
    /// 5.1) start one user turn. A further waiting schedule still goes first.
    pub async fn finish_scheduled(&self, key: &str) -> Next {
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        st.scheduled = false;
        if st.user {
            return Next::Idle;
        }
        if let Some(next) = release_scheduled_ticket(st) {
            return next;
        }
        if st.pending.is_empty() {
            return Next::Idle;
        }
        st.auto_continue_used = false;
        st.user_gen = st.user_gen.wrapping_add(1);
        st.user = true;
        let gen = st.user_gen;
        Next::User {
            inputs: st.pending.drain(..).collect(),
            auto_continue: false,
            gen,
        }
    }

    /// `/stop`: drop every queued message (temp files removed). A stuck
    /// interactive lane (`user` with no live [`InteractiveHold`]) is released
    /// so later messages are not queued forever. A live hold keeps the lane
    /// until that turn finishes or panics. Waiting scheduled runs are kept
    /// (PO GO 2) for the turn's finish, or for a panic `Drop`, to hand off.
    /// Returns how many messages were cleared.
    pub async fn clear(&self, key: &str) -> usize {
        let cleared: Vec<_> = {
            let mut keys = self.keys.lock().await;
            match keys.get_mut(key) {
                Some(st) => {
                    if st.user && !st.user_held {
                        st.user = false;
                        st.user_gen = st.user_gen.wrapping_add(1);
                    }
                    st.pending.drain(..).collect()
                }
                None => Vec::new(),
            }
        };
        for item in &cleared {
            item.cleanup().await;
        }
        cleared.len()
    }

    pub async fn is_active(&self, key: &str) -> bool {
        self.keys
            .lock()
            .await
            .get(key)
            .is_some_and(|s| s.user || s.scheduled)
    }

    pub async fn interactive_active(&self, key: &str) -> bool {
        self.keys.lock().await.get(key).is_some_and(|s| s.user)
    }

    pub async fn scheduled_active(&self, key: &str) -> bool {
        self.keys.lock().await.get(key).is_some_and(|s| s.scheduled)
    }

    /// Interactive lane if it is running, otherwise the scheduled lane.
    /// `None` when both are idle. When both run, this is [`TurnKind::User`]
    /// because steer applies only to that lane.
    pub async fn active_kind(&self, key: &str) -> Option<TurnKind> {
        self.keys.lock().await.get(key).and_then(|s| {
            if s.user {
                Some(TurnKind::User)
            } else if s.scheduled {
                Some(TurnKind::Scheduled)
            } else {
                None
            }
        })
    }

    pub async fn pending_len(&self, key: &str) -> usize {
        self.keys
            .lock()
            .await
            .get(key)
            .map_or(0, |s| s.pending.len())
    }

    /// Any key has a scheduled job waiting to start (#450 watchdog).
    pub async fn has_waiting_scheduled(&self) -> bool {
        self.waiting_scheduled_len().await > 0
    }

    async fn waiting_scheduled_len(&self) -> usize {
        self.keys
            .lock()
            .await
            .values()
            .map(|st| st.waiting_scheduled.len())
            .sum()
    }

    async fn holder_name(&self, key: &str) -> Option<&'static str> {
        self.keys.lock().await.get(key).map(lane_holder)
    }

    /// Remove this waiter's ticket. `true` when it was still queued, so the
    /// lane was not handed to us.
    async fn cancel_wait_ticket(&self, key: &str, id: u64) -> bool {
        let mut keys = self.keys.lock().await;
        let Some(st) = keys.get_mut(key) else {
            return false;
        };
        let Some(pos) = st.waiting_scheduled.iter().position(|t| t.id == id) else {
            return false;
        };
        st.waiting_scheduled.remove(pos);
        true
    }

    /// Put Start leftovers back on the pending queue so a Steer drain (or
    /// finish) can consume them in arrival order. Cap is not re-checked:
    /// these items were already accepted.
    pub async fn restore_pending(&self, key: &str, items: Vec<QueuedInput>) {
        if items.is_empty() {
            return;
        }
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        for item in items.into_iter().rev() {
            st.pending.push_front(item);
        }
    }

    /// The interactive turn that just started is Silent (`/verbose` Silent or
    /// `fully_silent`). Steer 👀 accepted after this are cleared with the
    /// start message when the turn ends. Does not drop ids already noted.
    pub async fn begin_silent_eyes(&self, key: &str) {
        let mut keys = self.keys.lock().await;
        let st = keys.entry(key.to_string()).or_default();
        st.silent_eyes_active = true;
    }

    /// Remember a Telegram message whose 👀 belongs to the active Silent turn.
    /// No-op when this key is not in a Silent turn, so Minimal and Verbose
    /// keep the ADR-0020 mid-run 👀.
    pub async fn note_silent_eyes(&self, key: &str, message_id: i32) {
        let mut keys = self.keys.lock().await;
        let Some(st) = keys.get_mut(key) else {
            return;
        };
        if !st.silent_eyes_active {
            return;
        }
        if !st.silent_eyes.contains(&message_id) {
            st.silent_eyes.push(message_id);
        }
    }

    /// End the Silent 👀 window and return every id to clear.
    pub async fn take_silent_eyes(&self, key: &str) -> Vec<i32> {
        let mut keys = self.keys.lock().await;
        let Some(st) = keys.get_mut(key) else {
            return Vec::new();
        };
        st.silent_eyes_active = false;
        std::mem::take(&mut st.silent_eyes)
    }

    fn try_release_user(&self, key: &str, gen: u64) -> TryRelease {
        let Ok(mut keys) = self.keys.try_lock() else {
            return TryRelease::Busy;
        };
        let Some(st) = keys.get_mut(key) else {
            return TryRelease::NotHeld;
        };
        if release_held_user(st, gen) {
            TryRelease::Released
        } else {
            TryRelease::NotHeld
        }
    }

    async fn release_user(&self, key: &str, gen: u64) {
        let mut keys = self.keys.lock().await;
        if let Some(st) = keys.get_mut(key) {
            release_held_user(st, gen);
        }
    }
}

/// Owns one interactive acquisition for the lifetime of a turn task.
///
/// Drop releases that generation if it is still the holder, including when
/// the task panics. A normal `finish` leaves `user` false, so Drop is a
/// no-op. `/stop` bumps the generation, so Drop does not clear a newer turn.
pub struct InteractiveHold {
    gate: std::sync::Arc<TurnGate>,
    key: String,
    gen: u64,
}

impl InteractiveHold {
    pub fn new(gate: std::sync::Arc<TurnGate>, key: impl Into<String>, gen: u64) -> Self {
        let key = key.into();
        match gate.keys.try_lock() {
            Ok(mut keys) => {
                if let Some(st) = keys.get_mut(&key) {
                    mark_user_held(st, gen);
                }
            }
            Err(_) => {
                let gate = std::sync::Arc::clone(&gate);
                let key = key.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let mut keys = gate.keys.lock().await;
                        if let Some(st) = keys.get_mut(&key) {
                            mark_user_held(st, gen);
                        }
                    });
                }
            }
        }
        Self { gate, key, gen }
    }

    /// Same as [`Self::new`], but the hold is marked before this returns.
    /// Telegram attaches this before the silent-mode 👀 awaits so `/stop`
    /// during that window still sees a live turn.
    pub async fn attach(gate: std::sync::Arc<TurnGate>, key: impl Into<String>, gen: u64) -> Self {
        let key = key.into();
        {
            let mut keys = gate.keys.lock().await;
            if let Some(st) = keys.get_mut(&key) {
                mark_user_held(st, gen);
            }
        }
        Self { gate, key, gen }
    }

    pub async fn finish(&self, stop: Option<RunStop>) -> Next {
        self.gate.finish_user_gen(&self.key, stop, self.gen).await
    }
}

impl Drop for InteractiveHold {
    fn drop(&mut self) {
        match self.gate.try_release_user(&self.key, self.gen) {
            TryRelease::Released | TryRelease::NotHeld => {}
            TryRelease::Busy => {
                let gate = std::sync::Arc::clone(&self.gate);
                let key = self.key.clone();
                let gen = self.gen;
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        gate.release_user(&key, gen).await;
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::Layer;

    fn input(t: &str) -> QueuedInput {
        QueuedInput {
            text: t.into(),
            ..Default::default()
        }
    }

    fn texts(v: &[QueuedInput]) -> Vec<&str> {
        v.iter().map(|i| i.text.as_str()).collect()
    }

    #[tokio::test]
    async fn silent_eyes_track_only_an_active_silent_turn() {
        let g = TurnGate::new();
        g.note_silent_eyes("k", 1).await;
        assert!(g.take_silent_eyes("k").await.is_empty());
        g.begin_silent_eyes("k").await;
        g.note_silent_eyes("k", 1).await;
        g.note_silent_eyes("k", 1).await;
        g.note_silent_eyes("k", 2).await;
        g.begin_silent_eyes("k").await;
        assert_eq!(g.take_silent_eyes("k").await, vec![1, 2]);
        g.note_silent_eyes("k", 3).await;
        assert!(g.take_silent_eyes("k").await.is_empty());
    }

    #[tokio::test]
    async fn residual_claim_queues_later_inbound_without_a_second_start() {
        let g = TurnGate::new();
        let started = g.submit_residual("k", input("first")).await;
        assert!(matches!(started, Submit::Start(_)));
        assert!(g.residual_active("k").await);
        assert!(g.interactive_active("k").await);
        assert!(matches!(
            g.submit("k", input("later")).await,
            Submit::Accepted
        ));
        assert!(matches!(
            g.submit_residual("k", input("also")).await,
            Submit::Accepted
        ));
        assert!(!g.try_begin_residual("k").await);
        g.end_residual("k").await;
        assert!(!g.residual_active("k").await);
        assert!(
            g.interactive_active("k").await,
            "ending residual does not free the lane"
        );
    }

    #[tokio::test]
    async fn idle_starts_then_queues_up_to_cap_then_refuses() {
        let g = TurnGate::new();
        assert!(
            matches!(g.submit("k", input("a")).await, Submit::Start((v, _)) if texts(&v) == ["a"])
        );
        for i in 0..QUEUE_CAP {
            assert!(matches!(
                g.submit("k", input(&i.to_string())).await,
                Submit::Accepted
            ));
        }
        match g.submit("k", input("11th")).await {
            Submit::Full(back) => assert_eq!(back.text, "11th"),
            other => panic!("expected Full, got {other:?}"),
        }
        assert_eq!(
            g.pending_len("k").await,
            QUEUE_CAP,
            "refused item not stored"
        );
    }

    #[tokio::test]
    async fn drain_returns_fifo_for_user_turn_only() {
        let g = TurnGate::new();
        g.submit("k", input("start")).await;
        g.submit("k", input("1")).await;
        g.submit("k", input("2")).await;
        assert_eq!(texts(&g.drain("k").await), ["1", "2"]);
        assert!(g.drain("k").await.is_empty());
    }

    #[tokio::test]
    async fn finish_starts_one_turn_with_all_leftovers_then_idles() {
        let g = TurnGate::new();
        g.submit("k", input("start")).await;
        g.submit("k", input("1")).await;
        g.submit("k", input("2")).await;
        match g.finish_user("k", Some(RunStop::FinalResponse)).await {
            Next::User {
                inputs,
                auto_continue,
                ..
            } => {
                assert_eq!(texts(&inputs), ["1", "2"]);
                assert!(!auto_continue);
            }
            other => panic!("{other:?}"),
        }
        assert!(g.is_active("k").await);
        assert!(matches!(
            g.finish_user("k", Some(RunStop::FinalResponse)).await,
            Next::Idle
        ));
        assert!(!g.is_active("k").await);
    }

    #[tokio::test]
    async fn errored_turn_still_runs_leftovers() {
        let g = TurnGate::new();
        g.submit("k", input("start")).await;
        g.submit("k", input("1")).await;
        assert!(matches!(g.finish_user("k", None).await, Next::User { .. }));
    }

    #[tokio::test]
    async fn max_iterations_auto_continues_once_then_step_limit() {
        let g = TurnGate::new();
        g.submit("k", input("start")).await;
        g.submit("k", input("1")).await;
        g.submit("k", input("2")).await;
        match g.finish_user("k", Some(RunStop::MaxIterations)).await {
            Next::User {
                inputs,
                auto_continue,
                ..
            } => {
                assert_eq!(texts(&inputs), ["1", "2"]);
                assert!(auto_continue);
            }
            other => panic!("{other:?}"),
        }
        // The auto turn also stops at the limit with 3 waiting → no third turn.
        for t in ["3", "4", "5"] {
            g.submit("k", input(t)).await;
        }
        match g.finish_user("k", Some(RunStop::MaxIterations)).await {
            Next::StepLimit { n } => assert_eq!(n, 3),
            other => panic!("{other:?}"),
        }
        assert!(!g.is_active("k").await, "idle with the queue kept");
        assert_eq!(g.pending_len("k").await, 3);
        assert!(step_limit_text(3).contains("you still have 3 messages waiting"));
        assert_ne!(step_limit_text(3), QUEUE_FULL_TEXT);

        // Next user message: pending + new, arrival order; guard reset.
        match g.submit("k", input("6")).await {
            Submit::Start((v, _)) => assert_eq!(texts(&v), ["3", "4", "5", "6"]),
            other => panic!("{other:?}"),
        }
        g.submit("k", input("7")).await;
        assert!(matches!(
            g.finish_user("k", Some(RunStop::MaxIterations)).await,
            Next::User {
                auto_continue: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn final_response_resets_the_guard() {
        let g = TurnGate::new();
        g.submit("k", input("start")).await;
        g.submit("k", input("1")).await;
        g.finish_user("k", Some(RunStop::MaxIterations)).await; // auto turn
        g.submit("k", input("2")).await;
        // auto turn answers normally → its leftovers start a plain turn
        assert!(matches!(
            g.finish_user("k", Some(RunStop::FinalResponse)).await,
            Next::User {
                auto_continue: false,
                ..
            }
        ));
        g.submit("k", input("3")).await;
        assert!(matches!(
            g.finish_user("k", Some(RunStop::MaxIterations)).await,
            Next::User {
                auto_continue: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn clear_drops_queue_and_removes_temp_dirs() {
        let g = TurnGate::new();
        let dir = tempfile::tempdir().unwrap().keep();
        g.submit("k", input("start")).await;
        for t in ["1", "2"] {
            g.submit("k", input(t)).await;
        }
        g.submit(
            "k",
            QueuedInput {
                text: "3".into(),
                temp_dir: Some(dir.clone()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(g.clear("k").await, 3);
        assert_eq!(g.pending_len("k").await, 0);
        assert!(!dir.exists());
        assert_eq!(g.clear("other").await, 0);
    }

    #[tokio::test]
    async fn keys_are_isolated() {
        let g = TurnGate::new();
        assert!(matches!(g.submit("a", input("x")).await, Submit::Start(_)));
        assert!(matches!(g.submit("b", input("y")).await, Submit::Start(_)));
    }

    /// No-slip: an enqueue racing `finish` is either drained into the next
    /// turn or starts its own — never lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn enqueue_racing_finish_is_never_lost() {
        for round in 0..200 {
            let g = std::sync::Arc::new(TurnGate::new());
            g.submit("k", input("start")).await;
            let g2 = g.clone();
            let sub = tokio::spawn(async move {
                tokio::task::yield_now().await;
                g2.submit("k", input("late")).await
            });
            let fin = g.finish_user("k", Some(RunStop::FinalResponse)).await;
            let sub = sub.await.unwrap();
            let seen = match (&fin, &sub) {
                (Next::User { inputs, .. }, Submit::Accepted) => texts(inputs) == ["late"],
                (Next::Idle, Submit::Start((v, _))) => texts(v) == ["late"],
                _ => false,
            };
            assert!(seen, "round {round}: lost message ({fin:?}, {sub:?})");
        }
    }

    #[tokio::test]
    async fn begin_scheduled_on_idle_marks_active() {
        let g = TurnGate::new();
        g.begin_scheduled("k").await;
        assert!(g.is_active("k").await);
        assert!(g.scheduled_active("k").await);
        assert!(matches!(g.finish_scheduled("k").await, Next::Idle));
        assert!(!g.is_active("k").await);
    }

    #[tokio::test]
    async fn begin_scheduled_waits_until_user_finish_never_two_active() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let g = Arc::new(TurnGate::new());
        assert!(matches!(
            g.submit("k", input("start")).await,
            Submit::Start(_)
        ));

        let started = Arc::new(AtomicBool::new(false));
        let g2 = g.clone();
        let started2 = started.clone();
        let waiter = tokio::spawn(async move {
            g2.begin_scheduled("k").await;
            started2.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !started.load(Ordering::SeqCst),
            "scheduled must wait behind active user"
        );
        // User message while waiting still queues (gate busy).
        assert!(matches!(
            g.submit("k", input("mid")).await,
            Submit::Accepted
        ));
        assert_eq!(g.pending_len("k").await, 1);

        match g.finish_user("k", Some(RunStop::FinalResponse)).await {
            Next::Scheduled => {}
            other => panic!("expected Scheduled handoff, got {other:?}"),
        }
        waiter.await.unwrap();
        assert!(started.load(Ordering::SeqCst));
        assert!(g.is_active("k").await, "scheduled owns the key");
        // Leftover pending waits behind the scheduled turn (Decision 5.1).
        assert_eq!(g.pending_len("k").await, 1);
        // Scheduled lane has no steer drain; leftovers are not injected into it.
        assert!(g.drain("k").await.is_empty());
        assert!(g.drain_for("k", TurnKind::Scheduled).await.is_empty());
        assert!(!g.interactive_active("k").await);

        match g.finish_scheduled("k").await {
            Next::User { inputs, .. } => assert_eq!(texts(&inputs), ["mid"]),
            other => panic!("{other:?}"),
        }
    }

    /// #338: schedule-busy inbound starts the interactive lane. It is not a
    /// steer into the schedule, and it is not held until the job finishes.
    /// A later message steers only that interactive lane.
    #[tokio::test]
    async fn schedule_busy_inbound_starts_interactive_not_schedule_steer() {
        let g = TurnGate::new();
        g.begin_scheduled("k").await;
        assert!(g.scheduled_active("k").await);
        assert!(!g.interactive_active("k").await);

        match g.submit("k", input("hello")).await {
            Submit::Start((v, _)) => assert_eq!(texts(&v), ["hello"]),
            other => panic!("expected interactive Start, got {other:?}"),
        }
        assert!(g.interactive_active("k").await);
        assert!(g.scheduled_active("k").await, "schedule keeps its lane");
        assert_eq!(g.pending_len("k").await, 0);
        assert!(
            g.drain_for("k", TurnKind::Scheduled).await.is_empty(),
            "schedule lane has no steer drain"
        );

        assert!(matches!(
            g.submit("k", input("more")).await,
            Submit::Accepted
        ));
        assert!(g.drain_for("k", TurnKind::Scheduled).await.is_empty());
        assert_eq!(texts(&g.drain("k").await), ["more"]);

        // Schedule ending must not take the interactive lane down with it.
        assert!(matches!(g.finish_scheduled("k").await, Next::Idle));
        assert!(g.interactive_active("k").await);
        assert!(!g.scheduled_active("k").await);
        assert!(matches!(
            g.finish_user("k", Some(RunStop::FinalResponse)).await,
            Next::Idle
        ));
        assert!(!g.is_active("k").await);
    }

    /// Steer (👀 / Accepted) only when the interactive lane itself is busy.
    #[tokio::test]
    async fn steer_only_when_interactive_lane_is_busy() {
        let g = TurnGate::new();
        g.begin_scheduled("sched").await;
        assert!(matches!(
            g.submit("sched", input("a")).await,
            Submit::Start(_)
        ));
        assert!(matches!(
            g.submit("sched", input("b")).await,
            Submit::Accepted
        ));
        assert!(matches!(
            g.submit("sched", input("c")).await,
            Submit::Accepted
        ));
        assert!(g.drain_for("sched", TurnKind::Scheduled).await.is_empty());
        assert_eq!(texts(&g.drain("sched").await), ["b", "c"]);

        let idle = TurnGate::new();
        assert!(matches!(
            idle.submit("u", input("start")).await,
            Submit::Start(_)
        ));
        assert!(matches!(
            idle.submit("u", input("mid")).await,
            Submit::Accepted
        ));
        assert_eq!(texts(&idle.drain("u").await), ["mid"]);
    }

    /// Schedule finish must not start a second interactive turn for messages
    /// that already belong to the running interactive lane.
    #[tokio::test]
    async fn schedule_finish_does_not_steal_interactive_queue() {
        let g = TurnGate::new();
        g.begin_scheduled("k").await;
        assert!(matches!(
            g.submit("k", input("chat")).await,
            Submit::Start(_)
        ));
        assert!(matches!(
            g.submit("k", input("later")).await,
            Submit::Accepted
        ));
        match g.finish_scheduled("k").await {
            Next::Idle => {}
            other => panic!("schedule finish stole the interactive queue: {other:?}"),
        }
        assert!(g.interactive_active("k").await);
        assert!(!g.scheduled_active("k").await);
        assert_eq!(texts(&g.drain("k").await), ["later"]);
    }

    /// Interactive finish while a schedule is running leaves the schedule lane up.
    #[tokio::test]
    async fn interactive_finish_leaves_scheduled_lane_running() {
        let g = TurnGate::new();
        g.begin_scheduled("k").await;
        assert!(matches!(
            g.submit("k", input("chat")).await,
            Submit::Start(_)
        ));
        assert!(matches!(
            g.finish_user("k", Some(RunStop::FinalResponse)).await,
            Next::Idle
        ));
        assert!(!g.interactive_active("k").await);
        assert!(g.scheduled_active("k").await);
        assert!(matches!(g.finish_scheduled("k").await, Next::Idle));
        assert!(!g.is_active("k").await);
    }

    /// Inbound racing the schedule's finish is never dropped and never steered
    /// into the schedule: it starts the interactive lane.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn inbound_racing_schedule_finish_starts_interactive() {
        for round in 0..100 {
            let g = std::sync::Arc::new(TurnGate::new());
            g.begin_scheduled("k").await;
            let g2 = g.clone();
            let sub = tokio::spawn(async move {
                tokio::task::yield_now().await;
                g2.submit("k", input("late")).await
            });
            let fin = g.finish_scheduled("k").await;
            let sub = sub.await.unwrap();
            let ok = match (&fin, &sub) {
                (Next::Idle, Submit::Start((v, _))) => texts(v) == ["late"],
                _ => false,
            };
            assert!(
                ok,
                "round {round}: inbound lost or steered ({fin:?}, {sub:?})"
            );
            assert!(g.interactive_active("k").await, "round {round}");
            assert!(!g.scheduled_active("k").await, "round {round}");
        }
    }

    /// Cap still applies to steers behind the interactive lane, including when
    /// a schedule is running beside it. The message that *starts* the lane
    /// does not consume a slot.
    #[tokio::test]
    async fn interactive_queue_cap_holds_while_schedule_runs() {
        let g = TurnGate::new();
        g.begin_scheduled("k").await;
        assert!(matches!(
            g.submit("k", input("start")).await,
            Submit::Start(_)
        ));
        for i in 0..QUEUE_CAP {
            assert!(matches!(
                g.submit("k", input(&i.to_string())).await,
                Submit::Accepted
            ));
        }
        match g.submit("k", input("overflow")).await {
            Submit::Full(back) => assert_eq!(back.text, "overflow"),
            other => panic!("expected Full, got {other:?}"),
        }
        assert_eq!(g.pending_len("k").await, QUEUE_CAP);
        assert!(g.drain_for("k", TurnKind::Scheduled).await.is_empty());
        assert_eq!(g.drain("k").await.len(), QUEUE_CAP);
    }

    #[tokio::test]
    async fn waiting_scheduled_before_leftover_pending() {
        let g = TurnGate::new();
        g.submit("k", input("start")).await;
        g.submit("k", input("left")).await;

        let g2 = std::sync::Arc::new(g);
        let g3 = g2.clone();
        let waiter = tokio::spawn(async move {
            g3.begin_scheduled("k").await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        match g2.finish_user("k", Some(RunStop::FinalResponse)).await {
            Next::Scheduled => {}
            other => panic!("scheduled ticket beats pending, got {other:?}"),
        }
        waiter.await.unwrap();
        assert_eq!(g2.pending_len("k").await, 1);
        assert!(g2.drain_for("k", TurnKind::Scheduled).await.is_empty());
        match g2.finish_scheduled("k").await {
            Next::User { inputs, .. } => assert_eq!(texts(&inputs), ["left"]),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn clear_keeps_waiting_scheduled_tickets() {
        let g = std::sync::Arc::new(TurnGate::new());
        g.submit("k", input("start")).await;
        g.submit("k", input("1")).await;
        g.submit("k", input("2")).await;

        let g2 = g.clone();
        let waiter = tokio::spawn(async move {
            g2.begin_scheduled("k").await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        assert_eq!(g.clear("k").await, 2, "clears user queue only");
        assert_eq!(g.pending_len("k").await, 0);

        match g.finish_user("k", Some(RunStop::Cancelled)).await {
            Next::Scheduled => {}
            other => panic!("waiting scheduled must survive /stop clear, got {other:?}"),
        }
        waiter.await.unwrap();
        assert!(g.is_active("k").await);
    }

    #[tokio::test]
    async fn clear_releases_stuck_interactive_lane() {
        let g = TurnGate::new();
        assert!(matches!(
            g.submit("k", input("stuck")).await,
            Submit::Start(_)
        ));
        g.submit("k", input("queued")).await;
        assert!(g.interactive_active("k").await);
        assert_eq!(g.clear("k").await, 1);
        assert!(
            !g.interactive_active("k").await,
            "/stop must flip a stuck user=true gate back to false"
        );
        assert!(!g.scheduled_active("k").await);
        match g.submit("k", input("next")).await {
            Submit::Start((v, _)) => assert_eq!(texts(&v), ["next"]),
            other => panic!("later message must start, not stay queued: {other:?}"),
        }
    }

    #[tokio::test]
    async fn clear_releases_user_lane_and_keeps_scheduled_lane() {
        let g = TurnGate::new();
        g.begin_scheduled("k").await;
        assert!(matches!(
            g.submit("k", input("chat")).await,
            Submit::Start(_)
        ));
        assert_eq!(g.clear("k").await, 0);
        assert!(!g.interactive_active("k").await);
        assert!(g.scheduled_active("k").await);
    }

    #[tokio::test]
    async fn interactive_hold_releases_gate_when_turn_task_panics() {
        let g = std::sync::Arc::new(TurnGate::new());
        let gen = match g.submit("bot:user", input("pdf")).await {
            Submit::Start((_, gen)) => gen,
            other => panic!("{other:?}"),
        };
        g.submit("bot:user", input("queued")).await;
        let g2 = std::sync::Arc::clone(&g);
        let task = tokio::spawn(async move {
            let _hold = InteractiveHold::new(g2, "bot:user", gen);
            panic!("pdf-extract");
        });
        assert!(task.await.expect_err("turn task panics").is_panic());
        assert!(
            !g.interactive_active("bot:user").await,
            "panic must release the interactive gate"
        );
        match g.submit("bot:user", input("next")).await {
            Submit::Start((v, _)) => assert_eq!(texts(&v), ["queued", "next"]),
            other => panic!("later message must be processed, not only queued: {other:?}"),
        }
    }

    #[tokio::test]
    async fn panic_drop_hands_waiting_schedule_the_lane() {
        let g = std::sync::Arc::new(TurnGate::new());
        let gen = match g.submit("k", input("pdf")).await {
            Submit::Start((_, gen)) => gen,
            other => panic!("{other:?}"),
        };
        let g2 = std::sync::Arc::clone(&g);
        let waiter = tokio::spawn(async move {
            g2.begin_scheduled("k").await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let g3 = std::sync::Arc::clone(&g);
        let task = tokio::spawn(async move {
            let _hold = InteractiveHold::new(g3, "k", gen);
            panic!("pdf-extract");
        });
        assert!(task.await.expect_err("panic").is_panic());
        waiter.await.unwrap();
        assert!(g.scheduled_active("k").await);
        assert!(!g.interactive_active("k").await);
    }

    #[tokio::test]
    async fn clear_with_live_hold_keeps_the_lane_until_finish() {
        let g = std::sync::Arc::new(TurnGate::new());
        let gen = match g.submit("k", input("old")).await {
            Submit::Start((_, gen)) => gen,
            other => panic!("{other:?}"),
        };
        let hold = InteractiveHold::attach(std::sync::Arc::clone(&g), "k", gen).await;
        assert_eq!(g.clear("k").await, 0);
        assert!(
            g.interactive_active("k").await,
            "/stop must not idle a live turn before it finishes"
        );
        assert!(matches!(
            hold.finish(Some(RunStop::Cancelled)).await,
            Next::Idle
        ));
        assert!(!g.interactive_active("k").await);
        drop(hold);
        assert!(!g.interactive_active("k").await);
    }

    #[tokio::test]
    async fn stale_finish_after_stuck_clear_does_not_clobber_a_newer_turn() {
        let g = std::sync::Arc::new(TurnGate::new());
        let gen = match g.submit("k", input("old")).await {
            Submit::Start((_, gen)) => gen,
            other => panic!("{other:?}"),
        };
        assert_eq!(g.clear("k").await, 0);
        assert!(!g.interactive_active("k").await);
        let hold = InteractiveHold::new(std::sync::Arc::clone(&g), "k", gen);
        let _new_gen = match g.submit("k", input("new")).await {
            Submit::Start((v, gen)) => {
                assert_eq!(texts(&v), ["new"]);
                gen
            }
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            hold.finish(Some(RunStop::Cancelled)).await,
            Next::Idle
        ));
        assert!(g.interactive_active("k").await);
        drop(hold);
        assert!(
            g.interactive_active("k").await,
            "dropping the stopped hold must not release the newer turn"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scheduled_waiter_returns_within_cap_while_interactive_held() {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let subscriber =
            tracing_subscriber::registry().with(LogCapture(std::sync::Arc::clone(&lines)));
        let _guard = tracing::subscriber::set_default(subscriber);

        let g = TurnGate::new();
        assert!(matches!(
            g.submit("k", input("hold")).await,
            Submit::Start(_)
        ));
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            g.begin_scheduled_bounded(
                "k",
                ScheduledLaneWait {
                    timeout: Duration::from_millis(200),
                    task_id: "task-a",
                    log_every: Duration::from_secs(60),
                },
            ),
        )
        .await
        .expect("scheduled waiter must return within the cap, not wait forever");
        assert!(matches!(outcome, LaneWaitOutcome::TimedOut { .. }));
        assert!(
            g.interactive_active("k").await,
            "timeout must not preempt the interactive lane"
        );
        assert!(!g.scheduled_active("k").await);
        assert!(!g.has_waiting_scheduled().await);
        let text = lines.lock().expect("lines").join("\n");
        assert!(
            text.contains("scheduled_run waiting for lane"),
            "waiting must be logged, got {text}"
        );
        assert!(text.contains("task-a"), "got {text}");
        assert!(text.contains("interactive"), "got {text}");
        assert!(text.contains("waited_secs"), "got {text}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn waiting_log_repeats_while_the_lane_stays_busy() {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let subscriber =
            tracing_subscriber::registry().with(LogCapture(std::sync::Arc::clone(&lines)));
        let _guard = tracing::subscriber::set_default(subscriber);

        let g = TurnGate::new();
        g.submit("k", input("hold")).await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            g.begin_scheduled_bounded(
                "k",
                ScheduledLaneWait {
                    timeout: Duration::from_millis(500),
                    task_id: "pulse",
                    log_every: Duration::from_millis(100),
                },
            ),
        )
        .await
        .expect("cap");
        assert!(matches!(outcome, LaneWaitOutcome::TimedOut { .. }));
        let text = lines.lock().expect("lines").join("\n");
        let waits = text.matches("scheduled_run waiting for lane").count();
        assert!(
            waits >= 2,
            "waiting line at start and again while waiting, got {waits}: {text}"
        );
    }

    #[tokio::test]
    async fn bounded_wait_expiry_leaves_scheduled_unset_and_keeps_other_waiters() {
        let g = std::sync::Arc::new(TurnGate::new());
        assert!(matches!(
            g.submit("k", input("hold")).await,
            Submit::Start(_)
        ));

        let g_a = std::sync::Arc::clone(&g);
        let a = tokio::spawn(async move {
            g_a.begin_scheduled_bounded(
                "k",
                ScheduledLaneWait {
                    timeout: Duration::from_millis(400),
                    task_id: "a",
                    log_every: Duration::from_secs(60),
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(g.has_waiting_scheduled().await);

        let g_b = std::sync::Arc::clone(&g);
        let b_acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&b_acquired);
        let b = tokio::spawn(async move {
            let outcome = g_b
                .begin_scheduled_bounded(
                    "k",
                    ScheduledLaneWait {
                        timeout: Duration::from_secs(5),
                        task_id: "b",
                        log_every: Duration::from_secs(60),
                    },
                )
                .await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            outcome
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(g.waiting_scheduled_len().await, 2);

        let a_out = tokio::time::timeout(Duration::from_secs(2), a)
            .await
            .expect("first waiter must hit the cap")
            .unwrap();
        assert!(matches!(a_out, LaneWaitOutcome::TimedOut { .. }));
        assert!(
            !g.scheduled_active("k").await,
            "expiry must leave scheduled unset"
        );
        assert!(g.interactive_active("k").await);
        assert_eq!(
            g.waiting_scheduled_len().await,
            1,
            "the other waiter must stay queued"
        );
        assert!(!b_acquired.load(std::sync::atomic::Ordering::SeqCst));

        match g.finish_user("k", Some(RunStop::FinalResponse)).await {
            Next::Scheduled => {}
            other => panic!("remaining waiter should take the lane, got {other:?}"),
        }
        let b_out = tokio::time::timeout(Duration::from_secs(2), b)
            .await
            .expect("second waiter must be released, not dropped")
            .unwrap();
        assert_eq!(b_out, LaneWaitOutcome::Acquired);
        assert!(g.scheduled_active("k").await);
        assert!(!g.interactive_active("k").await);
    }

    #[test]
    fn lane_watchdog_warns_only_when_waiting_and_llm_is_silent_past_the_cap() {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let subscriber =
            tracing_subscriber::registry().with(LogCapture(std::sync::Arc::clone(&lines)));
        let _guard = tracing::subscriber::set_default(subscriber);

        assert!(!scheduled_lane_watchdog_due(false, 9_999, 1800));
        assert!(!scheduled_lane_watchdog_due(true, 1800, 1800));
        assert!(scheduled_lane_watchdog_due(true, 1801, 1800));
        warn_scheduled_lane_watchdog(1801, 1800);
        let text = lines.lock().expect("lines").join("\n");
        assert!(
            text.contains("scheduled_run watchdog: waiting for lane with no llm_call"),
            "got {text}"
        );
        assert!(text.contains("1801"), "got {text}");
    }

    struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    struct VisitMsg<'a>(&'a mut String);

    impl tracing::field::Visit for VisitMsg<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write;
            let _ = write!(self.0, "{}={value:?} ", field.name());
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            use std::fmt::Write;
            let _ = write!(self.0, "{}={value} ", field.name());
        }

        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            use std::fmt::Write;
            let _ = write!(self.0, "{}={value} ", field.name());
        }

        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            use std::fmt::Write;
            let _ = write!(self.0, "{}={value} ", field.name());
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for LogCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut buf = String::new();
            event.record(&mut VisitMsg(&mut buf));
            self.0.lock().expect("log capture").push(buf);
        }
    }
}
