//! Server-side cryptographic authentication and authorization verification.
//!
//! Enforces:
//! 1. Proves wallet ownership via Ed25519 signature verification against claimant pubkey.
//! 2. Canonical message binding to network, endpoint, action, user_pubkey, nonce, timestamp, and payload digest.
//! 3. Replay prevention with unique nonces persisted in SQLite.
//! 4. Bounded timestamp window (rejects expired timestamps and future timestamps).

use axum::http::HeaderMap;
use serde::Serialize;
use shared_types::auth::{
    AuthEnvelope, canonical_auth_message, compute_payload_digest, compute_raw_digest,
};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

use crate::limit_orders::db::LimitOrderDb;

pub const MAX_TIMESTAMP_DRIFT_MS: u64 = 60_000; // 60 seconds
pub const MAX_FUTURE_DRIFT_MS: u64 = 10_000; // 10 seconds

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("Missing authentication header: {0}")]
    MissingHeader(String),
    #[error("Invalid public key: {0}")]
    InvalidPubkey(String),
    #[error("Invalid signature: {0}")]
    InvalidSignature(String),
    #[error(
        "Cryptographic signature verification failed: signature does not match public key and payload"
    )]
    SignatureVerificationFailed,
    #[error("Request timestamp expired or in the future: request={request_ms}, server={server_ms}")]
    TimestampOutOfWindow { request_ms: u64, server_ms: u64 },
    #[error("Replay attack detected: nonce {0} was already processed")]
    ReplayDetected(String),
    #[error("Payload digest mismatch: expected {expected}, computed {computed}")]
    PayloadDigestMismatch { expected: String, computed: String },
    #[error("Network mismatch: expected {expected}, received {received}")]
    NetworkMismatch { expected: String, received: String },
    #[error("Endpoint path mismatch: expected {expected}, received {received}")]
    EndpointMismatch { expected: String, received: String },
    #[error("Action mismatch: expected {expected}, received {received}")]
    ActionMismatch { expected: String, received: String },
    #[error("Database error: {0}")]
    Database(String),
    #[error("Serialization error: {0}")]
    Serialization(String),
}

/// Verifies a mutating JSON request wrapped in an `AuthEnvelope<T>`.
pub fn verify_auth_envelope<T: Serialize>(
    envelope: &AuthEnvelope<T>,
    expected_endpoint: &str,
    expected_action: &str,
    expected_network: &str,
    db: &LimitOrderDb,
) -> Result<(), AuthError> {
    // 1. Verify endpoint, action, and network binding
    if envelope.endpoint != expected_endpoint {
        return Err(AuthError::EndpointMismatch {
            expected: expected_endpoint.to_string(),
            received: envelope.endpoint.clone(),
        });
    }
    if envelope.action != expected_action {
        return Err(AuthError::ActionMismatch {
            expected: expected_action.to_string(),
            received: envelope.action.clone(),
        });
    }
    if envelope.network != expected_network {
        return Err(AuthError::NetworkMismatch {
            expected: expected_network.to_string(),
            received: envelope.network.clone(),
        });
    }

    // 2. Validate timestamp against server clock
    let now_ms = now_millis();
    if envelope.timestamp_ms > now_ms + MAX_FUTURE_DRIFT_MS
        || now_ms.saturating_sub(envelope.timestamp_ms) > MAX_TIMESTAMP_DRIFT_MS
    {
        return Err(AuthError::TimestampOutOfWindow {
            request_ms: envelope.timestamp_ms,
            server_ms: now_ms,
        });
    }

    // 3. Compute canonical payload digest
    let payload_digest = compute_payload_digest(&envelope.payload)
        .map_err(|e| AuthError::Serialization(e.to_string()))?;

    // 4. Construct canonical signing message
    let canonical_msg = canonical_auth_message(
        &envelope.network,
        &envelope.endpoint,
        &envelope.action,
        &envelope.user_pubkey,
        &envelope.nonce,
        envelope.timestamp_ms,
        &payload_digest,
    );

    // 5. Cryptographic signature check (MUST precede nonce consumption to prevent DoS)
    let pubkey = Pubkey::from_str(&envelope.user_pubkey)
        .map_err(|e| AuthError::InvalidPubkey(e.to_string()))?;

    let sig = Signature::from_str(&envelope.signature_base58)
        .map_err(|e| AuthError::InvalidSignature(e.to_string()))?;

    if !sig.verify(&pubkey.to_bytes(), canonical_msg.as_bytes()) {
        return Err(AuthError::SignatureVerificationFailed);
    }

    // 6. Check & record nonce in database (replay protection)
    let is_fresh = db
        .record_nonce_if_not_seen(
            &envelope.nonce,
            &envelope.user_pubkey,
            &envelope.action,
            envelope.timestamp_ms,
        )
        .map_err(|e| AuthError::Database(e.to_string()))?;

    if !is_fresh {
        return Err(AuthError::ReplayDetected(envelope.nonce.clone()));
    }

    Ok(())
}

