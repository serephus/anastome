use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::engine::{self, AppState};
use crate::github;
use crate::github::error_chain;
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
    let delivery = headers
        .get("x-github-delivery")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let kind = headers
        .get("x-github-event")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);

    let Some(signature) = headers
        .get("x-hub-signature-256")
        .and_then(|value| value.to_str().ok())
    else {
        warn!(
            delivery = delivery.as_deref().unwrap_or("-"),
            event = kind.as_deref().unwrap_or("-"),
            "webhook rejected: missing x-hub-signature-256 header"
        );
        return StatusCode::UNAUTHORIZED;
    };
    if !github::verify_signature(&state.webhook_secret, &body, signature) {
        warn!(
            delivery = delivery.as_deref().unwrap_or("-"),
            event = kind.as_deref().unwrap_or("-"),
            "webhook rejected: signature mismatch (check WEBHOOK_SECRET)"
        );
        return StatusCode::UNAUTHORIZED;
    }

    let Some(kind) = kind else {
        warn!(
            delivery = delivery.as_deref().unwrap_or("-"),
            "webhook rejected: missing x-github-event header"
        );
        return StatusCode::BAD_REQUEST;
    };
    let Some(delivery) = delivery else {
        warn!(event = %kind, "webhook rejected: missing x-github-delivery header");
        return StatusCode::BAD_REQUEST;
    };

    let payload = match serde_json::from_slice::<Value>(&body) {
        Ok(payload) => payload,
        Err(err) => {
            warn!(
                delivery = %delivery,
                event = %kind,
                error = %err,
                "webhook rejected: body is not valid JSON"
            );
            return StatusCode::BAD_REQUEST;
        }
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
        Ok(false) => {
            debug!(delivery = %delivery, event = %kind, "webhook delivery already seen");
            return StatusCode::ACCEPTED;
        }
        Err(err) => {
            warn!(
                delivery = %delivery,
                event = %kind,
                repo_id,
                error = %error_chain(&err),
                "cannot record webhook delivery"
            );
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    }

    info!(kind = %kind, delivery = %delivery, repo_id, "webhook accepted");
    let state = state.clone();
    tokio::spawn(async move {
        // A default-branch push can change `.github/anastome.yml`; drop the
        // cached copy before adopting/routing so this reconcile reads it.
        if kind == "push" {
            engine::handle_push(&state, &payload).await;
        }

        // Adopt a recreated repository or a changed installation before routing
        // the event; otherwise the stale id is silently ignored.
        match engine::adopt_webhook_repo(&state, &payload).await {
            Some(problem) => engine::report_config_problem(&state, &payload, problem).await,
            None => engine::report_managed_config_problem(&state, &payload).await,
        }

        // Installing the App, or changing which repositories it can see, is
        // the only webhook that changes the installation listing. Reconcile no
        // longer rediscovers on every event: that burned the API quota.
        if matches!(kind.as_str(), "installation" | "installation_repositories") {
            engine::discover_repos(&state).await;
        }

        if kind == "issue_comment" {
            if let Err(err) = engine::handle_comment(state.clone(), payload).await {
                warn!(
                    delivery = %delivery,
                    error = %error_chain(&err),
                    "command handling failed"
                );
            }
            // Commands can change queue state (enqueue), so wake the worker
            // instead of waiting for the next periodic tick.
            state.reconcile.request();
            return;
        }

        let action = payload["action"].as_str().unwrap_or_default();
        if kind == "pull_request" && action == "closed" {
            engine::handle_closed(state.clone(), &payload).await;
        }

        // Adding or removing a label emits `pull_request labeled/unlabeled`.
        // Repainting our own labels must not start another full reconcile; the
        // sync that caused the event is already idempotent.
        let own_label_change = kind == "pull_request"
            && matches!(action, "labeled" | "unlabeled")
            && payload["sender"]["login"].as_str() == Some(state.bot_login.as_str());
        if !own_label_change {
            // A CI run can deliver dozens of events in a few seconds. Coalesce
            // them into one reconcile instead of one full API pass per event.
            state.reconcile.request();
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
