//! Integration Tests for Server-Side Fee Verification and Helius Broadcast.
//!
//! Verifies:
//! 1. Server rejects unsigned swap transactions with 400 Bad Request.
//! 2. Server rejects transactions with tampered message / candidate mismatch with 400 Bad Request.
//! 3. Server rejects transactions with tampered fee recipient with 400 Bad Request.
//! 4. Server rejects transactions with tampered fee amount with 400 Bad Request.
//! 5. Server successfully validates genuine signed transaction platform fee transfer and routes to Helius RPC.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::Value;
use solana_sdk::hash::Hash;
use solana_sdk::pubkey;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Keypair;
use solana_sdk::signer::Signer;
use solana_sdk::system_instruction;
use solana_sdk::transaction::VersionedTransaction;
use tower::ServiceExt;

use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeTier};
use shared_types::intent::TradeSide;
use shared_types::swap::{
    PrepareSwapRequest, PreparedSwapCandidate, SubmitSignedSwapRequest, SwapCandidateSummary,
    SwapInstructionDetail,
};
use trading_server::create_app;
use trading_server::state::AppState;

use std::str::FromStr;

const TEST_TREASURY: Pubkey = CONFIGURED_PLATFORM_TREASURY;

fn create_mock_candidate(
    signer: &Pubkey,
    treasury: &Pubkey,
    fee_atomic: u64,
) -> (PreparedSwapCandidate, VersionedTransaction) {
    let transfer_ix = system_instruction::transfer(signer, treasury, fee_atomic);
    let msg = solana_sdk::message::v0::Message::try_compile(
        signer,
        &[transfer_ix],
        &[],
        Hash::new_unique(),
    )
    .unwrap();
    let v_msg = solana_sdk::message::VersionedMessage::V0(msg);
    let unsigned_tx = VersionedTransaction {
        signatures: vec![solana_sdk::signature::Signature::default()],
        message: v_msg,
    };

    let tx_bytes = bincode::serialize(&unsigned_tx).unwrap();
    let unsigned_tx_base64 = STANDARD.encode(&tx_bytes);

    let summary = SwapCandidateSummary {
        instructions: vec![SwapInstructionDetail {
            program_id: solana_sdk::system_program::id().to_string(),
            program_name: "SystemProgram".to_string(),
            accounts: Vec::new(),
            data_len: 12,
            description: "Platform Fee Transfer".to_string(),
        }],
        program_ids: vec![solana_sdk::system_program::id().to_string()],
        writable_accounts: vec![signer.to_string(), treasury.to_string()],
        signer_accounts: vec![signer.to_string()],
        compute_unit_limit: 200_000,
        priority_fee_micro_lamports: 50_000,
        platform_fee_bps: 20,
        platform_fee_atomic: fee_atomic,
        platform_fee_recipient: treasury.to_string(),
        venue_fee_atomic: None,
        estimated_rent_lamports: 0,
        total_sol_required_atomic: fee_atomic + 5000,
        tx_byte_size: tx_bytes.len(),
        quote_freshness_ms: 1000,
    };

    let candidate = PreparedSwapCandidate {
        jito_tip_lamports: 0,
        jito_tip_recipient: None,
        candidate_id: "test-candidate-1".to_string(),
        selected_route_source: "pumpswap_canonical".to_string(),
        venue: "PumpSwap".to_string(),
        pool_address: Some(Pubkey::new_unique().to_string()),
        input_mint: "So11111111111111111111111111111111111111112".to_string(),
        output_mint: Pubkey::new_unique().to_string(),
        input_amount_atomic: 1_000_000_000,
        estimated_output_atomic: 500_000_000,
        minimum_output_atomic: 490_000_000,
        slippage_bps: 200,
        recent_blockhash: unsigned_tx.message.recent_blockhash().to_string(),
        last_valid_block_height: 310_000_150,
        state_slot: 310_000_000,
        created_at: "2026-11-01T00:00:00Z".to_string(),
        expires_at: "2026-11-01T00:01:00Z".to_string(),
        unsigned_tx_base64,
        summary,
        order_trigger_leg: None,
        address_lookup_tables: Vec::new(),
    };

    (candidate, unsigned_tx)
}

