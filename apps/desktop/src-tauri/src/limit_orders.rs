//! Tauri commands for Limit Orders (Mode 1 Local Signing & Mode 2 Server Authorization).
//!
//! Enforces:
//! 1. Mode 1: Desktop application signs locally using password-unlocked keystore.
//! 2. Mutating and sensitive read endpoints require Ed25519 wallet-signed authorization (AuthEnvelope).
//! 3. Requires desktop app to be online and unlocked; client heartbeat pauses orders if sleeping/locked.
//! 4. Native validation immediately before signing via transaction-safety path.
//! 5. Mode 2: Provisioning, emergency revocation, and audit logging controls.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use shared_types::auth::{
    canonical_auth_message, compute_payload_digest, compute_raw_digest, AuthEnvelope,
    ProvisionDedicatedWalletRequest, ProvisionDedicatedWalletResponse,
};
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeConfig, FeeTier};
use shared_types::limit_order::{
    CreateLimitOrderRequest, LimitOrder, LimitOrderAuditEntry, LimitOrderMode,
    OrderSignatureRequest,
};
use shared_types::swap::{PreparedSwapCandidate, SwapExecutionStatus, SwapSubmissionResult};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use transaction_validation::limit_order::validate_limit_order_candidate;
use zeroize::Zeroizing;

use crate::get_wallet_dir;
use crate::keystore::{decrypt_keypair, load_keystore};
use crate::submission::{self, HttpSolanaRpc, SolanaRpc};

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:8080";
pub const DEFAULT_NETWORK: &str = "mainnet-beta";
pub const PUBLIC_SOLANA_RPC: &str = "https://api.mainnet-beta.solana.com";

/// In-memory cache of unlocked keypairs for active sessions (zeroized on lock/shutdown).
static ACTIVE_SIGNERS: LazyLock<RwLock<HashMap<String, Arc<CachedSigner>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Session cache keeps only a zeroizing seed buffer rather than clonable Solana Keypairs.
struct CachedSigner {
    seed: Zeroizing<[u8; 32]>,
    pubkey: Pubkey,
}

impl CachedSigner {
    fn from_seed(seed: &[u8]) -> Result<Self, String> {
        use ed25519_dalek::{PublicKey, SecretKey};
        let mut secret = Zeroizing::new([0u8; 32]);
        if seed.len() < 32 {
            return Err("Keystore returned invalid signing key material".into());
        }
        secret.copy_from_slice(&seed[..32]);
        let dalek_secret = SecretKey::from_bytes(&*secret)
            .map_err(|e| format!("Unable to initialize local signer: {}", e))?;
        let dalek_public = PublicKey::from(&dalek_secret);
        Ok(Self { seed: secret, pubkey: Pubkey::new_from_array(dalek_public.to_bytes()) })
    }

    fn pubkey(&self) -> Pubkey { self.pubkey }

