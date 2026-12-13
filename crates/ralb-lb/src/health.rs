use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::balancer::RalbBalancer;

#[derive(Deserialize)]
pub struct SelectQuery {
    /// Selection strategy: `"least_busy"` (default) or `"weighted"`.
    pub mode: Option<String>,
}

/// Builds the lightweight Axum HTTP admin router exposing `/health`, `/stats`,
/// and `/select` (not used on the critical binary metric path).
pub fn build_admin_router(balancer: Arc<RalbBalancer>) -> Router {
    Router::new()
        .route("/health", get(get_health))
        .route("/stats", get(get_stats))
        .route("/select", get(get_select))
        .with_state(balancer)
}

/// Runs the lightweight HTTP admin server until `shutdown` signals `true`.
pub async fn run_admin_server(
    listener: TcpListener,
    balancer: Arc<RalbBalancer>,
    mut shutdown: watch::Receiver<bool>,
) {
    let app = build_admin_router(balancer);

    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        while !*shutdown.borrow() {
            if shutdown.changed().await.is_err() {
                break;
            }
        }
        info!("stopping HTTP admin server");
    });

    if let Err(err) = server.await {
        warn!(error = %err, "HTTP admin server exited with error");
    }
}

async fn get_health(State(balancer): State<Arc<RalbBalancer>>) -> impl IntoResponse {
    Json(balancer.health_snapshot())
}

async fn get_stats(State(balancer): State<Arc<RalbBalancer>>) -> impl IntoResponse {
    Json(balancer.stats_snapshot())
}

async fn get_select(
    State(balancer): State<Arc<RalbBalancer>>,
    Query(query): Query<SelectQuery>,
) -> impl IntoResponse {
    let weighted = matches!(
        query.mode.as_deref().map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("weighted")
    );

    match balancer.select_node(weighted) {
        Some(selected) => {
            debug!(
                node_id = %selected.node_id,
                score = format_args!("{:.4}", selected.score),
                weight = selected.weight,
                weighted,
                "[SUCCESS] GET /select resolved target node"
            );
            (StatusCode::OK, Json(json!(selected))).into_response()
        }
        None => {
            warn!("[WARN] GET /select failed: no healthy nodes available");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "no healthy nodes available" })),
            )
                .into_response()
        }
    }
}