/// Verifies authenticated query headers for GET endpoints (e.g. list orders, audit logs).
pub fn verify_query_auth(
    headers: &HeaderMap,
    query_bytes: &[u8],
    expected_endpoint: &str,
    expected_action: &str,
    expected_network: &str,
    db: &LimitOrderDb,
) -> Result<String, AuthError> {
    let user_pubkey = get_header(headers, "x-axiom-user-pubkey")?;
    let nonce = get_header(headers, "x-axiom-nonce")?;
    let timestamp_str = get_header(headers, "x-axiom-timestamp-ms")?;
    let network = get_header(headers, "x-axiom-network")?;
    let endpoint = get_header(headers, "x-axiom-endpoint")?;
    let action = get_header(headers, "x-axiom-action")?;
    let signature_base58 = get_header(headers, "x-axiom-signature")?;

    let timestamp_ms: u64 = timestamp_str
        .parse()
        .map_err(|_| AuthError::TimestampOutOfWindow {
            request_ms: 0,
            server_ms: now_millis(),
        })?;

    // 1. Verify endpoint, action, and network binding
    if endpoint != expected_endpoint {
        return Err(AuthError::EndpointMismatch {
            expected: expected_endpoint.to_string(),
            received: endpoint,
        });
    }
    if action != expected_action {
        return Err(AuthError::ActionMismatch {
            expected: expected_action.to_string(),
            received: action,
        });
    }
    if network != expected_network {
        return Err(AuthError::NetworkMismatch {
            expected: expected_network.to_string(),
            received: network,
        });
    }

    // 2. Validate timestamp
    let now_ms = now_millis();
    if timestamp_ms > now_ms + MAX_FUTURE_DRIFT_MS
        || now_ms.saturating_sub(timestamp_ms) > MAX_TIMESTAMP_DRIFT_MS
    {
        return Err(AuthError::TimestampOutOfWindow {
            request_ms: timestamp_ms,
            server_ms: now_ms,
        });
    }

    // 3. Digest of query parameters
    let query_digest = compute_raw_digest(query_bytes);

    // 4. Canonical message
    let canonical_msg = canonical_auth_message(
        &network,
        &endpoint,
        &action,
        &user_pubkey,
        &nonce,
        timestamp_ms,
        &query_digest,
    );

    // 5. Cryptographic verification (MUST precede nonce consumption to prevent DoS)
    let pubkey =
        Pubkey::from_str(&user_pubkey).map_err(|e| AuthError::InvalidPubkey(e.to_string()))?;
    let sig = Signature::from_str(&signature_base58)
        .map_err(|e| AuthError::InvalidSignature(e.to_string()))?;

    if !sig.verify(&pubkey.to_bytes(), canonical_msg.as_bytes()) {
        return Err(AuthError::SignatureVerificationFailed);
    }

    // 6. Nonce deduplication
    let is_fresh = db
        .record_nonce_if_not_seen(&nonce, &user_pubkey, &action, timestamp_ms)
        .map_err(|e| AuthError::Database(e.to_string()))?;

    if !is_fresh {
        return Err(AuthError::ReplayDetected(nonce));
    }

    Ok(user_pubkey)
}

