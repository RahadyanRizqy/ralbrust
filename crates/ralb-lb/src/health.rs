use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{header::ACCEPT, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::{Json, Router};
use ralb_common::StatsFrontendConfig;
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::balancer::RalbBalancer;
use crate::stats_ui::render_stats_html;

#[derive(Clone)]
struct AdminState {
    balancer: Arc<RalbBalancer>,
    stats_cfg: StatsFrontendConfig,
}

#[derive(Deserialize)]
pub struct SelectQuery {
    /// Selection strategy: `"least_busy"` (default) or `"weighted"`.
    pub mode: Option<String>,
}

#[derive(Deserialize)]
pub struct StatsQuery {
    /// Auto-refresh interval in seconds (`0` pauses auto-refresh).
    pub refresh: Option<u64>,
    /// Set `format=json` to force JSON on `/stats` even when Stats UI is enabled.
    pub format: Option<String>,
}

/// Builds the lightweight Axum HTTP admin + optional HAProxy-style Stats UI router.
///
/// - Always exposes JSON APIs: `GET /health`, `GET /api/stats`, `GET /select`.
/// - When `stats_cfg.enabled == true` (`stats enable` or `STATS_UI_ENABLED=true`):
///   - Serves the zero-JS HAProxy-style HTML dashboard at `stats_cfg.uri` (e.g. `/stats`),
///     `GET /`, and `GET /ui`.
///   - `GET /stats` still returns JSON if `?format=json` or `Accept: application/json` is sent.
/// - When `stats_cfg.enabled == false`:
///   - HTML UI routes are not mounted; `GET /stats` returns JSON directly.
pub fn build_admin_router(
    balancer: Arc<RalbBalancer>,
    stats_cfg: StatsFrontendConfig,
) -> Router {
    let enabled = stats_cfg.enabled;
    let custom_uri = stats_cfg.uri.clone();

    let state = AdminState {
        balancer,
        stats_cfg,
    };

    let mut router = Router::new()
        .route("/health", get(get_health))
        .route("/api/stats", get(get_stats_json))
        .route("/stats", get(get_stats_smart))
        .route("/select", get(get_select));

    if enabled {
        router = router
            .route("/", get(get_stats_ui))
            .route("/ui", get(get_stats_ui));

        if custom_uri != "/" && custom_uri != "/ui" && custom_uri != "/stats" {
            router = router.route(&custom_uri, get(get_stats_ui));
        }
    }

    router.with_state(state)
}

/// Runs the lightweight HTTP admin / Stats UI server until `shutdown` signals `true`.
pub async fn run_admin_server(
    listener: TcpListener,
    balancer: Arc<RalbBalancer>,
    stats_cfg: StatsFrontendConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let ui_enabled = stats_cfg.enabled;
    let uri = stats_cfg.uri.clone();
    let refresh = stats_cfg.refresh_secs;
    let app = build_admin_router(balancer, stats_cfg);

    if ui_enabled {
        info!(
            stats_uri = %uri,
            refresh_secs = refresh,
            "[SUCCESS] HAProxy-style Stats UI enabled"
        );
    } else {
        info!("Stats UI disabled (set `ui enabled` in [stats] of ralb.cfg or STATS_UI_ENABLED=true)");
    }

    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        while !*shutdown.borrow() {
            if shutdown.changed().await.is_err() {
                break;
            }
        }
        info!("stopping HTTP admin/stats server");
    });

    if let Err(err) = server.await {
        warn!(error = %err, "HTTP admin/stats server exited with error");
    }
}

async fn get_stats_ui(
    State(state): State<AdminState>,
    Query(query): Query<StatsQuery>,
) -> Html<String> {
    let refresh_secs = query
        .refresh
        .unwrap_or(state.stats_cfg.refresh_secs)
        .min(300);
    let health = state.balancer.health_snapshot();
    let stats = state.balancer.stats_snapshot();
    Html(render_stats_html(
        &health,
        &stats,
        &state.stats_cfg.uri,
        refresh_secs,
    ))
}

async fn get_stats_smart(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(query): Query<StatsQuery>,
) -> impl IntoResponse {
    let force_json = query
        .format
        .as_deref()
        .is_some_and(|f| f.eq_ignore_ascii_case("json"));

    let accept_html = headers
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/html"))
        .unwrap_or(false);

    if state.stats_cfg.enabled
        && !force_json
        && (accept_html || state.stats_cfg.uri == "/stats")
        && !prefers_json_only(&headers)
    {
        let refresh_secs = query
            .refresh
            .unwrap_or(state.stats_cfg.refresh_secs)
            .min(300);
        let health = state.balancer.health_snapshot();
        let stats = state.balancer.stats_snapshot();
        return Html(render_stats_html(
            &health,
            &stats,
            &state.stats_cfg.uri,
            refresh_secs,
        ))
        .into_response();
    }

    Json(state.balancer.stats_snapshot()).into_response()
}

fn prefers_json_only(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("application/json") && !s.contains("text/html"))
}

async fn get_health(State(state): State<AdminState>) -> impl IntoResponse {
    Json(state.balancer.health_snapshot())
}

async fn get_stats_json(State(state): State<AdminState>) -> impl IntoResponse {
    Json(state.balancer.stats_snapshot())
}

async fn get_select(
    State(state): State<AdminState>,
    Query(query): Query<SelectQuery>,
) -> impl IntoResponse {
    let weighted = matches!(
        query
            .mode
            .as_deref()
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("weighted")
    );

    match state.balancer.select_node(weighted) {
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
