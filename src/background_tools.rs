//! Agent tools that create Hub jobs (ADR-0075).
//!
//! `restart_resumable` is set only on this create or enqueue call. A later
//! call that names an existing `background_task_id` is refused. Scheduled
//! tasks have no such flag.

use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::Agent;
use crate::llm::{FunctionDefinition, ToolDefinition};
use crate::tool_registry::{ToolContext, ToolHandler, ToolResult};

pub struct BackgroundTools {
    agent: Arc<OnceLock<Weak<Agent>>>,
}

impl BackgroundTools {
    pub fn pair() -> (Self, Arc<OnceLock<Weak<Agent>>>) {
        let agent = Arc::new(OnceLock::new());
        (
            Self {
                agent: Arc::clone(&agent),
            },
            agent,
        )
    }

    fn agent(&self) -> anyhow::Result<Arc<Agent>> {
        self.agent
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| anyhow::anyhow!("background tools are not ready"))
    }
}

fn tool(name: &str, description: &str, parameters: Value) -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".into(),
        function: FunctionDefinition {
            name: name.to_string(),
            description: description.to_string(),
            parameters,
        },
    }
}

#[async_trait]
impl ToolHandler for BackgroundTools {
    fn define(&self) -> Vec<ToolDefinition> {
        vec![
            tool(
                "enqueue_background_task",
                "Start a Hub background job. restart_resumable is chosen only here and cannot be changed later. Default false. Omit background_task_id.",
                json!({
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string", "description": "The work to run in the background." },
                        "restart_resumable": { "type": "boolean", "description": "When true, a process restart may resume this job from its mid-run checkpoint. Default false. Immutable after create." },
                        "background_task_id": { "type": "string", "description": "Do not set. Naming an existing id is refused." }
                    },
                    "required": ["prompt"]
                }),
            ),
            tool(
                "continue_background_task",
                "After a Hub restart-resume cap, start a new background_task_id. The old id and its counter stay as they are. Choose restart_resumable again for the new job.",
                json!({
                    "type": "object",
                    "properties": {
                        "background_task_id": { "type": "string", "description": "The stopped Hub job to continue from, as read-only context." },
                        "prompt": { "type": "string", "description": "Optional new instruction. Empty keeps the previous prompt." },
                        "restart_resumable": { "type": "boolean", "description": "Flag for the new job only. Default false." },
                        "reuse_id": { "type": "boolean", "description": "Must stay false. Reusing the same id is rejected." }
                    },
                    "required": ["background_task_id"]
                }),
            ),
        ]
    }

    async fn execute(&self, name: &str, args: Value, ctx: ToolContext) -> ToolResult {
        let agent = self.agent()?;
        match name {
            "enqueue_background_task" => {
                agent
                    .enqueue_background_from_tool(&ctx.bot_id, &ctx.user_id, &ctx.chat_id, &args)
                    .await
            }
            "continue_background_task" => {
                agent
                    .continue_background_from_tool(&ctx.bot_id, &ctx.user_id, &ctx.chat_id, &args)
                    .await
            }
            other => anyhow::bail!("Unknown tool: {other}"),
        }
    }
}
