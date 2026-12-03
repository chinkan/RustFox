use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use uuid::Uuid;

use super::MemoryStore;
use crate::llm::{ChatMessage, MessageContent};

/// Cast a &[f32] to &[u8] for SQLite blob storage
pub(crate) fn f32_slice_to_bytes(floats: &[f32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(floats.as_ptr() as *const u8, floats.len() * 4) }
}

/// Cast Vec<f32> to Vec<u8> for SQLite blob storage
pub(crate) fn f32_vec_to_bytes(floats: &[f32]) -> Vec<u8> {
    f32_slice_to_bytes(floats).to_vec()
}

impl MemoryStore {
    /// Get or create an active (non-archived) conversation for a platform+bot+user.
    /// Empty `bot_id` is normalized to `"default"`. If all existing conversations for
    /// that triple are archived, a new one is created.
    ///
    /// **Legacy claim/remap:** migration backfills pre-§7.3 rows to `bot_id = "default"`.
    /// Callers that know install topology should use
    /// [`Self::get_or_create_conversation_with_claim`] with
    /// [`crate::config::Config::bot_claims_legacy_default`]. This convenience
    /// path claims only for `"main"` (multi-bot §7.3 default).
    pub async fn get_or_create_conversation(
        &self,
        platform: &str,
        bot_id: &str,
        user_id: &str,
    ) -> Result<String> {
        let claim_legacy = crate::platform::normalize_bot_id(bot_id) == "main";
        self.get_or_create_conversation_with_claim(platform, bot_id, user_id, claim_legacy)
            .await
    }

    /// Like [`Self::get_or_create_conversation`], but `claim_legacy` controls whether
    /// a miss remaps the active `(platform, "default", user_id)` row onto this
    /// `bot_id` (so upgrade history is not orphaned).
    ///
    /// Use [`crate::config::Config::bot_claims_legacy_default`] for the PO-locked
    /// policy (sole custom id claims; multi-bot only `"main"`; secondary never).
    pub async fn get_or_create_conversation_with_claim(
        &self,
        platform: &str,
        bot_id: &str,
        user_id: &str,
        claim_legacy: bool,
    ) -> Result<String> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;

        // Try to find an existing active conversation
        let existing: Option<String> = conn
            .query_row(
                "SELECT id FROM conversations
                 WHERE platform = ?1 AND bot_id = ?2 AND user_id = ?3
                   AND (is_archived IS NULL OR is_archived = 0)
                 ORDER BY updated_at DESC LIMIT 1",
                rusqlite::params![platform, bot_id, user_id],
                |row| row.get(0),
            )
            .ok();

        if let Some(id) = existing {
            return Ok(id);
        }

        // Legacy claim: remap active default-row to this bot_id when allowed.
        // `"default"` looking up `"default"` already returned above if present.
        if claim_legacy && bot_id != crate::platform::DEFAULT_BOT_ID {
            let legacy: Option<String> = conn
                .query_row(
                    "SELECT id FROM conversations
                     WHERE platform = ?1 AND bot_id = ?2 AND user_id = ?3
                       AND (is_archived IS NULL OR is_archived = 0)
                     ORDER BY updated_at DESC LIMIT 1",
                    rusqlite::params![platform, crate::platform::DEFAULT_BOT_ID, user_id],
                    |row| row.get(0),
                )
                .ok();

            if let Some(id) = legacy {
                conn.execute(
                    "UPDATE conversations SET bot_id = ?1, updated_at = datetime('now')
                     WHERE id = ?2",
                    rusqlite::params![bot_id, &id],
                )
                .context("Failed to claim legacy default conversation")?;
                return Ok(id);
            }
        }