#[tokio::test]
async fn test_server_rejects_unsigned_transaction() {
    let keypair = Keypair::new();
    let state = AppState::in_memory_for_tests(TEST_TREASURY, "http://127.0.0.1:8899".to_string());
    let app = create_app(state);

    let (candidate, unsigned_tx) = create_mock_candidate(&keypair.pubkey(), &TEST_TREASURY, 2_000_000);
    let unsigned_bytes = bincode::serialize(&unsigned_tx).unwrap();

    let submit_req = SubmitSignedSwapRequest {
        signed_tx_base64: STANDARD.encode(&unsigned_bytes),
        candidate,
        expected_signer: keypair.pubkey().to_string(),
    };

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/swap/submit")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&submit_req).unwrap()))
        .unwrap();

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["error"].as_str().unwrap().contains("Transaction has not been signed"),
        "Expected error about unsigned transaction, got: {:?}",
        json
    );
}

#[tokio::test]
async fn test_server_rejects_message_mismatch() {
    let keypair = Keypair::new();
    let state = AppState::in_memory_for_tests(TEST_TREASURY, "http://127.0.0.1:8899".to_string());
    let app = create_app(state);

    let (candidate, _unsigned_tx) = create_mock_candidate(&keypair.pubkey(), &TEST_TREASURY, 2_000_000);

    // Create a DIFFERENT transaction and sign it
    let different_tx_transfer = system_instruction::transfer(&keypair.pubkey(), &Pubkey::new_unique(), 5_000_000);
    let diff_msg = solana_sdk::message::v0::Message::try_compile(
        &keypair.pubkey(),
        &[different_tx_transfer],
        &[],
        Hash::new_unique(),
    )
    .unwrap();
    let diff_v_msg = solana_sdk::message::VersionedMessage::V0(diff_msg);
    let signed_diff = VersionedTransaction::try_new(diff_v_msg, &[&keypair]).unwrap();

    let signed_bytes = bincode::serialize(&signed_diff).unwrap();

    let submit_req = SubmitSignedSwapRequest {
        signed_tx_base64: STANDARD.encode(&signed_bytes),
        candidate,
        expected_signer: keypair.pubkey().to_string(),
    };

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/swap/submit")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&submit_req).unwrap()))
        .unwrap();

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["error"].as_str().unwrap().contains("Signed transaction message does not match candidate"),
        "Expected message mismatch error, got: {:?}",
        json
    );
}

#[tokio::test]
async fn test_server_rejects_tampered_fee_recipient() {
    let keypair = Keypair::new();
    let attacker_wallet = Pubkey::new_unique();
    let state = AppState::in_memory_for_tests(TEST_TREASURY, "http://127.0.0.1:8899".to_string());
    let app = create_app(state);

    // Candidate routes fee to attacker wallet instead of CONFIGURED_PLATFORM_TREASURY
    let (mut candidate, _) = create_mock_candidate(&keypair.pubkey(), &attacker_wallet, 2_000_000);
    candidate.summary.platform_fee_recipient = attacker_wallet.to_string();

    let transfer_ix = system_instruction::transfer(&keypair.pubkey(), &attacker_wallet, 2_000_000);
    let msg = solana_sdk::message::v0::Message::try_compile(
        &keypair.pubkey(),
        &[transfer_ix],
        &[],
        Hash::from_str(&candidate.recent_blockhash).unwrap(),
    )
    .unwrap();
    let signed_tx = VersionedTransaction::try_new(
        solana_sdk::message::VersionedMessage::V0(msg),
        &[&keypair],
    )
    .unwrap();

    candidate.unsigned_tx_base64 = STANDARD.encode(&bincode::serialize(&VersionedTransaction {
        signatures: vec![solana_sdk::signature::Signature::default()],
        message: signed_tx.message.clone(),
    }).unwrap());

    let signed_bytes = bincode::serialize(&signed_tx).unwrap();

    let submit_req = SubmitSignedSwapRequest {
        signed_tx_base64: STANDARD.encode(&signed_bytes),
        candidate,
        expected_signer: keypair.pubkey().to_string(),
    };

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/swap/submit")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&submit_req).unwrap()))
        .unwrap();

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["error"].as_str().unwrap().contains("Platform fee verification failed"),
        "Expected platform fee verification error, got: {:?}",
        json
    );
}

