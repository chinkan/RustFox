//! Run and stop ADR-0069 background jobs.
//!
//! The interactive user lane and `chat_busy` are not held after the ACK.
//! A later #460 compiler job calls [`crate::background::Hub::admit`] the same way.

use std::sync::Arc;

use anyhow::Result;
use rusqlite::OptionalExtension;
use teloxide::types::ChatId;

use crate::agent::{session_key, Agent, CancelLane, RunStop};
use crate::background::{self, Admission, AdmitRequest, BoundPart};
use crate::llm::{ChatMessage, MessageContent};
use crate::platform::IncomingMessage;
use crate::tool_registry::ToolUiMode;

pub struct StopOutcome {
    pub reply: String,
    pub cancelled: bool,
}

struct BgJob {
    id: String,
    prompt: String,
    platform: String,
    bot_id: String,
    chat_id: String,
    user_id: String,
    user_name: String,
    attachments_json: String,
    temp_dir: Option<String>,
    voice_origin: bool,
    voice_spoken_lang: Option<String>,
    session_key: String,
}

impl Agent {
    pub async fn stop_session(&self, bot_id: &str, user_id: &str) -> StopOutcome {
        let key = session_key(bot_id, user_id);
        let main_busy = self.turn_gate.interactive_active(&key).await
            || self.interactive_token_live(bot_id, user_id).await;
        let pending = self.turn_gate.pending_len(&key).await;
        let running = self
            .background
            .most_recent_running(&key)
            .await
            .ok()
            .flatten();
        let choice = background::choose_stop(main_busy, pending, running.is_some());
        match choice {
            background::StopChoice::BusyMain => self.stop_busy_main(bot_id, user_id, &key).await,
            background::StopChoice::CancelBackground => {
                let Some((id, goal)) = running else {
                    return StopOutcome {
                        reply: background::nothing_stoppable_reply().to_string(),
                        cancelled: false,
                    };
                };
                self.stop_one_background(&key, &id, &goal).await
            }
            background::StopChoice::ClearPendingOnly => {
                let n = self.turn_gate.clear(&key).await;
                StopOutcome {
                    reply: background::pending_only_reply(n),
                    cancelled: false,
                }
            }
            background::StopChoice::Nothing => StopOutcome {
                reply: background::nothing_stoppable_reply().to_string(),
                cancelled: false,
            },
        }
    }

    async fn stop_busy_main(&self, bot_id: &str, user_id: &str, key: &str) -> StopOutcome {
        let _ = self.cancel_registry.cancel_scope(key).await;
        let _ = self
            .cancel_lanes(bot_id, user_id, &[CancelLane::Interactive])
            .await;
        let n = self.turn_gate.clear(key).await;
        if !self.turn_gate.scheduled_active(key).await {
            let _ = self.cancel_supervisor_session(bot_id, user_id).await;
        }
        StopOutcome {
            reply: background::busy_stop_reply(n),
            cancelled: true,
        }
    }

    async fn stop_one_background(&self, key: &str, id: &str, goal: &str) -> StopOutcome {
        let effect = background::cancel_owned_db(&self.memory, key, id)
            .await
            .ok()
            .flatten();
        if effect.as_ref().is_some_and(|row| row.signal) {
            self.background.fire(id).await;
            let _ = self
                .cancel_registry
                .cancel_scope(&background::background_scope(id))
                .await;
        }
        StopOutcome {
            reply: background::idle_stopped_reply(goal),
            cancelled: true,
        }
    }

    pub(crate) async fn interactive_token_live(&self, bot_id: &str, user_id: &str) -> bool {
        let map = self.cancel_token_registry.lock().await;
        map.contains_key(&crate::agent::cancel_key(
            bot_id,
            user_id,
            CancelLane::Interactive,
        ))
    }

