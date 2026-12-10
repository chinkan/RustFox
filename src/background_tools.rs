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
                crate::residual::DETACH_TOOL,
                "Detach the rest of this interactive turn to a Hub background job after at least one tool has completed. The host accepts this only at a completed-tool boundary, snapshots the in-memory transcript, and releases the interactive lane. This does not start a separate job: use enqueue_background_task for a new prompt. restart_resumable stays false.",
                json!({
                    "type": "object",
                    "properties": {
                        "remaining_objective": { "type": "string", "description": "What remains to be done. Required. The host does not guess it." }
                    },
                    "required": ["remaining_objective"]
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
            crate::residual::DETACH_TOOL => {
                // The interactive loop accepts detach at a completed-tool boundary.
                // A direct execute is not that boundary.
                Ok(crate::residual::DIRECT_EXECUTE_REJECT.to_string())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_registry::ToolHandler;

    #[test]
    fn detach_stays_separate_from_enqueue() {
        let (tools, _) = BackgroundTools::pair();
        let defs = tools.define();
        let detach = defs
            .iter()
            .find(|d| d.function.name == crate::residual::DETACH_TOOL)
            .expect("detach tool");
        let enqueue = defs
            .iter()
            .find(|d| d.function.name == "enqueue_background_task")
            .expect("enqueue tool");
        let detach_params = detach.function.parameters.to_string();
        assert!(detach_params.contains("remaining_objective"));
        assert!(!detach_params.contains("restart_resumable"));
        assert!(enqueue
            .function
            .parameters
            .to_string()
            .contains("restart_resumable"));
        assert!(enqueue.function.description.contains("Hub background job"));
    }
}