        // Create a new conversation
        let id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO conversations (id, platform, bot_id, user_id) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![&id, platform, bot_id, user_id],
        )
        .context("Failed to create conversation")?;

        Ok(id)
    }

    /// Save a message to a conversation, with optional vector embedding.
    pub async fn save_message(
        &self,
        conversation_id: &str,
        message: &ChatMessage,
    ) -> Result<String> {
        self.save_message_linked(conversation_id, message, None)
            .await
    }

    /// Same as [`Self::save_message`], with ADR-0069 `messages.background_task_id`.
    ///
    /// `None` stores SQL NULL. This does not read `task_messages`.
    pub async fn save_message_linked(
        &self,
        conversation_id: &str,
        message: &ChatMessage,
        background_task_id: Option<&str>,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let tool_calls_json = message
            .tool_calls
            .as_ref()
            .map(|tc| serde_json::to_string(tc).unwrap_or_default());

        // Generate embedding before acquiring the DB lock (async HTTP call)
        let content_text: Option<String> = message.content.as_ref().map(|c| c.as_text());
        let embedding = if let Some(ref content) = content_text {
            if !content.is_empty() && message.role != "tool" {
                self.embeddings.try_embed_one(content).await
            } else {
                None
            }
        } else {
            None
        };

        let conn = self.conn.lock().await;

        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, tool_calls, tool_call_id, background_task_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                &id,
                conversation_id,
                &message.role,
                &content_text,
                &tool_calls_json,
                &message.tool_call_id,
                background_task_id,
            ],
        )
        .context("Failed to save message")?;

        let rowid = conn.last_insert_rowid();

        // Update conversation timestamp
        conn.execute(
            "UPDATE conversations SET updated_at = datetime('now') WHERE id = ?1",
            rusqlite::params![conversation_id],
        )?;

        // Store vector embedding if available
        if let Some(ref emb) = embedding {
            let embedding_bytes = f32_slice_to_bytes(emb);
            conn.execute(
                "INSERT INTO message_embeddings (rowid, embedding, is_summarized, role) VALUES (?1, ?2, 0, ?3)",
                rusqlite::params![rowid, embedding_bytes, &message.role],
            )?;
        }

        Ok(id)
    }

    /// Replace every `[SUMMARY]` row for this conversation with one document.
    ///
    /// Tier-3 compaction stores a single structured handoff (ADR-0064). Older
    /// summary rows are removed so reload cannot concatenate layers.
    pub async fn replace_summary_message(
        &self,
        conversation_id: &str,
        message: &ChatMessage,
    ) -> Result<String> {
        {
            let conn = self.conn.lock().await;
            let mut stmt = conn.prepare(
                "SELECT rowid FROM messages
                 WHERE conversation_id = ?1
                   AND role = 'system'
                   AND content LIKE '[SUMMARY]%'",
            )?;
            let rowids = stmt
                .query_map(rusqlite::params![conversation_id], |row| {
                    row.get::<_, i64>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            for rowid in rowids {
                // Embeddings are optional; a missing vec row must not block replace.
                let _ = conn.execute(
                    "DELETE FROM message_embeddings WHERE rowid = ?1",
                    rusqlite::params![rowid],
                );
            }
            conn.execute(
                "DELETE FROM messages
                 WHERE conversation_id = ?1
                   AND role = 'system'
                   AND content LIKE '[SUMMARY]%'",
                rusqlite::params![conversation_id],
            )
            .context("Failed to replace summary document")?;
        }
        self.save_message(conversation_id, message).await
    }

    /// Clear a conversation (soft archive: mark as archived, don't delete messages).
    /// Scoped to `(platform, bot_id, user_id)` so clearing bot A does not archive bot B.
    pub async fn clear_conversation(
        &self,
        platform: &str,
        bot_id: &str,
        user_id: &str,
    ) -> Result<()> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;

        conn.execute(
            "UPDATE conversations SET is_archived = 1, updated_at = datetime('now')
             WHERE platform = ?1 AND bot_id = ?2 AND user_id = ?3",
            rusqlite::params![platform, bot_id, user_id],
        )?;

        Ok(())
    }

    /// Archive the active web conversation when it has visible messages, then
    /// insert one fresh active row. An empty active row is returned unchanged.
    ///
    /// The check, archive, and insert share one transaction on the store lock
    /// so two callers cannot leave two non-archived web rows. This does not
    /// touch Telegram rows and does not delete messages.
    pub(crate) async fn start_fresh_web_conversation(
        &self,
        bot_id: &str,
        user_id: &str,
    ) -> Result<FreshWebThread> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;
        let tx = conn.unchecked_transaction()?;

        let Some((current_id, _)) = active_web_row(&tx, bot_id, user_id)? else {
            let id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO conversations (id, platform, bot_id, user_id)
                 VALUES (?1, 'web', ?2, ?3)",
                rusqlite::params![&id, &bot_id, user_id],
            )
            .context("Failed to create empty web conversation")?;
            let updated_at = updated_at_of(&tx, &id)?;
            tx.commit()?;
            return Ok(FreshWebThread {
                id,
                created: false,
                previous_id: None,
                updated_at,
                title: "New chat".to_string(),
                message_count: 0,
            });
        };

        let (title, message_count) = thread_title_and_count(&tx, &current_id)?;
        if message_count == 0 {
            let updated_at = updated_at_of(&tx, &current_id)?;
            tx.commit()?;
            return Ok(FreshWebThread {
                id: current_id,
                created: false,
                previous_id: None,
                updated_at,
                title,
                message_count: 0,
            });
        }

        tx.execute(
            "UPDATE conversations SET is_archived = 1, updated_at = datetime('now') WHERE id = ?1",
            rusqlite::params![&current_id],
        )
        .context("Failed to archive web conversation")?;

        // If a second non-archived web row already existed, keep it instead of
        // inserting another. The portal invariant is one active web thread.
        if let Some((still_id, _)) = active_web_row(&tx, bot_id, user_id)? {
            let (still_title, still_count) = thread_title_and_count(&tx, &still_id)?;
            let updated_at = updated_at_of(&tx, &still_id)?;
            tx.commit()?;
            return Ok(FreshWebThread {
                id: still_id,
                created: true,
                previous_id: Some(current_id),
                updated_at,
                title: still_title,
                message_count: still_count,
            });
        }

        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO conversations (id, platform, bot_id, user_id)
             VALUES (?1, 'web', ?2, ?3)",
            rusqlite::params![&id, &bot_id, user_id],
        )
        .context("Failed to create fresh web conversation")?;
        let updated_at = updated_at_of(&tx, &id)?;
        tx.commit()?;
        Ok(FreshWebThread {
            id,
            created: true,
            previous_id: Some(current_id),
            updated_at,
            title: "New chat".to_string(),
            message_count: 0,
        })
    }

    /// Every web conversation for this portal user. The non-archived row is
    /// first; archived rows follow by `updated_at` descending. Titles and
    /// counts are read from `messages` directly so archived threads stay
    /// visible (`load_messages` hides them).
    pub(crate) async fn list_web_conversations(
        &self,
        bot_id: &str,
        user_id: &str,
    ) -> Result<Vec<WebThreadSummary>> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, COALESCE(is_archived, 0), updated_at
             FROM conversations
             WHERE platform = 'web' AND bot_id = ?1 AND user_id = ?2
             ORDER BY CASE WHEN COALESCE(is_archived, 0) = 0 THEN 0 ELSE 1 END,
                      updated_at DESC, id ASC",
        )?;
        let metas = stmt
            .query_map(rusqlite::params![bot_id, user_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to list web conversations")?;
        drop(stmt);

        let mut out = Vec::with_capacity(metas.len());
        for (id, archived, updated_at) in metas {
            let (title, message_count) = thread_title_and_count(&conn, &id)?;
            out.push(WebThreadSummary {
                id,
                title,
                message_count,
                updated_at,
                archived: archived != 0,
            });
        }
        Ok(out)
    }

    /// The web row for `conversation_id` when it belongs to `user_id`.
    /// Another platform, another user, or an unknown id is `None`.
    /// Does not unarchive and does not create a row.
    pub(crate) async fn find_owned_web_conversation(
        &self,
        conversation_id: &str,
        bot_id: &str,
        user_id: &str,
    ) -> Result<Option<WebThreadSummary>> {
        let bot_id = crate::platform::normalize_bot_id(bot_id);
        let conn = self.conn.lock().await;
        let found = conn
            .query_row(
                "SELECT id, COALESCE(is_archived, 0), updated_at
                 FROM conversations
                 WHERE id = ?1 AND platform = 'web' AND bot_id = ?2 AND user_id = ?3",
                rusqlite::params![conversation_id, bot_id, user_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .context("Failed to look up web conversation")?;
        let Some((id, archived, updated_at)) = found else {
            return Ok(None);
        };
        let (title, message_count) = thread_title_and_count(&conn, &id)?;
        Ok(Some(WebThreadSummary {
            id,
            title,
            message_count,
            updated_at,
            archived: archived != 0,
        }))
    }

    /// Load all messages for a conversation, with raw message limit and [SUMMARY] messages first.
    #[allow(dead_code)]
    pub async fn load_messages(&self, conversation_id: &str) -> Result<Vec<ChatMessage>> {
        self.load_messages_with_limit(conversation_id, 50).await
    }

    /// Load messages for a conversation: [SUMMARY] system messages first, then the most recent
    /// `raw_limit` non-summary messages, all ordered by created_at ASC.
    ///
    /// Archived conversations return no rows. The agent pack and compaction
    /// depend on that filter; portal reads of an old thread use
    /// [`Self::load_messages_including_archived`] instead.
    pub async fn load_messages_with_limit(
        &self,
        conversation_id: &str,
        raw_limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        self.load_messages_inner(conversation_id, raw_limit, false)
            .await
    }

    /// Same window as [`Self::load_messages`], including archived conversations.
    /// Does not change the default `load_messages` filter.
    pub(crate) async fn load_messages_including_archived(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ChatMessage>> {
        self.load_messages_inner(conversation_id, 50, true).await
    }

    async fn load_messages_inner(
        &self,
        conversation_id: &str,
        raw_limit: usize,
        include_archived: bool,
    ) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().await;
        let archived_filter = if include_archived {
            ""
        } else {
            "AND (c.is_archived IS NULL OR c.is_archived = 0)"
        };

        let summary_sql = format!(
            "SELECT m.role, m.content, m.tool_calls, m.tool_call_id
             FROM messages m
             JOIN conversations c ON m.conversation_id = c.id
             WHERE m.conversation_id = ?1
               AND m.role = 'system'
               AND m.content LIKE '[SUMMARY]%'
               {archived_filter}
             ORDER BY m.created_at ASC"
        );
        let mut summary_stmt = conn.prepare(&summary_sql)?;
        let summaries = summary_stmt
            .query_map(rusqlite::params![conversation_id], |row| {
                parse_message_row(row)
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to load summary messages")?;

        let raw_sql = format!(
            "SELECT role, content, tool_calls, tool_call_id FROM (
                SELECT m.role, m.content, m.tool_calls, m.tool_call_id, m.created_at
                FROM messages m
                JOIN conversations c ON m.conversation_id = c.id
                WHERE m.conversation_id = ?1
                  AND NOT (m.role = 'system' AND m.content LIKE '[SUMMARY]%')
                  {archived_filter}
                ORDER BY m.created_at DESC
                LIMIT ?2
            ) ORDER BY created_at ASC"
        );
        let mut raw_stmt = conn.prepare(&raw_sql)?;
        let raw_messages = raw_stmt
            .query_map(
                rusqlite::params![conversation_id, raw_limit as i64],
                parse_message_row,
            )?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to load raw messages")?;

        let mut result = summaries;
        result.extend(raw_messages);
        Ok(result)
    }

    /// Conversation-scoped hybrid search using Reciprocal Rank Fusion (vector + FTS5).
    /// Falls back to FTS5-only if embeddings are not available.
    /// Only returns non-summarized messages with role 'user' or 'assistant'.
    #[allow(dead_code)]
    pub async fn search_messages_in_conversation(
        &self,
        query: &str,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let query_embedding = self.embeddings.try_embed_one(query).await;

        let conn = self.conn.lock().await;

        if let Some(ref qe) = query_embedding {
            // Hybrid search with Reciprocal Rank Fusion, scoped to conversation
            let query_bytes = f32_vec_to_bytes(qe);
            let sql = "
                WITH vec_matches AS (
                    SELECT rowid, distance,
                           row_number() OVER (ORDER BY distance) as rank_number
                    FROM message_embeddings
                    WHERE embedding MATCH ?1 AND k = ?2
                      AND is_summarized = 0
                      AND role IN ('user', 'assistant')
                ),
                fts_matches AS (
                    SELECT rowid,
                           row_number() OVER (ORDER BY rank) as rank_number
                    FROM messages_fts
                    WHERE messages_fts MATCH ?3
                    LIMIT ?2
                )
                SELECT m.role, m.content, m.tool_calls, m.tool_call_id,
                       coalesce(1.0 / (?5 + fts.rank_number), 0.0) * ?7
                       + coalesce(1.0 / (?5 + vec.rank_number), 0.0) * ?6 as combined_rank
                FROM messages m
                LEFT JOIN vec_matches vec ON m.rowid = vec.rowid
                LEFT JOIN fts_matches fts ON m.rowid = fts.rowid
                WHERE (vec.rowid IS NOT NULL OR fts.rowid IS NOT NULL)
                  AND m.conversation_id = ?4
                  AND m.role IN ('user', 'assistant')
                  AND (m.is_summarized IS NULL OR m.is_summarized = 0)
                ORDER BY combined_rank DESC
                LIMIT ?2
            ";

            let search_limit = (limit * 3) as i64;
            let rrf_k = self.config.rrf_k;
            let rrf_weight_fts = self.config.rrf_weight_fts;
            let rrf_weight_vec = self.config.rrf_weight_vec;
            let mut stmt = conn.prepare(sql)?;
            let messages = stmt
                .query_map(
                    rusqlite::params![
                        query_bytes,
                        search_limit,
                        query,
                        conversation_id,
                        rrf_k,
                        rrf_weight_vec,
                        rrf_weight_fts
                    ],
                    parse_message_row,
                )?
                .collect::<Result<Vec<_>, _>>()
                .context("Failed to hybrid-search messages in conversation")?;

            Ok(messages.into_iter().take(limit).collect())
        } else {
            // FTS5-only fallback, scoped to conversation
            let sql = "
                SELECT m.role, m.content, m.tool_calls, m.tool_call_id
                FROM messages m
                JOIN messages_fts fts ON m.rowid = fts.rowid
                WHERE messages_fts MATCH ?1
                  AND m.conversation_id = ?2
                  AND m.role IN ('user', 'assistant')
                  AND (m.is_summarized IS NULL OR m.is_summarized = 0)
                ORDER BY fts.rank
                LIMIT ?3
            ";
            let mut stmt = conn.prepare(sql)?;
            let messages = stmt
                .query_map(
                    rusqlite::params![query, conversation_id, limit as i64],
                    parse_message_row,
                )?
                .collect::<Result<Vec<_>, _>>()
                .context("Failed to FTS-search messages in conversation")?;

            Ok(messages)
        }
    }

    /// Hybrid search across messages using Reciprocal Rank Fusion (vector + FTS5).
    /// Falls back to FTS5-only if embeddings are not available.
    pub async fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<ChatMessage>> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // Try to get query embedding for vector search
        let query_embedding = self.embeddings.try_embed_one(query).await;

        let conn = self.conn.lock().await;

        if let Some(ref qe) = query_embedding {
            // Hybrid search with Reciprocal Rank Fusion
            let query_bytes = f32_vec_to_bytes(qe);
            let sql = "
                WITH vec_matches AS (
                    SELECT rowid, distance,
                           row_number() OVER (ORDER BY distance) as rank_number
                    FROM message_embeddings
                    WHERE embedding MATCH ?1 AND k = ?2
                      AND is_summarized = 0
                      AND role IN ('user', 'assistant')
                ),
                fts_matches AS (
                    SELECT rowid,
                           row_number() OVER (ORDER BY rank) as rank_number
                    FROM messages_fts
                    WHERE messages_fts MATCH ?3
                    LIMIT ?2
                )
                SELECT m.role, m.content, m.tool_calls, m.tool_call_id,
                       coalesce(1.0 / (?4 + fts.rank_number), 0.0) * ?6
                       + coalesce(1.0 / (?4 + vec.rank_number), 0.0) * ?5 as combined_rank
                FROM messages m
                LEFT JOIN vec_matches vec ON m.rowid = vec.rowid
                LEFT JOIN fts_matches fts ON m.rowid = fts.rowid
                WHERE (vec.rowid IS NOT NULL OR fts.rowid IS NOT NULL)
                  AND m.role IN ('user', 'assistant')
                  AND (m.is_summarized IS NULL OR m.is_summarized = 0)
                ORDER BY combined_rank DESC
                LIMIT ?2
            ";
            let search_limit = (limit * 3) as i64;
            let rrf_k = self.config.rrf_k;
            let rrf_weight_fts = self.config.rrf_weight_fts;
            let rrf_weight_vec = self.config.rrf_weight_vec;
            let mut stmt = conn.prepare(sql)?;
            let messages = stmt
                .query_map(
                    rusqlite::params![
                        query_bytes,
                        search_limit,
                        query,
                        rrf_k,
                        rrf_weight_vec,
                        rrf_weight_fts
                    ],
                    parse_message_row,
                )?
                .collect::<Result<Vec<_>, _>>()
                .context("Failed to hybrid-search messages")?;

            Ok(messages.into_iter().take(limit).collect())
        } else {
            // FTS5-only fallback
            let sql = "
                SELECT m.role, m.content, m.tool_calls, m.tool_call_id
                FROM messages m
                JOIN messages_fts fts ON m.rowid = fts.rowid
                WHERE messages_fts MATCH ?1
                  AND m.role IN ('user', 'assistant')
                  AND (m.is_summarized IS NULL OR m.is_summarized = 0)
                ORDER BY fts.rank
                LIMIT ?2
            ";
            let mut stmt = conn.prepare(sql)?;
            let messages = stmt
                .query_map(rusqlite::params![query, limit as i64], |row| {
                    parse_message_row(row)
                })?
                .collect::<Result<Vec<_>, _>>()
                .context("Failed to FTS-search messages")?;

            Ok(messages)
        }
    }

    /// Recent user/assistant messages for Memory browse (empty query).
    /// FTS cannot MATCH an empty string, so browse lists rows directly.
    pub async fn recent_messages(&self, limit: usize) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT role, content, tool_calls, tool_call_id
             FROM messages
             WHERE role IN ('user', 'assistant')
               AND (is_summarized IS NULL OR is_summarized = 0)
               AND content IS NOT NULL
               AND length(trim(content)) > 0
             ORDER BY created_at DESC
             LIMIT ?1",
        )?;
        let messages = stmt
            .query_map(rusqlite::params![limit as i64], parse_message_row)?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to list recent messages")?;
        Ok(messages)
    }

    /// Return all messages in a conversation that have not yet been summarized.
    /// Returns tuples of (message_id, role, content).
    pub async fn get_unsummarized_messages(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<(String, String, Option<String>)>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, role, content FROM messages
             WHERE conversation_id = ?1
               AND (is_summarized IS NULL OR is_summarized = 0)
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![conversation_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to load unsummarized messages")?;
        Ok(rows)
    }

    /// Mark a list of messages as summarized (is_summarized = 1).
    pub async fn mark_messages_summarized(&self, message_ids: &[String]) -> Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().await;
        for id in message_ids {
            conn.execute(
                "UPDATE messages SET is_summarized = 1 WHERE id = ?1",
                rusqlite::params![id],
            )
            .context("Failed to mark message as summarized")?;
        }
        Ok(())
    }

    /// Return conversation IDs that have had activity in the last `days` days.
    pub async fn get_active_conversations(&self, days: u32) -> Result<Vec<String>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id FROM conversations
             WHERE updated_at >= datetime('now', ?1)
             ORDER BY updated_at DESC",
        )?;
        let days_param = format!("-{} days", days);
        let ids = stmt
            .query_map(rusqlite::params![days_param], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()
            .context("Failed to load active conversations")?;
        Ok(ids)
    }
}

