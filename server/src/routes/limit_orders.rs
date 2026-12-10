//! REST API endpoints for Limit Order creation, lifecycle management,
//! Mode 1 client coordination, and Mode 2 isolated dedicated signing.
//!
//! Enforces:
//! 1. All mutating and sensitive read endpoints require Ed25519 wallet-signed authorization.
//! 2. Unique nonces prevent replay attacks.
//! 3. Requests are bound to network, endpoint, action, and payload hash.
//! 4. Mode 2 sub-wallet provisioning path is explicitly protected.
//! 5. Callers cannot submit arbitrary transaction candidates for server execution.

use axum::Json;
use axum::extract::{Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};

use shared_types::auth::{
    AuthEnvelope, ProvisionDedicatedWalletRequest, ProvisionDedicatedWalletResponse,
};
use shared_types::limit_order::CreateLimitOrderRequest;

use crate::auth::{verify_auth_envelope, verify_query_auth};
use crate::state::AppState;

pub const DEFAULT_NETWORK: &str = "mainnet-beta";

#[derive(Debug, Deserialize, Serialize)]
pub struct ListOrdersQuery {
    pub user_pubkey: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CancelOrderRequest {
    pub order_id: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HeartbeatRequest {
    pub client_status: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Mode2RevokeRequest {
    pub identifier: String,
    pub reason: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AuditLogQuery {
    pub wallet_pubkey: String,
}

#[derive(Debug, Serialize)]
pub struct LimitOrderResponse<T> {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

const MODE2_PROVISION_ACKNOWLEDGEMENT: &str = "I consent to the server holding the isolated key for this sub-wallet and understand I should only fund it with capital intended for active limit orders.";

impl<T> LimitOrderResponse<T> {
    pub fn ok(data: T) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(msg.into()),
        }
    }
}

/// Handler for creating a new limit order (Mode 1 or Mode 2) with wallet signature.
pub async fn create_limit_order_handler(
    State(state): State<AppState>,
    Json(envelope): Json<AuthEnvelope<CreateLimitOrderRequest>>,
) -> impl IntoResponse {
    if let Err(err) = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/create",
        "create_order",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(LimitOrderResponse::err(format!(
                "Authentication failed: {}",
                err
            ))),
        );
    }

    // Ensure the order's declared user_pubkey matches the authenticated signature pubkey
    if envelope.payload.user_pubkey != envelope.user_pubkey {
        return (
            StatusCode::FORBIDDEN,
            Json(LimitOrderResponse::err(
                "Order user_pubkey does not match signing wallet",
            )),
        );
    }

    match state.inner.order_book.create_order(envelope.payload) {
        Ok(order) => (StatusCode::CREATED, Json(LimitOrderResponse::ok(order))),
        Err(err) => (StatusCode::BAD_REQUEST, Json(LimitOrderResponse::err(err))),
    }
}

/// Handler for listing all orders for a user with wallet-authenticated headers.
pub async fn list_limit_orders_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<ListOrdersQuery>,
) -> impl IntoResponse {
    let auth_user = match verify_query_auth(
        &headers,
        raw_query.as_deref().unwrap_or("").as_bytes(),
        "/api/v1/limit-orders/list",
        "list_orders",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(LimitOrderResponse::err(format!(
                    "Authentication failed: {}",
                    err
                ))),
            );
        }
    };

    if auth_user != query.user_pubkey {
        return (
            StatusCode::FORBIDDEN,
            Json(LimitOrderResponse::err(
                "Cannot query orders belonging to another wallet",
            )),
        );
    }

    let orders = state
        .inner
        .order_book
        .list_orders_for_user(&query.user_pubkey);
    (StatusCode::OK, Json(LimitOrderResponse::ok(orders)))
}

/// Handler for cancelling an active limit order with wallet signature.
pub async fn cancel_limit_order_handler(
    State(state): State<AppState>,
    Json(envelope): Json<AuthEnvelope<CancelOrderRequest>>,
) -> impl IntoResponse {
    if let Err(err) = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(LimitOrderResponse::err(format!(
                "Authentication failed: {}",
                err
            ))),
        );
    }

    match state
        .inner
        .order_book
        .cancel_order(envelope.payload.order_id, &envelope.user_pubkey)
    {
        Ok(order) => (StatusCode::OK, Json(LimitOrderResponse::ok(order))),
        Err(err) => (StatusCode::BAD_REQUEST, Json(LimitOrderResponse::err(err))),
    }
}

/// Handler for desktop client heartbeat (Mode 1 presence) with wallet signature.
pub async fn client_heartbeat_handler(
    State(state): State<AppState>,
    Json(envelope): Json<AuthEnvelope<HeartbeatRequest>>,
) -> impl IntoResponse {
    if let Err(err) = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/heartbeat",
        "heartbeat",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(LimitOrderResponse::err(format!(
                "Authentication failed: {}",
                err
            ))),
        );
    }

    let resumed = state
        .inner
        .mode1_service
        .handle_client_heartbeat(&envelope.user_pubkey);
    (
        StatusCode::OK,
        Json(LimitOrderResponse::ok(serde_json::json!({
            "online": true,
            "resumed_orders_count": resumed.len()
        }))),
    )
}