    fn sign_message(&self, message: &[u8]) -> Signature {
        use ed25519_dalek::{Keypair as DalekKeypair, PublicKey, SecretKey, Signer as DalekSigner};
        let secret = SecretKey::from_bytes(&*self.seed).expect("cached seed is validated");
        let public = PublicKey::from(&secret);
        let signer = DalekKeypair { secret, public };
        Signature::from(signer.sign(message).to_bytes())
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Resolves an unlocked keypair either from active session or decrypting with password.
fn resolve_signer(pubkey: &str, password: Option<&str>) -> Result<Arc<CachedSigner>, String> {
    if let Some(pwd) = password {
        if !pwd.trim().is_empty() {
            let dir = get_wallet_dir();
            let keystore = load_keystore(pubkey, &dir)
                .map_err(|e| format!("Failed to load keystore for {}: {}", pubkey, e))?;
            let keypair = decrypt_keypair(&keystore, pwd)
                .map_err(|e| format!("Failed to unlock wallet {}: {}", pubkey, e))?;

            let key_bytes = Zeroizing::new(keypair.to_bytes());
            let signer = Arc::new(CachedSigner::from_seed(&key_bytes[..32])?);
            if signer.pubkey().to_string() != pubkey {
                return Err("Keystore public key does not match requested wallet".into());
            }
            drop(keypair);

            // Store only the zeroizing seed-backed signer in the session cache.
            if let Ok(mut cache) = ACTIVE_SIGNERS.write() {
                cache.insert(pubkey.to_string(), signer.clone());
            }
            return Ok(signer);
        }
    }

    if let Ok(cache) = ACTIVE_SIGNERS.read() {
        if let Some(kp) = cache.get(pubkey) {
            return Ok(kp.clone());
        }
    }

    Err(format!(
        "Wallet {} is locked. Please enter your keystore password to authorize this action.",
        pubkey
    ))
}

/// Signs a mutating JSON payload into an AuthEnvelope.
fn sign_envelope<T: Serialize>(
    payload: T,
    signer: &CachedSigner,
    endpoint: &str,
    action: &str,
    network: &str,
) -> Result<AuthEnvelope<T>, String> {
    let now_ms = now_millis();
    let nonce = format!("{}:{}", now_ms, rand::random::<u64>());
    let digest = compute_payload_digest(&payload)
        .map_err(|e| format!("Failed to compute payload digest: {}", e))?;

    let user_pubkey = signer.pubkey().to_string();
    let msg = canonical_auth_message(
        network,
        endpoint,
        action,
        &user_pubkey,
        &nonce,
        now_ms,
        &digest,
    );

    let sig = signer.sign_message(msg.as_bytes());

    Ok(AuthEnvelope::new(
        payload,
        user_pubkey,
        nonce,
        now_ms,
        network,
        endpoint,
        action,
        sig.to_string(),
    ))
}

/// Signs query headers for read-only GET requests.
fn sign_query_headers(
    signer: &CachedSigner,
    endpoint: &str,
    action: &str,
    network: &str,
    raw_query: &str,
) -> HeaderMap {
    let now_ms = now_millis();
    let nonce = format!("{}:{}", now_ms, rand::random::<u64>());
    let query_digest = compute_raw_digest(raw_query.as_bytes());

    let user_pubkey = signer.pubkey().to_string();
    let msg = canonical_auth_message(
        network,
        endpoint,
        action,
        &user_pubkey,
        &nonce,
        now_ms,
        &query_digest,
    );

    let sig = signer.sign_message(msg.as_bytes());

    let mut headers = HeaderMap::new();
    headers.insert("x-axiom-user-pubkey", user_pubkey.parse().unwrap());
    headers.insert("x-axiom-nonce", nonce.parse().unwrap());
    headers.insert("x-axiom-timestamp-ms", now_ms.to_string().parse().unwrap());
    headers.insert("x-axiom-network", network.parse().unwrap());
    headers.insert("x-axiom-endpoint", endpoint.parse().unwrap());
    headers.insert("x-axiom-action", action.parse().unwrap());
    headers.insert("x-axiom-signature", sig.to_string().parse().unwrap());

    headers
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServerResponse<T> {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CancelOrderRequest {
    pub order_id: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub client_status: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Mode2RevokeRequest {
    pub identifier: String,
    pub reason: String,
}

/// Unlock a wallet into memory for the active trading session.
#[tauri::command]
pub fn unlock_limit_order_signer_command(
    user_pubkey: String,
    password: String,
) -> Result<bool, String> {
    let _ = resolve_signer(&user_pubkey, Some(&password))?;
    Ok(true)
}

/// Lock a wallet session and purge keypair from memory.
#[tauri::command]
pub fn lock_limit_order_signer_command(user_pubkey: String) -> Result<bool, String> {
    if let Ok(mut cache) = ACTIVE_SIGNERS.write() {
        cache.remove(&user_pubkey);
    }
    Ok(true)
}

/// Create a new Limit Order via server API with Ed25519 wallet-signed AuthEnvelope.
#[tauri::command]
pub async fn create_limit_order_command(
    req: CreateLimitOrderRequest,
    password: Option<String>,
    server_url: Option<String>,
) -> Result<LimitOrder, String> {
    let signer = resolve_signer(&req.user_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/create";
    let envelope = sign_envelope(req, &signer, endpoint, "create_order", DEFAULT_NETWORK)?;

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}", srv.trim_end_matches('/'), endpoint);

    let client = reqwest::Client::new();
    let res = client
        .post(&url)
        .json(&envelope)
        .send()
        .await
        .map_err(|e| format!("Server connection failed: {}", e))?;

    let json: ServerResponse<LimitOrder> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse response: {}", e))?;

    if json.success {
        json.data.ok_or_else(|| "Missing order data".to_string())
    } else {
        Err(json.error.unwrap_or_else(|| "Unknown error creating order".to_string()))
    }
}

/// List all limit orders for a user with signed query headers.
#[tauri::command]
pub async fn list_limit_orders_command(
    user_pubkey: String,
    password: Option<String>,
    server_url: Option<String>,
) -> Result<Vec<LimitOrder>, String> {
    let signer = resolve_signer(&user_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/list";
    let raw_query = format!("user_pubkey={}", user_pubkey);
    let headers = sign_query_headers(&signer, endpoint, "list_orders", DEFAULT_NETWORK, &raw_query);

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}?{}", srv.trim_end_matches('/'), endpoint, raw_query);

    let client = reqwest::Client::new();
    let res = client
        .get(&url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("Server connection failed: {}", e))?;

    let json: ServerResponse<Vec<LimitOrder>> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse response: {}", e))?;

    if json.success {
        Ok(json.data.unwrap_or_default())
    } else {
        Err(json.error.unwrap_or_else(|| "Failed to fetch orders".to_string()))
    }
}

/// Cancel an active limit order with Ed25519 wallet-signed AuthEnvelope.
#[tauri::command]
pub async fn cancel_limit_order_command(
    order_id: u64,
    user_pubkey: String,
    password: Option<String>,
    server_url: Option<String>,
) -> Result<LimitOrder, String> {
    let signer = resolve_signer(&user_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/cancel";
    let envelope = sign_envelope(
        CancelOrderRequest { order_id },
        &signer,
        endpoint,
        "cancel_order",
        DEFAULT_NETWORK,
    )?;

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}", srv.trim_end_matches('/'), endpoint);

    let client = reqwest::Client::new();
    let res = client
        .post(&url)
        .json(&envelope)
        .send()
        .await
        .map_err(|e| format!("Server connection failed: {}", e))?;

    let json: ServerResponse<LimitOrder> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse response: {}", e))?;

    if json.success {
        json.data.ok_or_else(|| "Missing order data".to_string())
    } else {
        Err(json.error.unwrap_or_else(|| "Failed to cancel order".to_string()))
    }
}

/// Send desktop client online heartbeat to keep Mode 1 orders active.
/// If client signer is locked, heartbeat fails closed and pauses orders.
#[tauri::command]
pub async fn send_limit_order_heartbeat_command(
    user_pubkey: String,
    password: Option<String>,
    server_url: Option<String>,
) -> Result<serde_json::Value, String> {
    let signer = resolve_signer(&user_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/heartbeat";
    let envelope = sign_envelope(
        HeartbeatRequest {
            client_status: "online".to_string(),
        },
        &signer,
        endpoint,
        "heartbeat",
        DEFAULT_NETWORK,
    )?;

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}", srv.trim_end_matches('/'), endpoint);

    let client = reqwest::Client::new();
    let res = client
        .post(&url)
        .json(&envelope)
        .send()
        .await
        .map_err(|e| format!("Heartbeat failed: {}", e))?;

    let json: ServerResponse<serde_json::Value> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse heartbeat response: {}", e))?;

    if json.success {
        Ok(json.data.unwrap_or_default())
    } else {
        Err(json.error.unwrap_or_else(|| "Heartbeat error".to_string()))
    }
}

/// Poll for pending Mode 1 signature requests for orders ready to execute with signed headers.
#[tauri::command]
pub async fn poll_pending_limit_signatures_command(
    user_pubkey: String,
    password: Option<String>,
    server_url: Option<String>,
) -> Result<Vec<OrderSignatureRequest>, String> {
    let signer = resolve_signer(&user_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/pending-signatures";
    let raw_query = format!("user_pubkey={}", user_pubkey);
    let headers = sign_query_headers(
        &signer,
        endpoint,
        "pending_signatures",
        DEFAULT_NETWORK,
        &raw_query,
    );

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}?{}", srv.trim_end_matches('/'), endpoint, raw_query);

    let client = reqwest::Client::new();
    let res = client
        .get(&url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("Failed to query pending signatures: {}", e))?;

    let json: ServerResponse<Vec<OrderSignatureRequest>> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse pending signatures: {}", e))?;

    if json.success {
        Ok(json.data.unwrap_or_default())
    } else {
        Err(json.error.unwrap_or_else(|| "Failed to retrieve pending signatures".to_string()))
    }
}

/// Mode 2: Provision a dedicated, isolated sub-wallet for server-authorized execution.
#[tauri::command]
pub async fn provision_mode2_dedicated_wallet_command(
    owner_pubkey: String,
    password: Option<String>,
    server_url: Option<String>,
) -> Result<ProvisionDedicatedWalletResponse, String> {
    let signer = resolve_signer(&owner_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/mode2/provision-wallet";
    let envelope = sign_envelope(
        ProvisionDedicatedWalletRequest {
            purpose: "Mode 2 Dedicated Trading Sub-Wallet".to_string(),
            policy_version: 1,
            client_acknowledgement: "I consent to the server holding the isolated key for this sub-wallet and understand I should only fund it with capital intended for active limit orders.".to_string(),
        },
        &signer,
        endpoint,
        "provision_wallet",
        DEFAULT_NETWORK,
    )?;

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}", srv.trim_end_matches('/'), endpoint);

    let client = reqwest::Client::new();
    let res = client
        .post(&url)
        .json(&envelope)
        .send()
        .await
        .map_err(|e| format!("Failed to provision dedicated wallet: {}", e))?;

    let json: ServerResponse<ProvisionDedicatedWalletResponse> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse provisioning response: {}", e))?;

    if json.success {
        json.data
            .ok_or_else(|| "Missing provisioning response data".to_string())
    } else {
        Err(json.error.unwrap_or_else(|| "Failed to provision dedicated wallet".to_string()))
    }
}

/// Mode 1: Sign a pending limit order candidate locally using user's password-unlocked keystore,
/// submit to the cluster, and track confirmation.
#[tauri::command]
pub async fn sign_and_submit_limit_order_locally_command(
    order: LimitOrder,
    candidate: PreparedSwapCandidate,
    password: String,
    cluster_safety_confirmed: bool,
    _server_url: Option<String>,
    rpc_url: Option<String>,
) -> Result<SwapSubmissionResult, String> {
    if order.execution_mode != LimitOrderMode::LocalSigning {
        return Err("This command is strictly for Mode 1 (Local Signing)".to_string());
    }

    let rpc_endpoint = rpc_url.unwrap_or_else(|| PUBLIC_SOLANA_RPC.to_string());
    let rpc = HttpSolanaRpc::new(rpc_endpoint.clone());
    let dir = get_wallet_dir();

    let fee_config = FeeConfig {
        version: 1,
        fee_wallet: CONFIGURED_PLATFORM_TREASURY,
        tier: FeeTier::Default,
    };

    // 1. Independent native validation before unlocking keypair!
    let on_chain_alts = match candidate.parsed_address_lookup_tables() {
        Ok(a) => a,
        Err(e) => {
            return Err(format!("Malformed address lookup tables: {}", e));
        }
    };

    validate_limit_order_candidate(&candidate, &order, &on_chain_alts, &fee_config)
        .map_err(|e| format!("Native limit order candidate validation failed: {}", e))?;

    // 2. Sign locally
    let (signed_tx_base64, signature_str) = match submission::sign_swap_candidate_locally(
        &candidate,
        &order.user_pubkey,
        &password,
        cluster_safety_confirmed,
        &dir,
        Some(FeeTier::Default),
        &rpc,
    )
    .await
    {
        Ok(res) => res,
        Err(fail_res) => return Ok(fail_res),
    };

    // 3. Submit transaction
    let submission_res = match rpc.send_transaction(&signed_tx_base64, false).await {
        Ok(sig) => sig,
        Err(submission::RpcSubmissionError::PreflightSimulationFailed { error_message, logs }) => {
            return Ok(SwapSubmissionResult {
                status: SwapExecutionStatus::Failed,
                signature: Some(signature_str),
                slot: None,
                confirmations: None,
                error: Some(format!("RPC Simulation Reverted / Failed: {}", error_message)),
                logs,
                explorer_url: None,
                blockhash_expired: false,
            });
        }
        Err(submission::RpcSubmissionError::AmbiguousSubmission { error_message }) => {
            return Ok(SwapSubmissionResult {
                status: SwapExecutionStatus::Unknown,
                signature: Some(signature_str.clone()),
                slot: None,
                confirmations: None,
                error: Some(format!("Ambiguous submission: {}", error_message)),
                logs: Vec::new(),
                explorer_url: Some(format!("https://solscan.io/tx/{}", signature_str)),
                blockhash_expired: false,
            });
        }
    };

    // 4. Track confirmation status
    let confirmed = submission::confirm_transaction_status_with_rebroadcast(
        &submission_res,
        candidate.last_valid_block_height,
        &rpc,
        45,
        1500,
        Some(&signed_tx_base64),
    )
    .await;

    Ok(confirmed)
}

/// Mode 2: Emergency Revocation of Server Signing Authority with Ed25519 signature.
#[tauri::command]
pub async fn revoke_mode2_authority_command(
    identifier: String,
    user_pubkey: String,
    password: Option<String>,
    reason: String,
    server_url: Option<String>,
) -> Result<serde_json::Value, String> {
    let signer = resolve_signer(&user_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/mode2/revoke";
    let envelope = sign_envelope(
        Mode2RevokeRequest { identifier, reason },
        &signer,
        endpoint,
        "revoke_authority",
        DEFAULT_NETWORK,
    )?;

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}", srv.trim_end_matches('/'), endpoint);

    let client = reqwest::Client::new();
    let res = client
        .post(&url)
        .json(&envelope)
        .send()
        .await
        .map_err(|e| format!("Revocation request failed: {}", e))?;

    let json: ServerResponse<serde_json::Value> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse revocation response: {}", e))?;

    if json.success {
        Ok(json.data.unwrap_or_default())
    } else {
        Err(json.error.unwrap_or_else(|| "Revocation failed".to_string()))
    }
}

/// Mode 2: Get Key Access Audit Log with signed query headers.
#[tauri::command]
pub async fn get_mode2_audit_log_command(
    wallet_pubkey: String,
    user_pubkey: String,
    password: Option<String>,
    server_url: Option<String>,
) -> Result<Vec<LimitOrderAuditEntry>, String> {
    let signer = resolve_signer(&user_pubkey, password.as_deref())?;
    let endpoint = "/api/v1/limit-orders/mode2/audit-log";
    let raw_query = format!("wallet_pubkey={}", wallet_pubkey);
    let headers = sign_query_headers(
        &signer,
        endpoint,
        "read_audit_log",
        DEFAULT_NETWORK,
        &raw_query,
    );

    let srv = server_url.unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let url = format!("{}{}?{}", srv.trim_end_matches('/'), endpoint, raw_query);

    let client = reqwest::Client::new();
    let res = client
        .get(&url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch audit log: {}", e))?;

    let json: ServerResponse<Vec<LimitOrderAuditEntry>> = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse audit log: {}", e))?;

    if json.success {
        Ok(json.data.unwrap_or_default())
    } else {
        Err(json.error.unwrap_or_else(|| "Failed to fetch audit log".to_string()))
    }
}
