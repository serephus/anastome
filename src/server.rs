use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use serde_json::Value;
use tracing::{info, warn};

use crate::engine::{self, AppState};
use crate::github;
use crate::storage::EventRecord;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/version", get(|| async { crate::VERSION }))
        .route("/webhook", post(webhook))
        .with_state(state)
}

async fn webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(signature) = headers
        .get("x-hub-signature-256")
        .and_then(|value| value.to_str().ok())
    else {
        return StatusCode::UNAUTHORIZED;
    };
    if !github::verify_signature(&state.webhook_secret, &body, signature) {
        return StatusCode::UNAUTHORIZED;
    }

    let Some(kind) = headers
        .get("x-github-event")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    else {
        return StatusCode::BAD_REQUEST;
    };
    let Some(delivery) = headers
        .get("x-github-delivery")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    else {
        return StatusCode::BAD_REQUEST;
    };

    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let repo_id = payload
        .pointer("/repository/id")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let record = EventRecord {
        repo_id,
        kind: kind.clone(),
        payload: body.to_vec(),
        received_at: engine::now(),
    };
    match state.storage.insert_event(&delivery, record) {
        Ok(true) => {}
        Ok(false) => return StatusCode::ACCEPTED,
        Err(err) => {
            warn!(error = %err, "cannot record webhook delivery");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    }

    info!(kind = %kind, delivery = %delivery, "webhook accepted");
    let state = state.clone();
    tokio::spawn(async move {
        // Adopt a recreated repository or a changed installation before routing
        // the event; otherwise the stale id is silently ignored.
        engine::adopt_webhook_repo(&state, &payload).await;
        if kind == "issue_comment" {
            if let Err(err) = engine::handle_comment(state, payload).await {
                warn!(error = %err, "command handling failed");
            }
        } else {
            engine::reconcile_all(state).await;
        }
    });

    StatusCode::ACCEPTED
}

pub async fn serve(state: Arc<AppState>, bind: SocketAddr) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind {bind}"))?;
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serve http")?;
    Ok(())
}
