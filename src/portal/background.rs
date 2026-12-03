//! Owner-filtered background task list, inspect, and cancel (ADR-0069).
//!
//! These routes are not `/api/tasks`. That surface stays the schedule API.

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::agent::session_key;
use crate::background;
use crate::platform::DEFAULT_BOT_ID;

use super::error::PortalError;
use super::PortalState;

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

fn owner_key(state: &PortalState) -> String {
    session_key(DEFAULT_BOT_ID, &state.config.user_name)
}

pub async fn list(
    State(state): State<PortalState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let tasks = background::list_owned(
        &state.memory,
        &owner_key(&state),
        query.limit.unwrap_or(50),
        query.offset.unwrap_or(0),
    )
    .await
    .map_err(PortalError::from)?;
    Ok(Json(json!({ "tasks": tasks })))
}

pub async fn inspect(
    State(state): State<PortalState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let row = background::inspect_owned(&state.memory, &owner_key(&state), &id)
        .await
        .map_err(PortalError::from)?;
    let Some(row) = row else {
        return Err(PortalError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            "Background task not found",
        ));
    };
    Ok(Json(
        serde_json::to_value(row).unwrap_or_else(|_| json!({})),
    ))
}

pub async fn cancel(
    State(state): State<PortalState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, PortalError> {
    let effect = background::cancel_owned_db(&state.memory, &owner_key(&state), &id)
        .await
        .map_err(PortalError::from)?;
    let Some(effect) = effect else {
        return Err(PortalError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            "Background task not found",
        ));
    };
    if effect.signal {
        state.agent.signal_background_cancel(id).await;
    }
    Ok(Json(json!({
        "status": effect.status,
        "goal": effect.goal,
        "cancelled": effect.status == "cancelled" || effect.status == "cancelling",
    })))
}