/// One web conversation row for the portal thread list.
#[derive(Debug, Clone)]
pub(crate) struct WebThreadSummary {
    pub id: String,
    pub title: String,
    pub message_count: u64,
    pub updated_at: String,
    pub archived: bool,
}

/// Result of [`MemoryStore::start_fresh_web_conversation`].
#[derive(Debug, Clone)]
pub(crate) struct FreshWebThread {
    pub id: String,
    pub created: bool,
    pub previous_id: Option<String>,
    pub updated_at: String,
    pub title: String,
    pub message_count: u64,
}

fn active_web_row(
    conn: &rusqlite::Connection,
    bot_id: &str,
    user_id: &str,
) -> Result<Option<(String, String)>> {
    conn.query_row(
        "SELECT id, updated_at FROM conversations
         WHERE platform = 'web' AND bot_id = ?1 AND user_id = ?2
           AND (is_archived IS NULL OR is_archived = 0)
         ORDER BY updated_at DESC LIMIT 1",
        rusqlite::params![bot_id, user_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .context("Failed to read the active web conversation")
}

fn updated_at_of(conn: &rusqlite::Connection, id: &str) -> Result<String> {
    conn.query_row(
        "SELECT updated_at FROM conversations WHERE id = ?1",
        rusqlite::params![id],
        |row| row.get(0),
    )
    .context("Failed to read conversation updated_at")
}

/// First user message (60 chars) and the count of non-empty user/assistant rows.
/// Reads `messages` directly so an archived conversation still has a title.
fn thread_title_and_count(conn: &rusqlite::Connection, id: &str) -> Result<(String, u64)> {
    let mut stmt = conn.prepare(
        "SELECT role, content FROM messages
         WHERE conversation_id = ?1
         ORDER BY created_at ASC, rowid ASC",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()
        .context("Failed to read conversation messages")?;
    drop(stmt);

    let mut title: Option<String> = None;
    let mut saw_user = false;
    let mut count = 0u64;
    for (role, content) in rows {
        if role != "user" && role != "assistant" {
            continue;
        }
        if role == "user" && !saw_user {
            saw_user = true;
            // NULL content does not supply a title (same as the previous
            // portal handler). A present string does, after trim.
            if let Some(raw) = content.as_deref() {
                title = Some(truncate_thread_title(raw.trim()));
            }
        }
        if !content.unwrap_or_default().trim().is_empty() {
            count += 1;
        }
    }
    Ok((title.unwrap_or_else(|| "New chat".to_string()), count))
}

fn truncate_thread_title(t: &str) -> String {
    if t.chars().count() > 60 {
        format!("{}…", t.chars().take(60).collect::<String>())
    } else {
        t.to_string()
    }
}

fn parse_message_row(row: &rusqlite::Row) -> rusqlite::Result<ChatMessage> {
    let tool_calls_json: Option<String> = row.get(2)?;
    let tool_calls = tool_calls_json.and_then(|json| serde_json::from_str(&json).ok());

    let content_str: Option<String> = row.get(1)?;
    Ok(ChatMessage {
        role: row.get(0)?,
        content: content_str.map(MessageContent::Text),
        tool_calls,
        tool_call_id: row.get(3)?,
        reasoning_content: None,
    })
}

#[cfg(test)]
mod tests {
    use crate::llm::{ChatMessage, MessageContent};

    fn make_msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::from_text(content)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    #[tokio::test]
    async fn test_search_messages_scoped_to_conversation() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();
        let conv_a = store
            .get_or_create_conversation("test", "default", "user_a")
            .await
            .unwrap();
        let conv_b = store
            .get_or_create_conversation("test", "default", "user_b")
            .await
            .unwrap();

        store
            .save_message(&conv_a, &make_msg("user", "I love Rust programming"))
            .await
            .unwrap();
        store
            .save_message(&conv_b, &make_msg("user", "I hate Rust programming"))
            .await
            .unwrap();

        let results = store
            .search_messages_in_conversation("Rust", &conv_a, 5)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0]
            .content
            .as_ref()
            .map(|c| c.as_text())
            .unwrap()
            .contains("love"));
    }

    #[tokio::test]
    async fn test_load_messages_respects_raw_limit() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();
        let conv = store
            .get_or_create_conversation("test", "default", "user_limit")
            .await
            .unwrap();

        for i in 0..60 {
            store
                .save_message(&conv, &make_msg("user", &format!("message {}", i)))
                .await
                .unwrap();
        }

        let messages = store.load_messages(&conv).await.unwrap();
        assert!(
            messages.len() <= 50,
            "Expected ≤50 messages, got {}",
            messages.len()
        );
    }

    #[tokio::test]
    async fn test_bot_id_isolates_conversations_for_same_user() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();
        let conv_a = store
            .get_or_create_conversation("telegram", "bot_a", "user1")
            .await
            .unwrap();
        let conv_b = store
            .get_or_create_conversation("telegram", "bot_b", "user1")
            .await
            .unwrap();
        assert_ne!(
            conv_a, conv_b,
            "same platform+user on different bots must get distinct conversations"
        );

        // Re-fetch returns the same ids
        let again_a = store
            .get_or_create_conversation("telegram", "bot_a", "user1")
            .await
            .unwrap();
        let again_b = store
            .get_or_create_conversation("telegram", "bot_b", "user1")
            .await
            .unwrap();
        assert_eq!(conv_a, again_a);
        assert_eq!(conv_b, again_b);
    }

    #[tokio::test]
    async fn test_main_claims_legacy_default_conversation() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        // History created under migration backfill bot_id = "default"
        let legacy_id = store
            .get_or_create_conversation("telegram", "default", "legacy_user")
            .await
            .unwrap();
        store
            .save_message(&legacy_id, &make_msg("user", "hello from before multi-bot"))
            .await
            .unwrap();

        // First lookup as primary alias "main" must reclaim the same row
        let claimed = store
            .get_or_create_conversation("telegram", "main", "legacy_user")
            .await
            .unwrap();
        assert_eq!(
            claimed, legacy_id,
            "main must reclaim the legacy default conversation id"
        );

        let conn = store.connection();
        let conn = conn.lock().await;
        let stored_bot: String = conn
            .query_row(
                "SELECT bot_id FROM conversations WHERE id = ?1",
                rusqlite::params![&claimed],
                |row| row.get(0),
            )
            .unwrap();
        let active_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM conversations
                 WHERE platform = 'telegram' AND user_id = 'legacy_user'
                   AND (is_archived IS NULL OR is_archived = 0)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        assert_eq!(stored_bot, "main", "bot_id column must be remapped to main");
        assert_eq!(
            active_count, 1,
            "must not create a duplicate blank conversation"
        );

        let messages = store.load_messages(&claimed).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0]
                .content
                .as_ref()
                .map(|c| c.as_text())
                .unwrap()
                .contains("hello from before multi-bot"),
            "legacy messages must still load after claim"
        );
    }

    #[tokio::test]
    async fn test_secondary_bot_does_not_steal_default_history() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        let legacy_id = store
            .get_or_create_conversation("telegram", "default", "shared_user")
            .await
            .unwrap();
        store
            .save_message(&legacy_id, &make_msg("user", "primary history"))
            .await
            .unwrap();

        let researcher = store
            .get_or_create_conversation("telegram", "researcher", "shared_user")
            .await
            .unwrap();
        assert_ne!(
            researcher, legacy_id,
            "secondary bot must not steal default history"
        );

        let conn = store.connection();
        let conn = conn.lock().await;
        let legacy_bot: String = conn
            .query_row(
                "SELECT bot_id FROM conversations WHERE id = ?1",
                rusqlite::params![&legacy_id],
                |row| row.get(0),
            )
            .unwrap();
        let researcher_bot: String = conn
            .query_row(
                "SELECT bot_id FROM conversations WHERE id = ?1",
                rusqlite::params![&researcher],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        assert_eq!(legacy_bot, "default");
        assert_eq!(researcher_bot, "researcher");
    }

    #[tokio::test]
    async fn test_sole_custom_id_claims_legacy_default_conversation() {
        // PO lock: exactly one [[bots]] with non-default id owns claim/routing.
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        let legacy_id = store
            .get_or_create_conversation("telegram", "default", "sole_custom_user")
            .await
            .unwrap();
        store
            .save_message(&legacy_id, &make_msg("user", "pre-multi-bot history"))
            .await
            .unwrap();

        let sole_bots = [crate::config::BotConfig {
            id: "fox".into(),
            bot_token: "tok-fox".into(),
            allowed_user_ids: vec![1],
            persona: "main".into(),
            system_prompt_file: None,
            model: None,
            tools: None,
            fully_silent: false,
        }];
        assert!(
            crate::config::Config::bot_claims_legacy_default(&sole_bots, "fox"),
            "sole custom id must be allowed to claim"
        );

        let claimed = store
            .get_or_create_conversation_with_claim("telegram", "fox", "sole_custom_user", true)
            .await
            .unwrap();
        assert_eq!(
            claimed, legacy_id,
            "sole custom id must reclaim the legacy default conversation id"
        );

        let conn = store.connection();
        let conn = conn.lock().await;
        let stored_bot: String = conn
            .query_row(
                "SELECT bot_id FROM conversations WHERE id = ?1",
                rusqlite::params![&claimed],
                |row| row.get(0),
            )
            .unwrap();
        let active_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM conversations
                 WHERE platform = 'telegram' AND user_id = 'sole_custom_user'
                   AND (is_archived IS NULL OR is_archived = 0)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        assert_eq!(
            stored_bot, "fox",
            "bot_id column must be remapped to sole custom id"
        );
        assert_eq!(
            active_count, 1,
            "must not invent a second default / orphan blank conversation"
        );

        let messages = store.load_messages(&claimed).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0]
                .content
                .as_ref()
                .map(|c| c.as_text())
                .unwrap()
                .contains("pre-multi-bot history"),
            "legacy messages must still load after sole-custom claim"
        );
    }

    #[tokio::test]
    async fn test_multi_bot_secondary_still_does_not_claim_via_policy() {
        // PO lock: two or more bots — §7.3 unchanged; secondary must not steal.
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        let legacy_id = store
            .get_or_create_conversation("telegram", "default", "multi_user")
            .await
            .unwrap();
        store
            .save_message(&legacy_id, &make_msg("user", "primary history"))
            .await
            .unwrap();

        let multi_bots = [
            crate::config::BotConfig {
                id: "main".into(),
                bot_token: "tok-main".into(),
                allowed_user_ids: vec![1],
                persona: "main".into(),
                system_prompt_file: None,
                model: None,
                tools: None,
                fully_silent: false,
            },
            crate::config::BotConfig {
                id: "researcher".into(),
                bot_token: "tok-research".into(),
                allowed_user_ids: vec![1],
                persona: "researcher".into(),
                system_prompt_file: None,
                model: None,
                tools: None,
                fully_silent: false,
            },
        ];
        assert!(crate::config::Config::bot_claims_legacy_default(
            &multi_bots,
            "main"
        ));
        assert!(!crate::config::Config::bot_claims_legacy_default(
            &multi_bots,
            "researcher"
        ));

        let claim_secondary =
            crate::config::Config::bot_claims_legacy_default(&multi_bots, "researcher");
        let researcher = store
            .get_or_create_conversation_with_claim(
                "telegram",
                "researcher",
                "multi_user",
                claim_secondary,
            )
            .await
            .unwrap();
        assert_ne!(
            researcher, legacy_id,
            "multi-bot secondary must not steal default history"
        );

        let claim_main = crate::config::Config::bot_claims_legacy_default(&multi_bots, "main");
        let claimed_main = store
            .get_or_create_conversation_with_claim("telegram", "main", "multi_user", claim_main)
            .await
            .unwrap();
        assert_eq!(
            claimed_main, legacy_id,
            "multi-bot main must still claim legacy default"
        );
    }

    #[tokio::test]
    async fn test_clear_one_bot_does_not_archive_other() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();
        let conv_a = store
            .get_or_create_conversation("telegram", "bot_a", "user1")
            .await
            .unwrap();
        let conv_b = store
            .get_or_create_conversation("telegram", "bot_b", "user1")
            .await
            .unwrap();

        store
            .clear_conversation("telegram", "bot_a", "user1")
            .await
            .unwrap();

        let conn = store.connection();
        let conn = conn.lock().await;
        let archived_a: i64 = conn
            .query_row(
                "SELECT is_archived FROM conversations WHERE id = ?1",
                rusqlite::params![&conv_a],
                |row| row.get(0),
            )
            .unwrap();
        let archived_b: i64 = conn
            .query_row(
                "SELECT is_archived FROM conversations WHERE id = ?1",
                rusqlite::params![&conv_b],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        assert_eq!(archived_a, 1);
        assert_eq!(archived_b, 0);

        // Clearing bot_a yields a fresh conversation; bot_b keeps its id
        let new_a = store
            .get_or_create_conversation("telegram", "bot_a", "user1")
            .await
            .unwrap();
        let still_b = store
            .get_or_create_conversation("telegram", "bot_b", "user1")
            .await
            .unwrap();
        assert_ne!(new_a, conv_a);
        assert_eq!(still_b, conv_b);
    }

    #[tokio::test]
    async fn test_migration_backfills_null_bot_id_to_default() {
        use rusqlite::Connection;

        // Simulate a pre-§7.3 DB: conversations without bot_id (or NULL).
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE conversations (
                id TEXT PRIMARY KEY,
                platform TEXT NOT NULL,
                user_id TEXT NOT NULL,
                started_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                is_archived INTEGER DEFAULT 0
            );
            INSERT INTO conversations (id, platform, user_id) VALUES ('c1', 'telegram', 'u1');
            ",
        )
        .unwrap();

        // Run the same ALTER + backfill steps as run_migrations.
        conn.execute_batch("ALTER TABLE conversations ADD COLUMN bot_id TEXT;")
            .ok();
        conn.execute_batch(
            "UPDATE conversations SET bot_id = 'default' WHERE bot_id IS NULL OR bot_id = '';",
        )
        .unwrap();

        let bot_id: String = conn
            .query_row(
                "SELECT bot_id FROM conversations WHERE id = 'c1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bot_id, "default");

        // Also verify open_in_memory (full migrations) yields default on empty bot_id lookup
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();
        let id = store
            .get_or_create_conversation("telegram", "", "legacy_user")
            .await
            .unwrap();
        let conn = store.connection();
        let conn = conn.lock().await;
        let stored: String = conn
            .query_row(
                "SELECT bot_id FROM conversations WHERE id = ?1",
                rusqlite::params![&id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "default");
    }

    #[tokio::test]
    async fn test_clear_archives_instead_of_deleting() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        let conv = store
            .get_or_create_conversation("test", "default", "archive_u2")
            .await
            .unwrap();
        let msg = crate::llm::ChatMessage {
            role: "user".to_string(),
            content: Some(crate::llm::MessageContent::from_text("hello world")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        store.save_message(&conv, &msg).await.unwrap();

        // Clear
        store
            .clear_conversation("test", "default", "archive_u2")
            .await
            .unwrap();

        // Messages should still exist in DB
        let conn = store.conn.lock().await;
        let msg_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
                rusqlite::params![&conv],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        assert!(msg_count > 0, "Messages must persist after archive");

        // Conversation should be marked archived
        let conn2 = store.conn.lock().await;
        let archived: Option<i64> = conn2
            .query_row(
                "SELECT is_archived FROM conversations WHERE id = ?1",
                rusqlite::params![&conv],
                |row| row.get(0),
            )
            .ok();
        drop(conn2);
        assert_eq!(archived, Some(1), "Conversation must be marked archived");
    }

    #[tokio::test]
    async fn test_get_or_create_skips_archived() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        // Create a conversation
        let conv = store
            .get_or_create_conversation("test", "default", "archive_u1")
            .await
            .unwrap();

        // Manually archive it (simulating what clear_conversation will do)
        let conn = store.conn.lock().await;
        conn.execute(
            "UPDATE conversations SET is_archived = 1 WHERE id = ?1",
            rusqlite::params![&conv],
        )
        .unwrap();
        drop(conn);

        // get_or_create_conversation should return a NEW conversation
        let conv2 = store
            .get_or_create_conversation("test", "default", "archive_u1")
            .await
            .unwrap();

        assert_ne!(
            conv, conv2,
            "Must create a new conversation when previous is archived"
        );

        // The new conversation must not be archived
        let conn2 = store.conn.lock().await;
        let archived: i64 = conn2
            .query_row(
                "SELECT is_archived FROM conversations WHERE id = ?1",
                rusqlite::params![&conv2],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn2);
        assert_eq!(archived, 0, "New conversation must not be archived");
    }

    #[tokio::test]
    async fn test_search_messages_finds_archived_content() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        let conv = store
            .get_or_create_conversation("test", "default", "archive_search_u1")
            .await
            .unwrap();
        let msg = crate::llm::ChatMessage {
            role: "user".to_string(),
            content: Some(crate::llm::MessageContent::from_text(
                "I love Rust programming and async runtimes",
            )),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        store.save_message(&conv, &msg).await.unwrap();

        // Archive
        store
            .clear_conversation("test", "default", "archive_search_u1")
            .await
            .unwrap();

        // search_messages should still find the content from archived conversations
        let results = store.search_messages("Rust", 5).await.unwrap();
        assert!(
            !results.is_empty(),
            "search_messages must find content in archived conversations"
        );
        assert!(
            results.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text().contains("Rust"))),
            "Archived message content must be searchable"
        );
    }

    #[tokio::test]
    async fn test_load_messages_excludes_archived() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();

        let conv = store
            .get_or_create_conversation("test", "default", "archive_u3")
            .await
            .unwrap();
        let msg = crate::llm::ChatMessage {
            role: "user".to_string(),
            content: Some(crate::llm::MessageContent::from_text("test")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        store.save_message(&conv, &msg).await.unwrap();

        // Archive
        store
            .clear_conversation("test", "default", "archive_u3")
            .await
            .unwrap();

        // load_messages should return empty for an archived conversation
        let messages = store.load_messages(&conv).await.unwrap();
        assert!(
            messages.is_empty(),
            "Archived conversation should return no messages via load_messages"
        );
    }

    #[tokio::test]
    async fn test_load_messages_including_archived_keeps_default_filter() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();
        let conv = store
            .get_or_create_conversation("web", "default", "portal-reader")
            .await
            .unwrap();
        let msg = crate::llm::ChatMessage {
            role: "user".to_string(),
            content: Some(crate::llm::MessageContent::from_text("archived visible")),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        store.save_message(&conv, &msg).await.unwrap();
        store
            .clear_conversation("web", "default", "portal-reader")
            .await
            .unwrap();

        assert!(
            store.load_messages(&conv).await.unwrap().is_empty(),
            "default load_messages stays active-only"
        );
        let visible = store.load_messages_including_archived(&conv).await.unwrap();
        assert!(
            visible.iter().any(|m| m
                .content
                .as_ref()
                .is_some_and(|c| c.as_text().contains("archived visible"))),
            "explicit archived load returns the stored rows"
        );
    }

    #[tokio::test]
    async fn test_clear_telegram_does_not_archive_web() {
        let store = crate::memory::MemoryStore::open_in_memory().unwrap();
        let web = store
            .get_or_create_conversation("web", "default", "web")
            .await
            .unwrap();
        let telegram = store
            .get_or_create_conversation("telegram", "default", "42")
            .await
            .unwrap();
        store
            .clear_conversation("telegram", "default", "42")
            .await
            .unwrap();
        let conn = store.connection();
        let conn = conn.lock().await;
        let web_archived: i64 = conn
            .query_row(
                "SELECT COALESCE(is_archived, 0) FROM conversations WHERE id = ?1",
                rusqlite::params![&web],
                |row| row.get(0),
            )
            .unwrap();
        let tg_archived: i64 = conn
            .query_row(
                "SELECT COALESCE(is_archived, 0) FROM conversations WHERE id = ?1",
                rusqlite::params![&telegram],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tg_archived, 1);
        assert_eq!(web_archived, 0);
    }
}