fn get_header(headers: &HeaderMap, key: &str) -> Result<String, AuthError> {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .ok_or_else(|| AuthError::MissingHeader(key.to_string()))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use solana_sdk::signature::Keypair;
    use solana_sdk::signer::Signer;

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct DummyPayload {
        order_id: u64,
        amount: u64,
    }

    #[test]
    fn test_valid_auth_envelope_succeeds() {
        let db = LimitOrderDb::in_memory().unwrap();
        let keypair = Keypair::new();
        let pubkey_str = keypair.pubkey().to_string();

        let payload = DummyPayload {
            order_id: 42,
            amount: 1000,
        };
        let now_ms = now_millis();
        let nonce = "test-nonce-12345";
        let network = "mainnet-beta";
        let endpoint = "/api/v1/test";
        let action = "test_action";

        let digest = compute_payload_digest(&payload).unwrap();
        let msg = canonical_auth_message(
            network,
            endpoint,
            action,
            &pubkey_str,
            nonce,
            now_ms,
            &digest,
        );
        let sig = keypair.sign_message(msg.as_bytes());

        let envelope = AuthEnvelope::new(
            payload,
            &pubkey_str,
            nonce,
            now_ms,
            network,
            endpoint,
            action,
            sig.to_string(),
        );

        assert!(verify_auth_envelope(&envelope, endpoint, action, network, &db).is_ok());
    }

    #[test]
    fn test_replay_attack_rejected() {
        let db = LimitOrderDb::in_memory().unwrap();
        let keypair = Keypair::new();
        let pubkey_str = keypair.pubkey().to_string();

        let payload = DummyPayload {
            order_id: 1,
            amount: 50,
        };
        let now_ms = now_millis();
        let nonce = "replay-nonce-999";
        let network = "mainnet-beta";
        let endpoint = "/api/v1/test";
        let action = "test_action";

        let digest = compute_payload_digest(&payload).unwrap();
        let msg = canonical_auth_message(
            network,
            endpoint,
            action,
            &pubkey_str,
            nonce,
            now_ms,
            &digest,
        );
        let sig = keypair.sign_message(msg.as_bytes());

        let envelope = AuthEnvelope::new(
            payload,
            &pubkey_str,
            nonce,
            now_ms,
            network,
            endpoint,
            action,
            sig.to_string(),
        );

        // First attempt succeeds
        assert!(verify_auth_envelope(&envelope, endpoint, action, network, &db).is_ok());
        // Second attempt with same nonce fails
        let err = verify_auth_envelope(&envelope, endpoint, action, network, &db).unwrap_err();
        assert!(matches!(err, AuthError::ReplayDetected(_)));
    }

    #[test]
    fn test_tampered_payload_rejected() {
        let db = LimitOrderDb::in_memory().unwrap();
        let keypair = Keypair::new();
        let pubkey_str = keypair.pubkey().to_string();

        let payload = DummyPayload {
            order_id: 1,
            amount: 50,
        };
        let now_ms = now_millis();
        let nonce = "tamper-nonce-1";
        let network = "mainnet-beta";
        let endpoint = "/api/v1/test";
        let action = "test_action";

        let digest = compute_payload_digest(&payload).unwrap();
        let msg = canonical_auth_message(
            network,
            endpoint,
            action,
            &pubkey_str,
            nonce,
            now_ms,
            &digest,
        );
        let sig = keypair.sign_message(msg.as_bytes());

        // Adversary alters payload amount
        let tampered_payload = DummyPayload {
            order_id: 1,
            amount: 999999,
        };

        let envelope = AuthEnvelope::new(
            tampered_payload,
            &pubkey_str,
            nonce,
            now_ms,
            network,
            endpoint,
            action,
            sig.to_string(),
        );

        let err = verify_auth_envelope(&envelope, endpoint, action, network, &db).unwrap_err();
        assert!(matches!(err, AuthError::SignatureVerificationFailed));
    }

    #[test]
    fn test_expired_timestamp_rejected() {
        let db = LimitOrderDb::in_memory().unwrap();
        let keypair = Keypair::new();
        let pubkey_str = keypair.pubkey().to_string();

        let payload = DummyPayload {
            order_id: 1,
            amount: 50,
        };
        // 5 minutes old
        let old_ms = now_millis() - 300_000;
        let nonce = "expired-nonce-1";
        let network = "mainnet-beta";
        let endpoint = "/api/v1/test";
        let action = "test_action";

        let digest = compute_payload_digest(&payload).unwrap();
        let msg = canonical_auth_message(
            network,
            endpoint,
            action,
            &pubkey_str,
            nonce,
            old_ms,
            &digest,
        );
        let sig = keypair.sign_message(msg.as_bytes());

        let envelope = AuthEnvelope::new(
            payload,
            &pubkey_str,
            nonce,
            old_ms,
            network,
            endpoint,
            action,
            sig.to_string(),
        );

        let err = verify_auth_envelope(&envelope, endpoint, action, network, &db).unwrap_err();
        assert!(matches!(err, AuthError::TimestampOutOfWindow { .. }));
    }
}
