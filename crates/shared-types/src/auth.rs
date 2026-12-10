//! Cryptographic request authentication and envelope types.
//!
//! Enforces:
//! 1. Ed25519 signature verification against the claimant's public key.
//! 2. Binding to network, endpoint, action, user_pubkey, nonce, timestamp, and payload digest.
//! 3. Replay prevention with unique nonces.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const AXIOM_AUTH_DOMAIN: &str = "axiom-auth:v1";

/// Generic authenticated request envelope proving client wallet ownership.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthEnvelope<T> {
    /// Inner payload data
    pub payload: T,
    /// Authenticated user / owner public key
    pub user_pubkey: String,
    /// Unique nonce / idempotency key to prevent replay attacks
    pub nonce: String,
    /// Unix timestamp in milliseconds when request was signed
    pub timestamp_ms: u64,
    /// Target network cluster (e.g. "mainnet-beta", "devnet", "localnet")
    pub network: String,
    /// Canonical endpoint path (e.g. "/api/v1/limit-orders/create")
    pub endpoint: String,
    /// Action identifier (e.g. "create_order", "cancel_order", "heartbeat")
    pub action: String,
    /// Base58-encoded Ed25519 signature over canonical signing message
    pub signature_base58: String,
}

impl<T> AuthEnvelope<T> {
    pub fn new(
        payload: T,
        user_pubkey: impl Into<String>,
        nonce: impl Into<String>,
        timestamp_ms: u64,
        network: impl Into<String>,
        endpoint: impl Into<String>,
        action: impl Into<String>,
        signature_base58: impl Into<String>,
    ) -> Self {
        Self {
            payload,
            user_pubkey: user_pubkey.into(),
            nonce: nonce.into(),
            timestamp_ms,
            network: network.into(),
            endpoint: endpoint.into(),
            action: action.into(),
            signature_base58: signature_base58.into(),
        }
    }

    /// Computes the canonical message that must be signed.
    pub fn canonical_message(&self) -> Result<String, serde_json::Error>
    where
        T: Serialize,
    {
        let digest = compute_payload_digest(&self.payload)?;
        Ok(canonical_auth_message(
            &self.network,
            &self.endpoint,
            &self.action,
            &self.user_pubkey,
            &self.nonce,
            self.timestamp_ms,
            &digest,
        ))
    }
}

/// Request envelope for read-only GET queries where there is no request body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryAuthHeaders {
    pub user_pubkey: String,
    pub nonce: String,
    pub timestamp_ms: u64,
    pub network: String,
    pub endpoint: String,
    pub action: String,
    pub signature_base58: String,
}

impl QueryAuthHeaders {
    pub fn canonical_message(&self, query_digest_hex: &str) -> String {
        canonical_auth_message(
            &self.network,
            &self.endpoint,
            &self.action,
            &self.user_pubkey,
            &self.nonce,
            self.timestamp_ms,
            query_digest_hex,
        )
    }
}

/// Computes canonical SHA-256 hex digest of a JSON serializable payload.
pub fn compute_payload_digest<T: Serialize>(payload: &T) -> Result<String, serde_json::Error> {
    let bytes = serde_json::to_vec(payload)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let result = hasher.finalize();
    Ok(format!("{:x}", result))
}

/// Computes SHA-256 hex digest of raw bytes (e.g. query strings).
pub fn compute_raw_digest(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    format!("{:x}", result)
}

/// Generates the canonical signing message string.
/// Format: `axiom-auth:v1:{network}:{endpoint}:{action}:{user_pubkey}:{nonce}:{timestamp_ms}:{payload_sha256_hex}`
pub fn canonical_auth_message(
    network: &str,
    endpoint: &str,
    action: &str,
    user_pubkey: &str,
    nonce: &str,
    timestamp_ms: u64,
    payload_digest_hex: &str,
) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}:{}",
        AXIOM_AUTH_DOMAIN,
        network,
        endpoint,
        action,
        user_pubkey,
        nonce,
        timestamp_ms,
        payload_digest_hex
    )
}

/// Request to provision a dedicated sub-wallet for Mode 2 execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionDedicatedWalletRequest {
    /// Purpose description
    pub purpose: String,
    /// Policy version acknowledged by user
    pub policy_version: u32,
    /// Explicit text acknowledgment that server holds sub-wallet keys
    pub client_acknowledgement: String,
}

/// Response returned when a dedicated sub-wallet has been provisioned.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionDedicatedWalletResponse {
    /// The user's primary identity that authorized provisioning
    pub user_pubkey: String,
    /// The newly provisioned dedicated sub-wallet public key
    pub dedicated_wallet_pubkey: String,
    /// Active policy version
    pub policy_version: u32,
    /// Timestamp of provisioning
    pub created_at: i64,
}