    pub(crate) fn background_auth_ok(&self, platform: &str, bot_id: &str, user_id: &str) -> bool {
        if platform == "web" {
            return user_id == self.config.portal.user_name;
        }
        let Ok(uid) = user_id.parse::<u64>() else {
            return false;
        };
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        if let Some(bot) = self.config.bots.iter().find(|bot| bot.id == bot_id) {
            return crate::platform::user_may_send_message(&bot.allowed_user_ids, uid);
        }
        crate::platform::user_may_send_message(&self.config.telegram.allowed_user_ids, uid)
    }

    /// Admit a long turn, persist the notice, deliver it, and spawn when a slot is free.
    pub async fn start_background_turn(self: &Arc<Self>, req: AdmitRequest) -> Result<String> {
        let temp_dir = req.temp_dir.clone();
        let platform = req.platform.clone();
        let bot_id = req.bot_id.clone();
        let chat_id = req.chat_id.clone();
        let user_id = req.user_id.clone();
        let admitted = self.background.admit(req).await?;
        if matches!(admitted, Admission::Refused { .. }) {
            background::cleanup_temp(temp_dir.as_deref()).await;
        }
        let (notice, job_id, bind, spawn) = match admitted {
            Admission::Started { id, ack } => {
                self.background.begin_live(&id).await;
                let job = self.job_from_row(&id).await?;
                (ack, Some(id), Some(BoundPart::Ack), job)
            }
            Admission::Queued {
                id, announcement, ..
            } => (announcement, Some(id), Some(BoundPart::Queue), None),
            Admission::Refused { text } => (text, None, None, None),
        };
        if let Some(id) = &job_id {
            self.save_visible(&platform, &bot_id, &user_id, "assistant", &notice, Some(id))
                .await;
        }
        let message_id = self
            .deliver_surface(&platform, &bot_id, &chat_id, &notice)
            .await;
        if let (Some(id), Some(bind), Some(message_id)) = (&job_id, bind, message_id) {
            self.background
                .note_message(id, bind, message_id)
                .await
                .ok();
        }
        if let Some(id) = &job_id {
            let kind = if spawn.is_some() {
                BoundPart::Ack
            } else {
                BoundPart::Queue
            };
            self.background.mark_delivered(id, kind).await.ok();
        }
        if let Some(job) = spawn {
            self.spawn_background(job);
        }
        Ok(notice)
    }

