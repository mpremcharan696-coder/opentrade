use super::launchlab_rpc::fetch_launchlab_creator_fee_vault_from_rpc;
use crate::solana_rpc::redact_url_credentials;
use crate::state::AppState;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use base64::Engine;
use serde_json::json;
use shared_types::swap::{SubmitSignedSwapRequest, SwapExecutionStatus, SwapSubmissionResult};
use solana_sdk::message::VersionedMessage;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::transaction::VersionedTransaction;
async fn broadcast_to_jito(signed_tx_base64: &str) -> Result<String, (bool, String, Vec<String>)> {
    crate::jito::send_bundle(signed_tx_base64)
        .await
        .map_err(|(preflight, error)| (preflight, error, Vec::new()))
}

/// Handler for `POST /api/v1/swap/submit`.
///
/// Validates:
/// 1. Signed transaction decodes and deserializes into a valid VersionedTransaction.
/// 2. Transaction has valid non-default signatures.
/// 3. Signer matches expected signer.
/// 4. Platform fee transfer to state.fee_config.fee_wallet is present and matches the candidate's required platform fee.
/// 5. Signed transaction message matches the validated candidate's message.
/// 6. Authoritative Address Lookup Tables are independently fetched from RPC and validated against candidate state.
///
/// Submits the validated signed transaction as a one-transaction Jito bundle.
pub async fn submit_signed_swap_handler(
    State(state): State<AppState>,
    Json(req): Json<SubmitSignedSwapRequest>,
) -> Result<Json<SwapSubmissionResult>, (StatusCode, Json<serde_json::Value>)> {
    // 1. Parse expected signer
    let expected_signer = req.expected_signer.parse::<Pubkey>().map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid expected_signer: {}", e) })),
        )
    })?;

    // 2. Decode and deserialize signed transaction
    let tx_bytes = base64::engine::general_purpose::STANDARD
        .decode(&req.signed_tx_base64)
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Invalid base64 signed transaction: {}", e) })),
            )
        })?;

    let signed_tx: VersionedTransaction = bincode::deserialize(&tx_bytes).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Failed to deserialize signed transaction: {}", e) })),
        )
    })?;

    // 3. Verify signatures are present and non-default
    if signed_tx.signatures.is_empty()
        || signed_tx
            .signatures
            .iter()
            .all(|s| *s == solana_sdk::signature::Signature::default())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Transaction has not been signed. Valid signature required." })),
        ));
    }

    let signature_str = bs58::encode(&signed_tx.signatures[0]).into_string();

    // 4. Verify fee payer matches expected signer
    let fee_payer = signed_tx.message.static_account_keys().first().copied();
    if fee_payer != Some(expected_signer) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "Fee payer mismatch: expected {}, got {:?}",
                    expected_signer, fee_payer
                )
            })),
        ));
    }

    // 5. Verify message consistency with candidate (no tampered instructions)
    let unsigned_bytes = base64::engine::general_purpose::STANDARD
        .decode(&req.candidate.unsigned_tx_base64)
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Invalid candidate unsigned_tx_base64: {}", e) })),
            )
        })?;

    let unsigned_tx: VersionedTransaction = bincode::deserialize(&unsigned_bytes).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Failed to deserialize candidate transaction: {}", e) })),
        )
    })?;

    if signed_tx.message.serialize() != unsigned_tx.message.serialize() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Security violation: Signed transaction message does not match candidate transaction message."
            })),
        ));
    }

    // 6. Fetch authoritative on-chain Address Lookup Tables (ALTs) directly from server RPC
    // and strictly verify candidate's ALT contents against authoritative on-chain state.
    // Never trust client-supplied ALT contents during server submission.
    let table_keys: Vec<Pubkey> = match &signed_tx.message {
        VersionedMessage::V0(v0) => v0
            .address_table_lookups
            .iter()
            .map(|l| l.account_key)
            .collect(),
        _ => Vec::new(),
    };

    let on_chain_alts = if !table_keys.is_empty() {
        let tables = transaction_validation::validator::fetch_and_validate_address_lookup_tables(
            &state.inner.rpc_url,
            &table_keys,
        )
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("Authoritative on-chain address lookup table fetch failed: {}", e)
                })),
            )
        })?;

        let candidate_alts = req.candidate.parsed_address_lookup_tables().map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(
                    json!({ "error": format!("Malformed candidate address lookup tables: {}", e) }),
                ),
            )
        })?;

        if candidate_alts.len() != tables.len() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Security violation: Candidate provided {} lookup tables, but on-chain state contains {}",
                        candidate_alts.len(),
                        tables.len()
                    )
                })),
            ));
        }

        for on_chain_table in &tables {
            let cand_table = candidate_alts
                .iter()
                .find(|c| c.key == on_chain_table.key)
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": format!(
                                "Security violation: Table {} from transaction lookups is missing from candidate ALT list",
                                on_chain_table.key
                            )
                        })),
                    )
                })?;

            if cand_table.addresses != on_chain_table.addresses {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": format!(
                            "Security violation: Candidate ALT addresses for table {} do not match authoritative on-chain state",
                            on_chain_table.key
                        )
                    })),
                ));
            }
        }

        tables
    } else {
        Vec::new()
    };

    // 7. Validate platform fee transfer using native validator and authoritative ALTs
    let expected_creator_vault = if req.candidate.selected_route_source == "launchlab"
        || req.candidate.selected_route_source == "raydium_launchlab"
    {
        let vault = fetch_launchlab_creator_fee_vault_from_rpc(
            &state.inner.rpc_url,
            &req.candidate,
        )
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("Authoritative LaunchLab pool verification failed: {}", e)
                })),
            )
        })?;
        Some(vault)
    } else {
        None
    };

    if let Err(e) =
        transaction_validation::validator::validate_swap_candidate_with_alts_and_creator_vault(
            &req.candidate,
            &expected_signer,
            &state.inner.fee_config,
            &on_chain_alts,
            expected_creator_vault,
        )
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Platform fee verification failed: {}", e) })),
        ));
    }

    let trusted_tip = crate::jito::is_tip_account(req.candidate.jito_tip_recipient.as_deref().unwrap_or_default()).await.map_err(|e| (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error":format!("Jito tip validation unavailable: {e}")})),
    ))?;
    if req.candidate.jito_tip_lamports < 1_000 || !trusted_tip {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"Candidate Jito tip does not match current Jito tip-account policy"}))));
    }

    // 8. Submit through configured Helius RPC with redacted credentials in logs
    let redacted_rpc = redact_url_credentials(&state.inner.rpc_url);
    tracing::info!(
        "Submitting validated signed transaction {} for {} to Jito; configured RPC ({}) is used for state validation",
        signature_str,
        expected_signer,
        redacted_rpc
    );

    let explorer_url = format!("https://solscan.io/tx/{}", signature_str);

    match broadcast_to_jito(&req.signed_tx_base64).await {
        Ok(bundle_id) => {
            tracing::info!(
                "Jito accepted bundle {} for transaction {}",
                bundle_id,
                signature_str
            );
            Ok(Json(SwapSubmissionResult {
                status: SwapExecutionStatus::Submitted,
                signature: Some(signature_str.clone()),
                slot: None,
                confirmations: None,
                error: None,
                logs: vec![format!(
                    "Jito bundle accepted: {bundle_id}; awaiting on-chain confirmation"
                )],
                explorer_url: Some(explorer_url),
                blockhash_expired: false,
            }))
        }
        Err((is_sim_failure, msg, logs)) => {
            if is_sim_failure {
                tracing::warn!(
                    "Jito rejected transaction bundle {}: {}",
                    signature_str,
                    msg
                );
                Ok(Json(SwapSubmissionResult {
                    status: SwapExecutionStatus::Failed,
                    signature: Some(signature_str.clone()),
                    slot: None,
                    confirmations: None,
                    error: Some(format!("Jito bundle submission rejected: {}", msg)),
                    logs,
                    explorer_url: Some(explorer_url),
                    blockhash_expired: false,
                }))
            } else {
                tracing::error!(
                    "Jito submission status ambiguous for {}: {}",
                    signature_str,
                    msg
                );
                Ok(Json(SwapSubmissionResult {
                    status: SwapExecutionStatus::Unknown,
                    signature: Some(signature_str.clone()),
                    slot: None,
                    confirmations: None,
                    error: Some(format!(
                        "Ambiguous Jito submission error: {}. Transaction status is Unknown. Check transaction signature on Solscan: {}",
                        msg, signature_str
                    )),
                    logs,
                    explorer_url: Some(explorer_url),
                    blockhash_expired: false,
                }))
            }
        }
    }
}
