use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::json;

use crate::tx_summary::current_iso8601_timestamps;
use crate::state::AppState;

pub async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    let db_status = match state.inner.db.check_readiness() {
        Ok(_) => "ready",
        Err(e) => {
            tracing::error!("Database readiness check failed: {}", e);
            "unavailable"
        }
    };

    let keeper_health = state.inner.keeper.health();

    let journal_mode = state
        .inner
        .db
        .get_journal_mode()
        .unwrap_or_else(|_| "unknown".to_string())
        .to_uppercase();

    let storage_ready = db_status == "ready";
    let keeper_healthy = keeper_health.consecutive_errors < 10 && keeper_health.is_running;
    let is_healthy = storage_ready && keeper_healthy;

    let http_status = if is_healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    let (timestamp, _) = current_iso8601_timestamps();
    let body = json!({
        "status": if is_healthy { "healthy" } else { "degraded" },
        "service": "trading-server",
        "timestamp": timestamp,
        "storage": {
            "status": db_status,
            "journal_mode": journal_mode,
            "path": state.inner.db.db_path().unwrap_or("in-memory"),
        },
        "keeper": keeper_health,
    });

    (http_status, Json(body))
}