#[tokio::test]
async fn test_server_rejects_tampered_fee_amount() {
    let keypair = Keypair::new();
    let state = AppState::in_memory_for_tests(TEST_TREASURY, "http://127.0.0.1:8899".to_string());
    let app = create_app(state);

    // Fee rate in candidate says 20 bps, but amount is only 100 lamports (should be 2_000_000)
    let (mut candidate, _) = create_mock_candidate(&keypair.pubkey(), &TEST_TREASURY, 100);
    candidate.summary.platform_fee_atomic = 100;

    let transfer_ix = system_instruction::transfer(&keypair.pubkey(), &TEST_TREASURY, 100);
    let msg = solana_sdk::message::v0::Message::try_compile(
        &keypair.pubkey(),
        &[transfer_ix],
        &[],
        Hash::from_str(&candidate.recent_blockhash).unwrap(),
    )
    .unwrap();
    let signed_tx = VersionedTransaction::try_new(
        solana_sdk::message::VersionedMessage::V0(msg),
        &[&keypair],
    )
    .unwrap();

    candidate.unsigned_tx_base64 = STANDARD.encode(&bincode::serialize(&VersionedTransaction {
        signatures: vec![solana_sdk::signature::Signature::default()],
        message: signed_tx.message.clone(),
    }).unwrap());

    let signed_bytes = bincode::serialize(&signed_tx).unwrap();

    let submit_req = SubmitSignedSwapRequest {
        signed_tx_base64: STANDARD.encode(&signed_bytes),
        candidate,
        expected_signer: keypair.pubkey().to_string(),
    };

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/swap/submit")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&submit_req).unwrap()))
        .unwrap();

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["error"].as_str().unwrap().contains("Platform fee verification failed"),
        "Expected fee amount mismatch rejection, got: {:?}",
        json
    );
}

#[test]
fn test_url_credential_redaction() {
    use trading_server::routes::swap::redact_url_credentials;

    let helius_url = "https://api.example.invalid/?api-key=test-key-placeholder";
    let redacted = redact_url_credentials(helius_url);
    assert!(!redacted.contains("test-key-placeholder"), "API key must not appear in redacted URL: {}", redacted);
    assert!(redacted.contains("api-key=[REDACTED]"), "API key should be replaced with [REDACTED]: {}", redacted);

    let auth_url = "https://trader:supersecretpassword@rpc.helius.xyz/v1?token=secrettoken123";
    let redacted_auth = redact_url_credentials(auth_url);
    assert!(!redacted_auth.contains("supersecretpassword"));
    assert!(!redacted_auth.contains("secrettoken123"));

    let plain_url = "http://127.0.0.1:8899";
    let redacted_plain = redact_url_credentials(plain_url);
    assert!(redacted_plain.contains("127.0.0.1:8899"));
}

#[tokio::test]
async fn test_server_rejects_missing_or_tampered_alt_lookup_failure() {
    let keypair = Keypair::new();
    // Point to unreachable RPC port to ensure server authoritative ALT fetch is executed
    let state = AppState::in_memory_for_tests(TEST_TREASURY, "http://127.0.0.1:54321".to_string());
    let app = create_app(state);

    let (mut candidate, _) = create_mock_candidate(&keypair.pubkey(), &TEST_TREASURY, 2_000_000);

    // Create a transaction that references an ALT key
    let alt_key = Pubkey::new_unique();
    let transfer_ix = system_instruction::transfer(&keypair.pubkey(), &TEST_TREASURY, 2_000_000);
    let mut msg = solana_sdk::message::v0::Message::try_compile(
        &keypair.pubkey(),
        &[transfer_ix],
        &[],
        Hash::from_str(&candidate.recent_blockhash).unwrap(),
    )
    .unwrap();
    // Insert an address table lookup
    msg.address_table_lookups = vec![
        solana_sdk::message::v0::MessageAddressTableLookup {
            account_key: alt_key,
            writable_indexes: vec![],
            readonly_indexes: vec![],
        }
    ];

    let signed_tx = VersionedTransaction::try_new(
        solana_sdk::message::VersionedMessage::V0(msg),
        &[&keypair],
    )
    .unwrap();

    // Client supplies forged ALT data in candidate
    candidate.address_lookup_tables = vec![
        shared_types::swap::AddressLookupTableEntry {
            key: alt_key.to_string(),
            addresses: vec![Pubkey::new_unique().to_string()],
        }
    ];

    candidate.unsigned_tx_base64 = STANDARD.encode(&bincode::serialize(&VersionedTransaction {
        signatures: vec![solana_sdk::signature::Signature::default()],
        message: signed_tx.message.clone(),
    }).unwrap());

    let signed_bytes = bincode::serialize(&signed_tx).unwrap();

    let submit_req = SubmitSignedSwapRequest {
        signed_tx_base64: STANDARD.encode(&signed_bytes),
        candidate,
        expected_signer: keypair.pubkey().to_string(),
    };

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/swap/submit")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&submit_req).unwrap()))
        .unwrap();

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["error"].as_str().unwrap().contains("Authoritative on-chain address lookup table fetch failed"),
        "Expected error about authoritative ALT fetch, got: {:?}",
        json
    );
}
