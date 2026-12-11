pub mod auth;
pub mod jito;
pub mod jupiter;
pub mod limit_orders;
pub mod routes;
pub mod solana_rpc;
pub mod state;
pub mod tx_summary;

use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderName, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, extract::State};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use routes::compare::compare_routes_handler;
use routes::fee::fee_config_handler;
use routes::health::health_handler;
use routes::limit_orders::{
    cancel_limit_order_handler, client_heartbeat_handler, create_limit_order_handler,
    list_limit_orders_handler, mode2_audit_log_handler, mode2_provision_handler,
    mode2_revoke_handler, pending_signatures_handler,
};
use routes::swap::{prepare_swap_candidate_handler, submit_signed_swap_handler};
use state::AppState;

const HTTP_RATE_WINDOW: Duration = Duration::from_secs(60);
const HTTP_RATE_LIMIT: u32 = 120;

#[derive(Default)]
struct IpRateLimiter {
    buckets: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

async fn enforce_http_rate_limit(
    State(limiter): State<Arc<IpRateLimiter>>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if request.uri().path().starts_with("/api/v1/") {
        let ip = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip())
            .unwrap_or_else(|| IpAddr::from([127, 0, 0, 1]));
        let mut buckets = limiter.buckets.lock();
        let now = Instant::now();
        if buckets.len() > 4096 {
            buckets.retain(|_, (started, _)| now.duration_since(*started) < HTTP_RATE_WINDOW);
        }
        let bucket = buckets.entry(ip).or_insert((now, 0));
        if now.duration_since(bucket.0) >= HTTP_RATE_WINDOW {
            *bucket = (now, 0);
        }
        if bucket.1 >= HTTP_RATE_LIMIT {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(axum::http::header::RETRY_AFTER, "60")],
                "Request rate limit exceeded",
            )
                .into_response();
        }
        bucket.1 += 1;
    }
    next.run(request).await
}

fn cors_layer() -> CorsLayer {
    let mut origins = vec![
        HeaderValue::from_static("tauri://localhost"),
        HeaderValue::from_static("http://tauri.localhost"),
        HeaderValue::from_static("https://tauri.localhost"),
        HeaderValue::from_static("http://localhost:1420"),
        HeaderValue::from_static("http://127.0.0.1:1420"),
    ];
    if let Ok(configured) = std::env::var("AXIOM_ALLOWED_ORIGINS") {
        origins.extend(configured.split(',').filter_map(|value| {
            let value = value.trim();
            if value.is_empty() {
                return None;
            }
            match value.parse::<HeaderValue>() {
                Ok(origin) => Some(origin),
                Err(err) => {
                    tracing::warn!("Ignoring invalid AXIOM_ALLOWED_ORIGINS entry: {}", err);
                    None
                }
            }
        }));
    }

    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::OPTIONS,
        ])
        .allow_headers([
            CONTENT_TYPE,
            AUTHORIZATION,
            HeaderName::from_static("x-axiom-user-pubkey"),
            HeaderName::from_static("x-axiom-nonce"),
            HeaderName::from_static("x-axiom-timestamp-ms"),
            HeaderName::from_static("x-axiom-network"),
            HeaderName::from_static("x-axiom-endpoint"),
            HeaderName::from_static("x-axiom-action"),
            HeaderName::from_static("x-axiom-signature"),
        ])
}

pub fn create_app(state: AppState) -> Router {
    let limiter = Arc::new(IpRateLimiter::default());

    Router::new()
        .route("/health", get(health_handler))
        .route("/api/v1/config/fees", get(fee_config_handler))
        .route("/api/v1/routes/compare", post(compare_routes_handler))
        .route("/api/v1/swap/prepare", post(prepare_swap_candidate_handler))
        .route("/api/v1/swap/submit", post(submit_signed_swap_handler))
        // Limit orders
        .route(
            "/api/v1/limit-orders/create",
            post(create_limit_order_handler),
        )
        .route("/api/v1/limit-orders/list", get(list_limit_orders_handler))
        .route(
            "/api/v1/limit-orders/cancel",
            post(cancel_limit_order_handler),
        )
        .route(
            "/api/v1/limit-orders/heartbeat",
            post(client_heartbeat_handler),
        )
        .route(
            "/api/v1/limit-orders/pending-signatures",
            get(pending_signatures_handler),
        )
        .route(
            "/api/v1/limit-orders/mode2/provision-wallet",
            post(mode2_provision_handler),
        )
        .route(
            "/api/v1/limit-orders/mode2/revoke",
            post(mode2_revoke_handler),
        )
        .route(
            "/api/v1/limit-orders/mode2/audit-log",
            get(mode2_audit_log_handler),
        )
        .layer(middleware::from_fn_with_state(
            limiter,
            enforce_http_rate_limit,
        ))
        .layer(cors_layer())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