    fn spawn_background(self: &Arc<Self>, job: BgJob) {
        let agent = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = agent.run_background(job).await {
                tracing::error!(error = %e, "background job ended with an error");
            }
        });
    }

    async fn run_background(self: &Arc<Self>, job: BgJob) -> Result<()> {
        self.background.begin_live(&job.id).await;
        self.save_visible(
            &job.platform,
            &job.bot_id,
            &job.user_id,
            "user",
            &job.prompt,
            Some(&job.id),
        )
        .await;
        let incoming = IncomingMessage {
            platform: job.platform.clone(),
            bot_id: job.bot_id.clone(),
            user_id: job.user_id.clone(),
            chat_id: job.chat_id.clone(),
            user_name: job.user_name.clone(),
            text: job.prompt.clone(),
            attachments: background::attachments_from_json(&job.attachments_json),
            schedule_id: None,
            device_id: None,
            device_room: None,
            device_fw: None,
            voice_origin: job.voice_origin,
            voice_spoken_lang: job.voice_spoken_lang.clone(),
            event_fired: false,
            background_task_id: Some(job.id.clone()),
        };
        let ran = self
            .process_message_outcome(&incoming, None, None, ToolUiMode::Silent, None, None)
            .await;
        let (proposed, reason, deliver_text) = match &ran {
            Ok(outcome) if outcome.stop == RunStop::Cancelled => ("cancelled", None, None),
            Ok(outcome) => ("done", None, Some(outcome.text.clone())),
            Err(err) => ("failed", Some(crate::llm::user_facing_llm_error(err)), None),
        };
        let finished =
            background::finish_job(&self.memory, &job.id, proposed, reason.as_deref()).await?;
        if finished.applied && finished.status == "done" {
            if let Some(text) = deliver_text
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                self.deliver_result(&job, text).await;
            }
        } else if finished.applied && finished.status == "failed" {
            let goal = self
                .background
                .goal_of(&job.id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "background task".to_string());
            let why = reason.unwrap_or_else(|| "failed".to_string());
            let text = format!("Background task failed: {goal}. {why}");
            self.deliver_result(&job, &text).await;
        }
        background::cleanup_temp(job.temp_dir.as_deref()).await;
        self.background.end_live(&job.id).await;
        self.promote_next(&job.session_key).await;
        Ok(())
    }

    async fn deliver_result(&self, job: &BgJob, text: &str) {
        if self
            .background
            .result_already_delivered(&job.id)
            .await
            .unwrap_or(false)
        {
            return;
        }
        let message_id = self
            .deliver_surface(&job.platform, &job.bot_id, &job.chat_id, text)
            .await;
        self.save_visible(
            &job.platform,
            &job.bot_id,
            &job.user_id,
            "assistant",
            text,
            Some(&job.id),
        )
        .await;
        if let Some(message_id) = message_id {
            self.background
                .note_message(&job.id, BoundPart::Result, message_id)
                .await
                .ok();
        }
        for _ in 0..2 {
            if self
                .background
                .mark_delivered(&job.id, BoundPart::Result)
                .await
                .is_ok()
            {
                break;
            }
        }
    }

    async fn promote_next(self: &Arc<Self>, session_key: &str) {
        let Some((platform, bot_id, user_id)) =
            next_queued_owner(&self.memory, session_key, self.background.epoch()).await
        else {
            return;
        };
        if !self.background_auth_ok(&platform, &bot_id, &user_id) {
            return;
        }
        let promoted = match self.background.promote(session_key, true).await {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(error = %err, "background promote failed");
                return;
            }
        };
        self.background.begin_live(&promoted.id).await;
        self.save_visible(
            &promoted.platform,
            &promoted.bot_id,
            &promoted.user_id,
            "assistant",
            &promoted.ack,
            Some(&promoted.id),
        )
        .await;
        let message_id = self
            .deliver_surface(
                &promoted.platform,
                &promoted.bot_id,
                &promoted.chat_id,
                &promoted.ack,
            )
            .await;
        if let Some(message_id) = message_id {
            self.background
                .note_message(&promoted.id, BoundPart::Ack, message_id)
                .await
                .ok();
        }
        self.background
            .mark_delivered(&promoted.id, BoundPart::Ack)
            .await
            .ok();
        let job = BgJob {
            id: promoted.id,
            prompt: promoted.text,
            platform: promoted.platform,
            bot_id: promoted.bot_id,
            chat_id: promoted.chat_id,
            user_id: promoted.user_id,
            user_name: promoted.user_name,
            attachments_json: promoted.attachments_json,
            temp_dir: promoted.temp_dir,
            voice_origin: promoted.voice_origin,
            voice_spoken_lang: promoted.voice_spoken_lang,
            session_key: promoted.session_key,
        };
        self.spawn_background(job);
    }

    /// Mark in-flight jobs failed after process start. Queued rows stay queued.
    pub async fn notify_interrupted_background(&self) -> Result<()> {
        let jobs = background::fail_interrupted(&self.memory).await?;
        for job in jobs {
            let text = format!(
                "Background task failed: {}. {}",
                job.goal,
                background::INTERRUPTED_PROCESS_RESTART
            );
            let message_id = self
                .deliver_surface(&job.platform, &job.bot_id, &job.chat_id, &text)
                .await;
            self.save_visible(
                &job.platform,
                &job.bot_id,
                &job.user_id,
                "assistant",
                &text,
                Some(&job.id),
            )
            .await;
            if let Some(message_id) = message_id {
                self.background
                    .note_message(&job.id, BoundPart::Result, message_id)
                    .await
                    .ok();
            }
        }
        Ok(())
    }

    pub(crate) async fn fire_background_cancel(&self, id: &str) {
        self.background.fire(id).await;
        let _ = self
            .cancel_registry
            .cancel_scope(&background::background_scope(id))
            .await;
    }

    pub(crate) async fn finish_background_loop(
        &self,
        background_id: &Option<String>,
        container: &mut crate::loop_runner::MessageContainer,
    ) {
        let Some(id) = background_id else {
            return;
        };
        let snap = container.messages_snapshot();
        if let Err(err) = background::record_transcript(&self.memory, id, &snap).await {
            tracing::warn!(error = %err, %id, "background transcript write failed");
        }
        self.background.end_live(id).await;
    }

    async fn job_from_row(&self, id: &str) -> Result<Option<BgJob>> {
        let conn = self.memory.connection();
        let conn = conn.lock().await;
        let row = conn
            .query_row(
                "SELECT prompt, platform, bot_id, chat_id, user_id, user_name, attachments_json,
                        temp_dir, voice_origin, voice_spoken_lang, session_key
                 FROM background_tasks WHERE id = ?1",
                rusqlite::params![id],
                |row| {
                    Ok(BgJob {
                        id: id.to_string(),
                        prompt: row.get(0)?,
                        platform: row.get(1)?,
                        bot_id: row.get(2)?,
                        chat_id: row.get(3)?,
                        user_id: row.get(4)?,
                        user_name: row.get(5)?,
                        attachments_json: row.get(6)?,
                        temp_dir: row.get(7)?,
                        voice_origin: row.get::<_, i64>(8)? != 0,
                        voice_spoken_lang: row.get(9)?,
                        session_key: row.get(10)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    async fn save_visible(
        &self,
        platform: &str,
        bot_id: &str,
        user_id: &str,
        role: &str,
        text: &str,
        task_id: Option<&str>,
    ) {
        let claim = platform != "web"
            && crate::config::Config::bot_claims_legacy_default(&self.config.bots, bot_id);
        let conversation_id = match self
            .memory
            .get_or_create_conversation_with_claim(platform, bot_id, user_id, claim)
            .await
        {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!(error = %err, "background conversation lookup failed");
                return;
            }
        };
        let message = ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::from_text(text)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        if let Err(err) = self
            .memory
            .save_message_linked(&conversation_id, &message, task_id)
            .await
        {
            tracing::warn!(error = %err, "background visible message save failed");
        }
    }

    async fn deliver_surface(
        &self,
        platform: &str,
        bot_id: &str,
        chat_id: &str,
        text: &str,
    ) -> Option<i32> {
        if platform == "web" || text.trim().is_empty() {
            return None;
        }
        let Ok(chat) = chat_id.parse::<i64>() else {
            return None;
        };
        let bot = {
            let guard = self
                .telegram_bots
                .read()
                .unwrap_or_else(|err| err.into_inner());
            if guard.is_empty() {
                Some(Arc::clone(&self.bot))
            } else {
                crate::scheduler::reminders::owning_bot(bot_id, &guard).cloned()
            }
        };
        let Some(bot) = bot else {
            tracing::warn!(%bot_id, "background delivery has no Telegram bot for this id");
            return None;
        };
        match crate::platform::telegram::send_background_notice(
            &bot,
            ChatId(chat),
            text,
            &self.memory,
        )
        .await
        {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!(error = %err, "background Telegram delivery failed");
                None
            }
        }
    }
}

async fn next_queued_owner(
    memory: &crate::memory::MemoryStore,
    session_key: &str,
    epoch: &str,
) -> Option<(String, String, String)> {
    let conn = memory.connection();
    let conn = conn.lock().await;
    conn.query_row(
        "SELECT platform, bot_id, user_id FROM background_tasks
         WHERE session_key = ?1 AND status = 'queued' AND process_epoch = ?2
         ORDER BY enqueued_at ASC, rowid ASC LIMIT 1",
        rusqlite::params![session_key, epoch],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .ok()
    .flatten()
}