/// Handler for querying pending signature requests for Mode 1 with wallet-authenticated headers.
pub async fn pending_signatures_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<ListOrdersQuery>,
) -> impl IntoResponse {
    let auth_user = match verify_query_auth(
        &headers,
        raw_query.as_deref().unwrap_or("").as_bytes(),
        "/api/v1/limit-orders/pending-signatures",
        "pending_signatures",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(LimitOrderResponse::err(format!(
                    "Authentication failed: {}",
                    err
                ))),
            );
        }
    };

    if auth_user != query.user_pubkey {
        return (
            StatusCode::FORBIDDEN,
            Json(LimitOrderResponse::err(
                "Cannot query pending signatures for another wallet",
            )),
        );
    }

    let pending = state
        .inner
        .order_book
        .list_pending_signatures_for_user(&query.user_pubkey);
    (StatusCode::OK, Json(LimitOrderResponse::ok(pending)))
}

/// Handler for provisioning a dedicated Mode 2 sub-wallet.
pub async fn mode2_provision_handler(
    State(state): State<AppState>,
    Json(envelope): Json<AuthEnvelope<ProvisionDedicatedWalletRequest>>,
) -> impl IntoResponse {
    if let Err(err) = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/mode2/provision-wallet",
        "provision_wallet",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(LimitOrderResponse::err(format!(
                "Authentication failed: {}",
                err
            ))),
        );
    }

    if envelope.payload.client_acknowledgement.trim() != MODE2_PROVISION_ACKNOWLEDGEMENT
        || envelope.payload.purpose.trim().is_empty()
        || envelope.payload.policy_version != 1
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(LimitOrderResponse::err(
                "Provisioning requires a non-empty purpose, acknowledgement, and supported policy version",
            )),
        );
    }

    match state
        .inner
        .mode2_vault
        .provision_dedicated_wallet(&envelope.user_pubkey)
    {
        Ok(dedicated_pubkey) => {
            let resp = ProvisionDedicatedWalletResponse {
                user_pubkey: envelope.user_pubkey,
                dedicated_wallet_pubkey: dedicated_pubkey.to_string(),
                policy_version: envelope.payload.policy_version,
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
            };
            (StatusCode::CREATED, Json(LimitOrderResponse::ok(resp)))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(LimitOrderResponse::err(e.to_string())),
        ),
    }
}

/// Handler for emergency revocation of Mode 2 signing authority with wallet signature.
pub async fn mode2_revoke_handler(
    State(state): State<AppState>,
    Json(envelope): Json<AuthEnvelope<Mode2RevokeRequest>>,
) -> impl IntoResponse {
    if let Err(err) = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/mode2/revoke",
        "revoke_authority",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(LimitOrderResponse::err(format!(
                "Authentication failed: {}",
                err
            ))),
        );
    }

    let owned_wallet = state
        .inner
        .db
        .get_dedicated_wallet(&envelope.payload.identifier)
        .ok()
        .flatten()
        .map(|record| record.owner_pubkey == envelope.user_pubkey)
        .unwrap_or(false);
    if !owned_wallet {
        return (
            StatusCode::FORBIDDEN,
            Json(LimitOrderResponse::err(
                "Cannot revoke a Mode 2 wallet owned by another account",
            )),
        );
    }

    match state.inner.mode2_vault.revoke_wallet(
        &envelope.payload.identifier,
        &envelope.user_pubkey,
        &envelope.payload.reason,
    ) {
        Ok(_) => (
            StatusCode::OK,
            Json(LimitOrderResponse::ok(serde_json::json!({
                "revoked": true,
                "identifier": envelope.payload.identifier
            }))),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(LimitOrderResponse::err(e.to_string())),
        ),
    }
}

/// Handler for querying the Mode 2 audit log with authenticated headers.
pub async fn mode2_audit_log_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<AuditLogQuery>,
) -> impl IntoResponse {
    let auth_user = match verify_query_auth(
        &headers,
        raw_query.as_deref().unwrap_or("").as_bytes(),
        "/api/v1/limit-orders/mode2/audit-log",
        "read_audit_log",
        DEFAULT_NETWORK,
        &state.inner.db,
    ) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(LimitOrderResponse::err(format!(
                    "Authentication failed: {}",
                    err
                ))),
            );
        }
    };

    // Verify caller owns this dedicated wallet or is authorized
    let wallets = state
        .inner
        .db
        .get_dedicated_wallets_for_owner(&auth_user)
        .unwrap_or_default();

    let owns_wallet = wallets
        .iter()
        .any(|w| w.wallet_pubkey == query.wallet_pubkey);
    if !owns_wallet && auth_user != query.wallet_pubkey {
        return (
            StatusCode::FORBIDDEN,
            Json(LimitOrderResponse::err(
                "Cannot view audit records for another wallet",
            )),
        );
    }

    match state
        .inner
        .mode2_vault
        .get_audit_log_for_wallet(&query.wallet_pubkey)
    {
        Ok(log) => (StatusCode::OK, Json(LimitOrderResponse::ok(log))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(LimitOrderResponse::err(e.to_string())),
        ),
    }
}
