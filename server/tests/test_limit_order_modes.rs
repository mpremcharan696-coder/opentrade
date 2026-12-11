//! Integration Tests for Limit Order Execution Modes (Mode 1 & Mode 2).
//!
//! Tests:
//! 1. Mode 1 (Local Signing):
//!    - User key never leaves device;
//!    - Client offline pauses trigger dispatch;
//!    - Reconnect revalidates fresh triggers;
//!    - Native validation verifies candidate before local signing;
//!    - Deterministic cancellation handling.
//! 2. Mode 2 (Server-Authorized Signing):
//!    - Requires dedicated limited-balance trading wallet (rejects primary wallet);
//!    - Binds every signature request to active order & consent;
//!    - Rejects arbitrary transactions and unauthorized programs;
//!    - Emergency revocation immediately disables signing;
//!    - Rate limiting per wallet;
//!    - Immutable audit trail.
//! 3. Stop-Loss Trigger Decoupling:
//!    - Trigger price met, but proceeds below floor -> MetFloorBreached (retryable, no execution).
//! 4. Platform fee:
//!    - Exactly 20 bps to CONFIGURED_PLATFORM_TREASURY.
//! 5. Cryptographic Authentication & Replay Prevention:
//!    - Ed25519 signatures over canonical message binding endpoint, action, nonce, timestamp, payload hash;
//!    - Replay rejection via persisted nonces;
//!    - Payload tampering rejection;
//!    - Timestamp drift rejection.
//! 6. Mode 2 KMS Envelope Encryption & Memory Zeroization:
//!    - KEK encrypts DEK; DEK encrypts secret seed with AAD;
//!    - Ephemeral zeroized keypair in memory.
//! 7. Single-Writer Transactional SQLite Persistence:
//!    - Monotonic per-user sequence numbering;
//!    - State preserved across server restarts;
//!    - Startup recovery of expired worker leases.
//! 8. Keeper Concurrency & Atomic CAS Claiming:
//!    - Pool grouping;
//!    - CAS claiming ensures single worker execution.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_types::auth::{AuthEnvelope, canonical_auth_message, compute_payload_digest};
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeConfig, FeeTier};
use shared_types::intent::TradeSide;
use shared_types::limit_order::{
    CreateLimitOrderRequest, ExecutionProvider, LimitOrder, LimitOrderAuditAction, LimitOrderMode,
    LimitOrderStatus, LimitOrderType, OrderSignatureRequest, ServerAuthorizedConsent,
};
use shared_types::swap::{PreparedSwapCandidate, SwapCandidateSummary};
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::hash::Hash;
use solana_sdk::message::VersionedMessage;
use solana_sdk::message::v0::Message;
use solana_sdk::pubkey;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signature};
use solana_sdk::signer::Signer;
use solana_sdk::system_instruction;
use solana_sdk::transaction::VersionedTransaction;
use std::sync::Arc;

use protocol_pumpswap::instructions::build_pumpswap_buy_instructions;
use protocol_pumpswap::pool::PumpSwapPoolState;
use trading_server::auth::{AuthError, verify_auth_envelope};
use trading_server::limit_orders::{
    KeeperConfig, KeyVaultProvider, LimitOrderKeeper, Mode1Service, OrderBook,
    db::LimitOrderDb,
    vault::{LocalKmsKeyVaultProvider, Mode2VaultSigner, VaultError},
};
use transaction_validation::limit_order::{TriggerEvaluationResult, evaluate_limit_order_trigger};

const PUMP_AMM_PROGRAM: Pubkey = pubkey!("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA");

fn dummy_fee_config() -> FeeConfig {
    FeeConfig {
        version: 1,
        fee_wallet: CONFIGURED_PLATFORM_TREASURY,
        tier: FeeTier::Default,
    }
}

fn build_test_candidate(
    signer: &Pubkey,
    pool_str: &str,
    in_mint_str: &str,
    out_mint_str: &str,
    in_amount: u64,
    min_out: u64,
    fee_atomic: u64,
) -> PreparedSwapCandidate {
    let treasury = CONFIGURED_PLATFORM_TREASURY;
    let blockhash = Hash::new_unique();
    let pool_pk = pool_str.parse::<Pubkey>().unwrap();
    let out_mint = out_mint_str.parse::<Pubkey>().unwrap();

    let pool = PumpSwapPoolState {
        pool_address: pool_pk,
        base_mint: out_mint,
        quote_mint: pubkey!("So11111111111111111111111111111111111111112"),
        base_account: Keypair::new().pubkey(),
        quote_account: Keypair::new().pubkey(),
        coin_creator: Keypair::new().pubkey(),
        is_mayhem_mode: false,
        is_cashback_coin: false,
        virtual_quote_reserves: 30_000_000_000,
        creator_fee_bps: 0,
    };

    let mut instructions = Vec::new();
    instructions.push(ComputeBudgetInstruction::set_compute_unit_limit(200_000));
    instructions.push(ComputeBudgetInstruction::set_compute_unit_price(50_000));
    instructions.push(system_instruction::transfer(signer, &treasury, fee_atomic));
    instructions.extend(build_pumpswap_buy_instructions(
        &pool,
        signer,
        min_out,
        in_amount,
        &spl_token::id(),
        &spl_token::id(),
    ));

    let msg = Message::try_compile(signer, &instructions, &[], blockhash).unwrap();
    let writable_accounts: Vec<String> = msg
        .account_keys
        .iter()
        .enumerate()
        .filter(|(idx, _)| msg.is_maybe_writable(*idx, None))
        .map(|(_, k)| k.to_string())
        .collect();

    let tx = VersionedTransaction {
        signatures: vec![solana_sdk::signature::Signature::default()],
        message: VersionedMessage::V0(msg),
    };

    let bytes = bincode::serialize(&tx).unwrap();
    let b64 = STANDARD.encode(&bytes);

    let summary = SwapCandidateSummary {
        instructions: Vec::new(),
        program_ids: vec![
            solana_sdk::compute_budget::id().to_string(),
            solana_sdk::system_program::ID.to_string(),
            spl_token::id().to_string(),
            spl_associated_token_account::id().to_string(),
            protocol_pumpswap::addresses::PUMP_AMM_PROGRAM.to_string(),
        ],
        writable_accounts,
        signer_accounts: vec![signer.to_string()],
        compute_unit_limit: 200_000,
        priority_fee_micro_lamports: 50_000,
        platform_fee_bps: 20,
        platform_fee_atomic: fee_atomic,
        platform_fee_recipient: treasury.to_string(),
        venue_fee_atomic: Some(25_000_000),
        estimated_rent_lamports: 2_039_280,
        total_sol_required_atomic: in_amount + fee_atomic + 2_039_280,
        tx_byte_size: bytes.len(),
        quote_freshness_ms: 100,
    };

    PreparedSwapCandidate {
        candidate_id: "candidate_test_pumpswap_1".to_string(),
        selected_route_source: "pumpswap".to_string(),
        venue: "PumpSwap AMM".to_string(),
        pool_address: Some(pool_str.to_string()),
        input_mint: in_mint_str.to_string(),
        output_mint: out_mint_str.to_string(),
        input_amount_atomic: in_amount,
        estimated_output_atomic: min_out + 10_000,
        minimum_output_atomic: min_out,
        slippage_bps: 100,
        recent_blockhash: blockhash.to_string(),
        last_valid_block_height: 5000,
        state_slot: 1234,
        created_at: "2026-11-06T12:00:00Z".to_string(),
        expires_at: "2026-11-06T12:02:00Z".to_string(),
        unsigned_tx_base64: b64,
        summary,
        order_trigger_leg: None,
        address_lookup_tables: Vec::new(),
        jito_tip_lamports: 0,
        jito_tip_recipient: None,
    }
}

fn sign_envelope<T: serde::Serialize>(
    payload: T,
    signer: &Keypair,
    network: &str,
    endpoint: &str,
    action: &str,
    nonce: &str,
    timestamp_ms: u64,
) -> AuthEnvelope<T> {
    let digest = compute_payload_digest(&payload).unwrap();
    let msg = canonical_auth_message(
        network,
        endpoint,
        action,
        &signer.pubkey().to_string(),
        nonce,
        timestamp_ms,
        &digest,
    );
    let sig = signer.sign_message(msg.as_bytes());
    AuthEnvelope::new(
        payload,
        signer.pubkey().to_string(),
        nonce,
        timestamp_ms,
        network,
        endpoint,
        action,
        sig.to_string(),
    )
}

#[tokio::test]
async fn test_mode1_offline_pauses_and_reconnect_revalidates() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db));
    let svc = Mode1Service::new(ob.clone());
    let user = Keypair::new().pubkey();

    let pool_pk = Keypair::new().pubkey();
    let base_mint = Keypair::new().pubkey();
    let quote_mint = pubkey!("So11111111111111111111111111111111111111112");

    let order = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user.to_string(),
            authorized_signer_pubkey: None,
            execution_mode: LimitOrderMode::LocalSigning,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::LimitBuy,
            pool_address: pool_pk.to_string(),
            base_mint: base_mint.to_string(),
            quote_mint: quote_mint.to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 50_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 100,
            expiry_seconds: 3600,
            consent: None,
        })
        .unwrap();

    let candidate = build_test_candidate(
        &user,
        &order.pool_address,
        &order.quote_mint,
        &order.base_mint,
        order.input_amount_atomic,
        order.minimum_output_atomic,
        2_000_000,
    );

    let sig_req = OrderSignatureRequest {
        order_id: order.order_id,
        execution_mode: LimitOrderMode::LocalSigning,
        candidate,
        trigger_reason: "Price triggered".to_string(),
        quote_freshness_slot: 100,
        candidate_expires_at: 2000,
    };

    // Client is offline -> trigger notification MUST fail and order stays Open
    let offline_res = svc.notify_order_ready(&order, sig_req.clone());
    assert!(offline_res.is_err());
    assert_eq!(
        ob.get_order(order.order_id).unwrap().status,
        LimitOrderStatus::Open
    );

    // Client sends heartbeat -> online!
    svc.record_heartbeat(&user.to_string());
    assert!(svc.is_client_online(&user.to_string()));

    // Now notification succeeds -> transitions to AwaitingLocalSignature
    let online_res = svc.notify_order_ready(&order, sig_req);
    assert!(online_res.is_ok());
    assert_eq!(
        ob.get_order(order.order_id).unwrap().status,
        LimitOrderStatus::AwaitingLocalSignature
    );

    // Client disconnects and reconnects -> handle_client_reconnect resets order to Open for fresh quote
    let resumed = svc.handle_client_reconnect(&user.to_string());
    assert_eq!(resumed.len(), 1);
    assert_eq!(
        ob.get_order(order.order_id).unwrap().status,
        LimitOrderStatus::Open
    );
}

#[tokio::test]
async fn test_mode1_deterministic_cancel_race() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db));
    let user = Keypair::new().pubkey();

    let pool_pk = Keypair::new().pubkey();
    let base_mint = Keypair::new().pubkey();
    let quote_mint = pubkey!("So11111111111111111111111111111111111111112");

    let order = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user.to_string(),
            authorized_signer_pubkey: None,
            execution_mode: LimitOrderMode::LocalSigning,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::LimitBuy,
            pool_address: pool_pk.to_string(),
            base_mint: base_mint.to_string(),
            quote_mint: quote_mint.to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 50_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 100,
            expiry_seconds: 3600,
            consent: None,
        })
        .unwrap();

    // User cancels while Open
    let cancelled = ob.cancel_order(order.order_id, &user.to_string()).unwrap();
    assert_eq!(cancelled.status, LimitOrderStatus::Cancelled);

    // Subsequent cancel returns error
    let double_cancel = ob.cancel_order(order.order_id, &user.to_string());
    assert!(double_cancel.is_err());

    // Transitioning a cancelled order to Submitted must be rejected
    let transition_res = ob.transition_status(
        order.order_id,
        &[
            LimitOrderStatus::Open,
            LimitOrderStatus::AwaitingLocalSignature,
        ],
        LimitOrderStatus::Submitted,
        Some("sig_123".to_string()),
        None,
    );
    assert!(transition_res.is_err());
}

#[tokio::test]
async fn test_mode2_requires_dedicated_wallet_and_rejects_primary_wallet() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db));
    let user = Keypair::new().pubkey();

    // Attempting to use the user's primary wallet as the authorized signer MUST be rejected!
    let res = ob.create_order(CreateLimitOrderRequest {
        user_pubkey: user.to_string(),
        authorized_signer_pubkey: Some(user.to_string()), // Primary wallet!
        execution_mode: LimitOrderMode::ServerAuthorized,
        execution_provider: ExecutionProvider::PumpSwap,
        order_type: LimitOrderType::LimitBuy,
        pool_address: PUMP_AMM_PROGRAM.to_string(),
        base_mint: "Token11111111111111111111111111111111111111".to_string(),
        quote_mint: "So11111111111111111111111111111111111111112".to_string(),
        input_amount_atomic: 1_000_000_000,
        target_price_fp: Some(10_000_000),
        minimum_output_atomic: 50_000_000,
        tp_trigger_price_fp: None,
        tp_min_output_atomic: None,
        sl_trigger_price_fp: None,
        sl_execution_floor_atomic: None,
        slippage_bps: 100,
        expiry_seconds: 3600,
        consent: Some(ServerAuthorizedConsent {
            user_pubkey: user.to_string(),
            dedicated_wallet_pubkey: user.to_string(),
            allowed_order_id: 1,
            max_input_spend_atomic: 1_000_000_000,
            min_output_atomic: 50_000_000,
            allowed_pool: PUMP_AMM_PROGRAM.to_string(),
            allowed_program: PUMP_AMM_PROGRAM.to_string(),
            allowed_provider: ExecutionProvider::PumpSwap,
            side: TradeSide::Buy,
            expiry_timestamp: 5000,
            consent_token: "token".to_string(),
            revoked: false,
            created_at: 1000,
        }),
    });

    assert!(res.is_err());
    assert!(
        res.unwrap_err()
            .contains("Primary user wallet cannot be used as server signer")
    );
}

#[tokio::test]
async fn test_oco_mutual_exclusion_and_order_book_fill() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db));
    let user_pk = Keypair::new().pubkey();
    let pool_pk = Keypair::new().pubkey();
    let base_mint = Keypair::new().pubkey();

    let order = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk.to_string(),
            authorized_signer_pubkey: None,
            execution_mode: LimitOrderMode::LocalSigning,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::OcoExit,
            pool_address: pool_pk.to_string(),
            base_mint: base_mint.to_string(),
            quote_mint: "So11111111111111111111111111111111111111112".to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: None,
            minimum_output_atomic: 20_000_000,
            tp_trigger_price_fp: Some(60_000_000),
            tp_min_output_atomic: Some(60_000_000),
            sl_trigger_price_fp: Some(20_000_000),
            sl_execution_floor_atomic: Some(15_000_000),
            slippage_bps: 100,
            expiry_seconds: 3600,
            consent: None,
        })
        .unwrap();

    // 1. Take-profit condition triggers: market price rises
    let base_res = 100_000_000_000;
    let vault_quote_tp = 7_000_000_000;
    let eval_tp = evaluate_limit_order_trigger(&order, base_res, vault_quote_tp, 0, 25);
    match eval_tp {
        TriggerEvaluationResult::Met {
            executable_output_atomic,
            ..
        } => {
            assert!(executable_output_atomic >= 60_000_000);
        }
        _ => panic!("Expected TP trigger to be Met"),
    }

    // 2. TP executes and confirms on-chain
    let submitted = ob
        .transition_status(
            order.order_id,
            &[LimitOrderStatus::Open],
            LimitOrderStatus::Submitted,
            Some("sig_tp_fill".to_string()),
            None,
        )
        .unwrap();
    assert_eq!(submitted.status, LimitOrderStatus::Submitted);

    let confirmed = ob
        .transition_status(
            order.order_id,
            &[LimitOrderStatus::Submitted],
            LimitOrderStatus::Confirmed,
            Some("sig_tp_fill".to_string()),
            None,
        )
        .unwrap();
    assert_eq!(confirmed.status, LimitOrderStatus::Confirmed);
    assert!(confirmed.status.is_terminal());

    // 3. Alternate SL exit CANNOT execute because order is Confirmed
    let attempt_sl_after_tp = ob.transition_status(
        order.order_id,
        &[LimitOrderStatus::Open, LimitOrderStatus::TriggerDetected],
        LimitOrderStatus::Submitted,
        Some("sig_sl_duplicate".to_string()),
        None,
    );
    assert!(
        attempt_sl_after_tp.is_err(),
        "Duplicate exit on OCO order must be rejected!"
    );
}

#[test]
fn test_platform_fee_20bps_verified() {
    let fee_cfg = FeeConfig {
        version: 1,
        fee_wallet: CONFIGURED_PLATFORM_TREASURY,
        tier: FeeTier::Default,
    };
    assert_eq!(fee_cfg.tier.rate_bps(), 20);

    // 1 SOL = 1_000_000_000 lamports; 20 bps = 2_000_000 lamports (0.002 SOL)
    let fee = shared_types::fee::compute_fee(1_000_000_000, fee_cfg.tier.rate_bps()).unwrap();
    assert_eq!(fee, 2_000_000);
}

#[tokio::test]
async fn test_auth_envelope_verification_and_replay_rejection() {
    let db = LimitOrderDb::in_memory().unwrap();
    let signer = Keypair::new();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    let payload = serde_json::json!({ "order_id": 42 });
    let envelope = sign_envelope(
        payload.clone(),
        &signer,
        "mainnet-beta",
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "nonce_test_123",
        now_ms,
    );

    // 1. First verification must succeed
    let verify_res = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "mainnet-beta",
        &db,
    );
    assert!(
        verify_res.is_ok(),
        "Verification failed: {:?}",
        verify_res.err()
    );

    // 2. Replay with identical nonce must fail with ReplayDetected
    let replay_res = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "mainnet-beta",
        &db,
    );
    assert!(matches!(replay_res, Err(AuthError::ReplayDetected(_))));
}

#[tokio::test]
async fn test_auth_envelope_tampering_and_forgery_rejected() {
    let db = LimitOrderDb::in_memory().unwrap();
    let signer = Keypair::new();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    let payload = serde_json::json!({ "order_id": 42 });
    let mut envelope = sign_envelope(
        payload,
        &signer,
        "mainnet-beta",
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "nonce_test_tamper_1",
        now_ms,
    );

    // Case A: Payload tampering (order_id changed from 42 to 99)
    envelope.payload = serde_json::json!({ "order_id": 99 });
    let tamper_res = verify_auth_envelope(
        &envelope,
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "mainnet-beta",
        &db,
    );
    assert!(matches!(
        tamper_res,
        Err(AuthError::SignatureVerificationFailed)
    ));

    // Case B: Forged signer public key (different pubkey claimed)
    let impostor = Keypair::new();
    let mut forged_envelope = sign_envelope(
        serde_json::json!({ "order_id": 42 }),
        &signer,
        "mainnet-beta",
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "nonce_test_tamper_2",
        now_ms,
    );
    forged_envelope.user_pubkey = impostor.pubkey().to_string();
    let forge_res = verify_auth_envelope(
        &forged_envelope,
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "mainnet-beta",
        &db,
    );
    assert!(matches!(
        forge_res,
        Err(AuthError::SignatureVerificationFailed)
    ));
}

#[tokio::test]
async fn test_auth_envelope_timestamp_drift_rejected() {
    let db = LimitOrderDb::in_memory().unwrap();
    let signer = Keypair::new();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    // Case A: Expired timestamp (> 60s in the past)
    let expired_envelope = sign_envelope(
        serde_json::json!({ "status": "active" }),
        &signer,
        "mainnet-beta",
        "/api/v1/limit-orders/heartbeat",
        "heartbeat",
        "nonce_past",
        now_ms - 120_000,
    );
    let expired_res = verify_auth_envelope(
        &expired_envelope,
        "/api/v1/limit-orders/heartbeat",
        "heartbeat",
        "mainnet-beta",
        &db,
    );
    assert!(matches!(
        expired_res,
        Err(AuthError::TimestampOutOfWindow { .. })
    ));

    // Case B: Future timestamp (> 10s in the future)
    let future_envelope = sign_envelope(
        serde_json::json!({ "status": "active" }),
        &signer,
        "mainnet-beta",
        "/api/v1/limit-orders/heartbeat",
        "heartbeat",
        "nonce_future",
        now_ms + 60_000,
    );
    let future_res = verify_auth_envelope(
        &future_envelope,
        "/api/v1/limit-orders/heartbeat",
        "heartbeat",
        "mainnet-beta",
        &db,
    );
    assert!(matches!(
        future_res,
        Err(AuthError::TimestampOutOfWindow { .. })
    ));
}

#[tokio::test]
async fn test_mode2_vault_envelope_encryption_and_zeroization() {
    let db = LimitOrderDb::in_memory().unwrap();
    let kek = [0x42u8; 32];
    let vault_provider = Arc::new(LocalKmsKeyVaultProvider::new(kek, 1, "test://kek"));
    let vault = Mode2VaultSigner::new(db.clone(), vault_provider, "mainnet-beta");

    let owner = Keypair::new().pubkey().to_string();

    // 1. Provision dedicated wallet
    let dedicated_pk = vault.provision_dedicated_wallet(&owner).unwrap();

    // Verify wallet was persisted in DB
    let owner_wallets = db.get_dedicated_wallets_for_owner(&owner).unwrap();
    assert_eq!(owner_wallets.len(), 1);
    assert_eq!(owner_wallets[0].wallet_pubkey, dedicated_pk.to_string());

    // 2. Sign message using envelope decryption & zeroized ephemeral key
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let vault_order = db
        .create_order(CreateLimitOrderRequest {
            user_pubkey: owner.clone(),
            authorized_signer_pubkey: Some(dedicated_pk.to_string()),
            execution_mode: LimitOrderMode::ServerAuthorized,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::LimitBuy,
            pool_address: PUMP_AMM_PROGRAM.to_string(),
            base_mint: "Token11111111111111111111111111111111111111".to_string(),
            quote_mint: "So11111111111111111111111111111111111111112".to_string(),
            input_amount_atomic: 100_000_000,
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 1_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 100,
            expiry_seconds: 3600,
            consent: Some(ServerAuthorizedConsent {
                user_pubkey: owner.clone(),
                dedicated_wallet_pubkey: dedicated_pk.to_string(),
                allowed_order_id: 0,
                max_input_spend_atomic: 100_000_000,
                min_output_atomic: 1_000_000,
                allowed_pool: PUMP_AMM_PROGRAM.to_string(),
                allowed_program: PUMP_AMM_PROGRAM.to_string(),
                allowed_provider: ExecutionProvider::PumpSwap,
                side: TradeSide::Buy,
                expiry_timestamp: now_s + 7200,
                consent_token: "consent_sig".to_string(),
                revoked: false,
                created_at: now_s,
            }),
        })
        .unwrap();
    db.transition_status_for_user(
        vault_order.order_id,
        &owner,
        &[LimitOrderStatus::Open],
        LimitOrderStatus::TriggerDetected,
        None,
        None,
    )
    .unwrap();

    let message_to_sign = b"SolanaLimitOrderTransactionBytes_123456";
    let sig = vault
        .sign_message(
            &dedicated_pk,
            &owner,
            message_to_sign,
            vault_order.order_id,
            Some("candidate_1".into()),
        )
        .unwrap();

    // 3. Verify signature matches the dedicated public key
    assert!(sig.verify(dedicated_pk.as_ref(), message_to_sign));

    // 4. Emergency revocation kill switch
    vault
        .revoke_wallet(&dedicated_pk.to_string(), &owner, "Suspected key breach")
        .unwrap();
    assert!(vault.is_revoked(&dedicated_pk.to_string()));

    // 5. Subsequent signing attempt must fail closed immediately
    let sign_after_revocation = vault.sign_message(
        &dedicated_pk,
        &owner,
        message_to_sign,
        102,
        Some("candidate_2".into()),
    );
    assert!(matches!(
        sign_after_revocation,
        Err(VaultError::WalletRevoked(_))
    ));

    // 6. Verify audit trail has recorded provisioning, signing, and revocation
    let audit = vault
        .get_audit_log_for_wallet(&dedicated_pk.to_string())
        .unwrap();
    assert!(audit.len() >= 3);
}

#[tokio::test]
async fn test_transactional_sqlite_persistence_across_restart() {
    let temp_dir = std::env::temp_dir();
    let db_path = temp_dir.join(format!("test_limit_orders_{}.db", rand::random::<u64>()));

    let user = Keypair::new().pubkey().to_string();
    let pool = Keypair::new().pubkey().to_string();
    let base_mint = Keypair::new().pubkey().to_string();

    // Scope 1: Initial server session
    {
        let db1 = LimitOrderDb::open(&db_path).unwrap();

        // Check & record nonce
        assert!(
            db1.record_nonce_if_not_seen("nonce_session_1", &user, "test_action", 1000)
                .unwrap()
        );

        // Create orders with monotonic IDs for user
        let o1 = db1
            .create_order(CreateLimitOrderRequest {
                user_pubkey: user.clone(),
                authorized_signer_pubkey: None,
                execution_mode: LimitOrderMode::LocalSigning,
                execution_provider: ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: pool.clone(),
                base_mint: base_mint.clone(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 1_000_000,
                target_price_fp: Some(10_000),
                minimum_output_atomic: 5_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds: 3600,
                consent: None,
            })
            .unwrap();
        assert_eq!(o1.order_id, 1);

        let o2 = db1
            .create_order(CreateLimitOrderRequest {
                user_pubkey: user.clone(),
                authorized_signer_pubkey: None,
                execution_mode: LimitOrderMode::LocalSigning,
                execution_provider: ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: pool.clone(),
                base_mint: base_mint.clone(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 1_000_000,
                target_price_fp: Some(10_000),
                minimum_output_atomic: 5_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds: 3600,
                consent: None,
            })
            .unwrap();
        assert_eq!(o2.order_id, 2);

        // Worker claims order 1 with 0s lease so it expires immediately
        let claimed = db1
            .claim_order_for_execution(o1.order_id, "worker_old", 0)
            .unwrap();
        assert!(claimed);
        assert_eq!(
            db1.get_order(o1.order_id).unwrap().unwrap().status,
            LimitOrderStatus::TriggerDetected
        );
    } // db1 drops here (simulating server restart)

    // Scope 2: Server reboot / new instance opening the same SQLite file
    {
        let db2 = LimitOrderDb::open(&db_path).unwrap();

        // 1. Startup recovery should have reverted the expired lease from TriggerDetected back to Open
        let recovered_order = db2.get_order(1).unwrap().expect("Order 1 must exist");
        assert_eq!(recovered_order.status, LimitOrderStatus::Open);

        // 2. Monotonic sequence counter continues from 3 without reset
        let o3 = db2
            .create_order(CreateLimitOrderRequest {
                user_pubkey: user.clone(),
                authorized_signer_pubkey: None,
                execution_mode: LimitOrderMode::LocalSigning,
                execution_provider: ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: pool.clone(),
                base_mint: base_mint.clone(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 1_000_000,
                target_price_fp: Some(10_000),
                minimum_output_atomic: 5_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds: 3600,
                consent: None,
            })
            .unwrap();
        assert_eq!(o3.order_id, 3);

        // 3. Nonce from previous session remains remembered and cannot be replayed
        let replay_res = db2
            .record_nonce_if_not_seen("nonce_session_1", &user, "test_action", 2000)
            .unwrap();
        assert!(
            !replay_res,
            "Replayed nonce must be rejected across server restarts"
        );
    }

    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn test_keeper_pool_grouping_and_cas_claiming() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db.clone()));
    let user = Keypair::new().pubkey().to_string();

    let pool = Keypair::new().pubkey().to_string();
    let base_mint = Keypair::new().pubkey().to_string();

    // Create 2 orders on the same pool
    let o1 = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user.clone(),
            authorized_signer_pubkey: None,
            execution_mode: LimitOrderMode::LocalSigning,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::LimitBuy,
            pool_address: pool.clone(),
            base_mint: base_mint.clone(),
            quote_mint: "So11111111111111111111111111111111111111112".to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 50_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 100,
            expiry_seconds: 3600,
            consent: None,
        })
        .unwrap();

    let o2 = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user.clone(),
            authorized_signer_pubkey: None,
            execution_mode: LimitOrderMode::LocalSigning,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::LimitBuy,
            pool_address: pool.clone(),
            base_mint: base_mint.clone(),
            quote_mint: "So11111111111111111111111111111111111111112".to_string(),
            input_amount_atomic: 500_000_000,
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 25_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 100,
            expiry_seconds: 3600,
            consent: None,
        })
        .unwrap();

    // Verify orders are grouped by pool_address
    let open_orders = ob.list_active_orders();
    assert_eq!(open_orders.len(), 2);
    let mut pool_grouped: std::collections::HashMap<String, Vec<LimitOrder>> =
        std::collections::HashMap::new();
    for order in open_orders {
        pool_grouped
            .entry(order.pool_address.clone())
            .or_default()
            .push(order);
    }
    assert_eq!(pool_grouped.get(&pool).unwrap().len(), 2);

    // Atomic CAS Claim: Worker 1 claims order 1
    let claimed_w1 = ob
        .claim_order_for_execution(o1.order_id, "worker_1", 30)
        .unwrap();
    assert!(claimed_w1);

    // Worker 2 attempts to claim order 1 simultaneously -> must fail
    let claimed_w2 = ob
        .claim_order_for_execution(o1.order_id, "worker_2", 30)
        .unwrap();
    assert!(
        !claimed_w2,
        "Concurrent claim by second worker must be rejected by CAS"
    );

    // Order 2 can still be claimed by Worker 2
    let claimed_o2 = ob
        .claim_order_for_execution(o2.order_id, "worker_2", 30)
        .unwrap();
    assert!(claimed_o2);
}

#[tokio::test]
async fn test_supervised_keeper_lifecycle_and_graceful_shutdown() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db.clone()));
    let mode1 = Arc::new(Mode1Service::new(ob.clone()));
    let vault_provider = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
    let vault = Arc::new(Mode2VaultSigner::new(
        db.clone(),
        vault_provider,
        "mainnet-beta",
    ));
    let keeper_cfg = KeeperConfig {
        tick_interval: std::time::Duration::from_millis(50),
        ..Default::default()
    };
    let keeper = Arc::new(LimitOrderKeeper::new(ob.clone(), mode1, vault, keeper_cfg));

    // 1. Keeper is stopped on instantiation
    assert!(!keeper.health().is_running);
    assert_eq!(keeper.health().total_sweeps, 0);

    // 2. Start keeper as a supervised background task
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let handle = keeper.clone().start_supervised(cancel_token.clone());

    // Give the task a moment to mark is_running
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(keeper.health().is_running);

    // 3. Graceful shutdown via CancellationToken
    cancel_token.cancel();
    let _ = handle.await;

    // Verify keeper is stopped cleanly
    assert!(!keeper.health().is_running);
}

#[tokio::test]
async fn test_kms_key_persistence_rotation_and_restart_survival() {
    let db = LimitOrderDb::in_memory().unwrap();
    let kek_v1 = [0x11u8; 32];
    let kek_v2 = [0x22u8; 32];

    let vault_provider = Arc::new(LocalKmsKeyVaultProvider::new(kek_v1, 1, "test://kms-root"));
    let vault = Mode2VaultSigner::new(db.clone(), vault_provider.clone(), "mainnet-beta");

    let owner = Keypair::new().pubkey().to_string();

    // 1. Provision wallet 1 with active KEK version 1
    let wallet1_pk = vault.provision_dedicated_wallet(&owner).unwrap();
    let record1 = db
        .get_dedicated_wallet(&wallet1_pk.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(record1.key_version, 1);

    // 2. Key rotation: add KEK version 2 and set it as active
    vault_provider.add_key_version(2, kek_v2);
    vault_provider.set_active_version(2);
    assert_eq!(vault_provider.active_key_version(), 2);

    // 3. Provision wallet 2 with active KEK version 2
    let wallet2_pk = vault.provision_dedicated_wallet(&owner).unwrap();
    let record2 = db
        .get_dedicated_wallet(&wallet2_pk.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(record2.key_version, 2);

    let make_triggered_order = |wallet_pk: Pubkey| {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let order = db
            .create_order(CreateLimitOrderRequest {
                user_pubkey: owner.clone(),
                authorized_signer_pubkey: Some(wallet_pk.to_string()),
                execution_mode: LimitOrderMode::ServerAuthorized,
                execution_provider: ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: PUMP_AMM_PROGRAM.to_string(),
                base_mint: "Token11111111111111111111111111111111111111".to_string(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 100_000_000,
                target_price_fp: Some(10_000_000),
                minimum_output_atomic: 1_000_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds: 3600,
                consent: Some(ServerAuthorizedConsent {
                    user_pubkey: owner.clone(),
                    dedicated_wallet_pubkey: wallet_pk.to_string(),
                    allowed_order_id: 0,
                    max_input_spend_atomic: 100_000_000,
                    min_output_atomic: 1_000_000,
                    allowed_pool: PUMP_AMM_PROGRAM.to_string(),
                    allowed_program: PUMP_AMM_PROGRAM.to_string(),
                    allowed_provider: ExecutionProvider::PumpSwap,
                    side: TradeSide::Buy,
                    expiry_timestamp: now_s + 7200,
                    consent_token: "consent_sig".to_string(),
                    revoked: false,
                    created_at: now_s,
                }),
            })
            .unwrap();
        db.transition_status_for_user(
            order.order_id,
            &owner,
            &[LimitOrderStatus::Open],
            LimitOrderStatus::TriggerDetected,
            None,
            None,
        )
        .unwrap();
        order.order_id
    };

    // 4. Verify wallet 1 (encrypted under version 1) can still be decrypted and signs cleanly
    let order1_id = make_triggered_order(wallet1_pk);
    let msg1 = b"Transaction for wallet 1 with legacy key version 1";
    let sig1 = vault
        .sign_message(&wallet1_pk, &owner, msg1, order1_id, Some("c1".into()))
        .unwrap();
    assert!(sig1.verify(wallet1_pk.as_ref(), msg1));

    // 5. Verify wallet 2 (encrypted under version 2) also signs cleanly
    let order2_id = make_triggered_order(wallet2_pk);
    let msg2 = b"Transaction for wallet 2 with rotated key version 2";
    let sig2 = vault
        .sign_message(&wallet2_pk, &owner, msg2, order2_id, Some("c2".into()))
        .unwrap();
    assert!(sig2.verify(wallet2_pk.as_ref(), msg2));

    // 6. Simulate restart with new provider instance having the persistent keys
    let restarted_provider = Arc::new(LocalKmsKeyVaultProvider::new(kek_v1, 1, "test://kms-root"));
    restarted_provider.add_key_version(2, kek_v2);
    let restarted_vault = Mode2VaultSigner::new(db.clone(), restarted_provider, "mainnet-beta");

    let sig1_restarted = restarted_vault
        .sign_message(&wallet1_pk, &owner, msg1, order1_id, None)
        .unwrap();
    assert!(sig1_restarted.verify(wallet1_pk.as_ref(), msg1));
}

#[tokio::test]
async fn test_startup_fails_closed_when_kms_or_storage_unavailable() {
    // 1. Missing KMS master key in production mode fails startup
    // Ensure KMS env vars are unset
    unsafe {
        std::env::remove_var("KMS_KEY_SECRET");
        std::env::remove_var("VAULT_ROOT_KEY_HEX");
        std::env::set_var("KMS_KEY_FILE", "nonexistent/path/to/master.key");
    }

    let dummy_wallet = Pubkey::new_unique();
    let res =
        trading_server::state::AppState::new(dummy_wallet, "http://127.0.0.1:8899".to_string());
    assert!(
        res.is_err(),
        "AppState::new must return Err when KMS master key is missing"
    );

    // 2. Unwritable / invalid storage path fails startup
    unsafe {
        std::env::set_var(
            "KMS_KEY_SECRET",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        // Set invalid path
        std::env::set_var("LIMIT_ORDER_DB_PATH", "//invalid-path/::/limit_orders.db");
    }

    let res_storage =
        trading_server::state::AppState::new(dummy_wallet, "http://127.0.0.1:8899".to_string());
    assert!(
        res_storage.is_err(),
        "AppState::new must return Err when SQLite database path is invalid or unwritable"
    );

    // Clean up env
    unsafe {
        std::env::remove_var("KMS_KEY_SECRET");
        std::env::remove_var("LIMIT_ORDER_DB_PATH");
        std::env::remove_var("KMS_KEY_FILE");
    }
}

#[tokio::test]
async fn test_health_endpoint_reports_storage_readiness_and_keeper_health() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let fee_wallet = CONFIGURED_PLATFORM_TREASURY;
    let state = trading_server::state::AppState::in_memory_for_tests(
        fee_wallet,
        "http://127.0.0.1:8899".to_string(),
    );
    let app = trading_server::create_app(state.clone());

    // 1. When keeper is stopped, /health MUST report 503 SERVICE_UNAVAILABLE and degraded
    let req = Request::builder()
        .uri("/health")
        .method("GET")
        .body(Body::empty())
        .unwrap();

    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 64)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(json["status"], "degraded");
    assert_eq!(json["service"], "trading-server");
    assert_eq!(json["storage"]["status"], "ready");
    assert_eq!(json["storage"]["journal_mode"], "MEMORY");
    assert_eq!(json["keeper"]["is_running"], false);

    // 2. When keeper is started, /health reports 200 OK and healthy
    let cancel = tokio_util::sync::CancellationToken::new();
    let keeper_handle = state.inner.keeper.clone().start_supervised(cancel.clone());

    // Small delay to allow keeper task to mark is_running = true
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let req2 = Request::builder()
        .uri("/health")
        .method("GET")
        .body(Body::empty())
        .unwrap();

    let response2 = app.oneshot(req2).await.unwrap();
    assert_eq!(response2.status(), StatusCode::OK);

    let bytes2 = axum::body::to_bytes(response2.into_body(), 1024 * 64)
        .await
        .unwrap();
    let json2: serde_json::Value = serde_json::from_slice(&bytes2).unwrap();

    assert_eq!(json2["status"], "healthy");
    assert_eq!(json2["keeper"]["is_running"], true);

    // Clean shutdown
    cancel.cancel();
    let _ = keeper_handle.await;

    // 3. Verify WAL journal mode query on file-backed database
    let temp_dir = std::env::temp_dir();
    let db_path = temp_dir.join(format!("wal_test_{}.db", rand::random::<u64>()));
    let file_db = LimitOrderDb::open(&db_path).unwrap();
    let journal_mode = file_db.get_journal_mode().unwrap();
    assert_eq!(journal_mode.to_uppercase(), "WAL");
    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn test_transaction_signing_slot_placement_and_signature_derivation() {
    let fee_payer = Keypair::new();
    let dedicated_signer = Keypair::new();
    let _pool_pk = Pubkey::new_unique();

    let transfer_ix = system_instruction::transfer(
        &dedicated_signer.pubkey(),
        &CONFIGURED_PLATFORM_TREASURY,
        2_000_000,
    );

    // Message requiring 2 signers: [fee_payer, dedicated_signer]
    let msg = solana_sdk::message::v0::Message::try_compile(
        &fee_payer.pubkey(),
        &[transfer_ix],
        &[],
        Hash::new_unique(),
    )
    .unwrap();

    let mut versioned_tx = VersionedTransaction {
        signatures: vec![Signature::default(), Signature::default()],
        message: VersionedMessage::V0(msg),
    };

    let static_keys = versioned_tx.message.static_account_keys();
    let num_required = versioned_tx.message.header().num_required_signatures as usize;
    assert_eq!(num_required, 2);

    // Locate signer index for dedicated_signer
    let dedicated_idx = static_keys[..num_required]
        .iter()
        .position(|k| k == &dedicated_signer.pubkey())
        .unwrap();
    assert_eq!(dedicated_idx, 1);

    // Serialize message bytes and sign
    let message_bytes = versioned_tx.message.serialize();
    let dedicated_sig = dedicated_signer.sign_message(&message_bytes);

    // Also fee payer signs
    let fee_payer_sig = fee_payer.sign_message(&message_bytes);

    // Place signatures in matching slots
    versioned_tx.signatures[0] = fee_payer_sig;
    versioned_tx.signatures[dedicated_idx] = dedicated_sig;

    // Local transaction ID is signatures[0]
    let local_sig = versioned_tx.signatures[0].to_string();
    assert_eq!(local_sig, fee_payer_sig.to_string());

    // Verify slot placement preserved both signatures
    assert_eq!(versioned_tx.signatures.len(), 2);
    assert_eq!(versioned_tx.signatures[1], dedicated_sig);
}

#[tokio::test]
async fn test_auth_invalid_signature_does_not_burn_nonce() {
    let db = LimitOrderDb::in_memory().unwrap();
    let genuine_signer = Keypair::new();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    let nonce = "unique_targeted_nonce_999";
    let payload = serde_json::json!({ "order_id": 42 });

    // 1. Attacker submits with genuine user's nonce but an invalid signature
    let mut attacker_envelope = sign_envelope(
        payload.clone(),
        &genuine_signer,
        "mainnet-beta",
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        nonce,
        now_ms,
    );
    attacker_envelope.signature_base58 = solana_sdk::signature::Signature::default().to_string();

    let fail_res = verify_auth_envelope(
        &attacker_envelope,
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "mainnet-beta",
        &db,
    );
    assert!(matches!(
        fail_res,
        Err(AuthError::SignatureVerificationFailed)
    ));

    // 2. Genuine user submits with the exact same nonce and genuine signature -> MUST succeed
    let genuine_envelope = sign_envelope(
        payload,
        &genuine_signer,
        "mainnet-beta",
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        nonce,
        now_ms,
    );
    let success_res = verify_auth_envelope(
        &genuine_envelope,
        "/api/v1/limit-orders/cancel",
        "cancel_order",
        "mainnet-beta",
        &db,
    );
    assert!(
        success_res.is_ok(),
        "Genuine nonce was burned by attacker's invalid signature!"
    );
}

#[test]
fn test_sell_fee_gross_bound_calculation_proceeds_only() {
    // Tests that for any net floor requirement, the derived gross bound minus 20 bps fee
    // strictly satisfies: gross_min_bound - platform_fee >= net_min
    let test_cases: Vec<u64> = vec![
        10_000,
        99_999,
        1_000_000,
        10_000_000,
        100_000_000,
        1_000_000_000,
        5_555_555_555,
    ];

    for net_min in test_cases {
        let rate_bps = 20u128;
        let divisor = 10_000u128.checked_sub(rate_bps).unwrap(); // 9980
        let numerator = (net_min as u128 * 10_000u128) + (divisor - 1);
        let gross_min_bound = (numerator / divisor) as u64;

        let fee = shared_types::fee::compute_fee(gross_min_bound, 20).unwrap();
        let net_proceeds = gross_min_bound - fee;

        assert!(
            net_proceeds >= net_min,
            "Proceeds floor violation: net {} < required net_min {} (gross={}, fee={})",
            net_proceeds,
            net_min,
            gross_min_bound,
            fee
        );
    }
}

#[tokio::test]
async fn test_zeroized_keypair_drop_and_signature_equivalence() {
    use trading_server::limit_orders::vault::ZeroizedKeypair;
    use zeroize::Zeroize;

    let kp = Keypair::new();
    let seed = kp.to_bytes();
    let msg = b"Axiom mode2 signed message payload";

    let expected_sig = kp.sign_message(msg);
    let expected_pk = kp.pubkey();

    let mut zk = ZeroizedKeypair::from_bytes(&seed).unwrap();
    assert!(!zk.is_zeroized());
    assert_eq!(zk.pubkey(), expected_pk);
    assert_eq!(zk.sign_message(msg), expected_sig);

    // Zeroizing wipes the supported Zeroizing<[u8; 32]> secret buffer
    zk.zeroize();
    assert!(zk.is_zeroized());
    drop(zk);
}

#[tokio::test]
async fn test_authoritative_validity_bound_persistence_and_order_book() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = OrderBook::new(db);
    let user_pk = Keypair::new().pubkey().to_string();

    let order = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk,
            authorized_signer_pubkey: None,
            execution_mode: LimitOrderMode::LocalSigning,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::LimitBuy,
            pool_address: PUMP_AMM_PROGRAM.to_string(),
            base_mint: "Token11111111111111111111111111111111111111".to_string(),
            quote_mint: "So11111111111111111111111111111111111111112".to_string(),
            input_amount_atomic: 100_000_000,
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 1_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 100,
            expiry_seconds: 3600,
            consent: None,
        })
        .unwrap();

    assert_eq!(order.last_valid_block_height, None);

    // Transition with validity bound (e.g. cluster block height 250_000)
    let updated = ob
        .transition_status_with_validity(
            order.order_id,
            &[LimitOrderStatus::Open],
            LimitOrderStatus::Submitted,
            Some("sig_test_validity".to_string()),
            None,
            Some(250_000),
        )
        .unwrap();

    assert_eq!(updated.last_valid_block_height, Some(250_000));
    assert_eq!(updated.status, LimitOrderStatus::Submitted);

    // Fetching from DB confirms persistence
    let fetched = ob.get_order(order.order_id).unwrap();
    assert_eq!(fetched.last_valid_block_height, Some(250_000));
}

#[tokio::test]
async fn test_reconciliation_does_not_expire_order_while_tx_blockhash_valid() {
    use axum::{Json, Router, routing::post};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    let cluster_height = Arc::new(AtomicU64::new(199_999));
    let cluster_height_clone = cluster_height.clone();

    // Mock RPC server simulating Solana cluster responses
    let rpc_app = Router::new().route(
        "/",
        post(move |Json(req): Json<serde_json::Value>| {
            let h = cluster_height_clone.load(Ordering::SeqCst);
            async move {
                let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
                match method {
                    "getSignatureStatuses" => {
                        // Return null status (transaction in flight / not landed yet)
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": { "context": { "slot": 1 }, "value": [null] },
                            "id": req.get("id").unwrap_or(&serde_json::json!(1))
                        }))
                    }
                    "getBlockHeight" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "result": h,
                        "id": req.get("id").unwrap_or(&serde_json::json!(1))
                    })),
                    _ => Json(serde_json::json!({ "jsonrpc": "2.0", "result": null, "id": 1 })),
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let rpc_url = format!("http://127.0.0.1:{}", port);

    tokio::spawn(async move {
        axum::serve(listener, rpc_app).await.unwrap();
    });

    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db));
    let vault_provider = Arc::new(
        trading_server::limit_orders::vault::LocalKmsKeyVaultProvider::new_ephemeral_for_tests(),
    );
    let vault_signer = Arc::new(trading_server::limit_orders::vault::Mode2VaultSigner::new(
        ob.db().clone(),
        vault_provider,
        "mainnet-beta",
    ));
    let mode1_service =
        Arc::new(trading_server::limit_orders::mode1_service::Mode1Service::new(ob.clone()));

    let config = trading_server::limit_orders::keeper::KeeperConfig {
        rpc_url,
        tick_interval: std::time::Duration::from_millis(50),
        worker_id: "test-reconciliation-worker".to_string(),
        pool_cache_ttl: std::time::Duration::from_secs(1),
        max_concurrent_workers: 5,
        cluster: "mainnet-beta".to_string(),
    };

    let keeper = trading_server::limit_orders::keeper::LimitOrderKeeper::new(
        ob.clone(),
        mode1_service,
        vault_signer.clone(),
        config,
    );

    let user_pk = Keypair::new().pubkey();
    let dedicated_pk = vault_signer
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();

    // Create an order with expiry_seconds = 1 (will expire very soon)
    let order = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk.to_string(),
            authorized_signer_pubkey: Some(dedicated_pk.to_string()),
            execution_mode: LimitOrderMode::ServerAuthorized,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type: LimitOrderType::LimitBuy,
            pool_address: PUMP_AMM_PROGRAM.to_string(),
            base_mint: "Token11111111111111111111111111111111111111".to_string(),
            quote_mint: "So11111111111111111111111111111111111111112".to_string(),
            input_amount_atomic: 100_000_000,
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 1_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 100,
            expiry_seconds: 1,
            consent: Some(ServerAuthorizedConsent {
                user_pubkey: user_pk.to_string(),
                dedicated_wallet_pubkey: dedicated_pk.to_string(),
                allowed_order_id: 1,
                max_input_spend_atomic: 100_000_000,
                min_output_atomic: 1_000_000,
                allowed_pool: PUMP_AMM_PROGRAM.to_string(),
                allowed_program: PUMP_AMM_PROGRAM.to_string(),
                allowed_provider: ExecutionProvider::PumpSwap,
                side: TradeSide::Buy,
                expiry_timestamp: (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64)
                    + 7200,
                consent_token: "consent_sig".to_string(),
                revoked: false,
                created_at: 1000,
            }),
        })
        .unwrap();

    // Transition order to Submitted with last_valid_block_height = 200_000
    let submitted = ob
        .transition_status_with_validity(
            order.order_id,
            &[LimitOrderStatus::Open],
            LimitOrderStatus::Submitted,
            Some("sig_in_flight_tx_123".to_string()),
            None,
            Some(200_000),
        )
        .unwrap();

    // Wait until now >= order.expiry_timestamp
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    // CASE 1: Cluster block height is 199_999 (<= 200_000). The transaction could still land!
    // Even though the order reached its expiry timestamp, it MUST NOT be marked Expired.
    // It must remain in Unknown until the blockhash is dead.
    cluster_height.store(199_999, Ordering::SeqCst);
    let reconciled_1 = keeper.reconcile_order_signature(&submitted).await.unwrap();
    assert_eq!(
        reconciled_1,
        LimitOrderStatus::Unknown,
        "Order must NOT be marked expired while transaction blockhash is still valid on-chain!"
    );

    // CASE 2: Cluster block height advances to 200_001 (> 200_000).
    // Now the blockhash is dead and guaranteed never to land.
    // Because now >= expiry_timestamp, it is now safely marked Expired.
    cluster_height.store(200_001, Ordering::SeqCst);
    let order_current = ob.get_order(order.order_id).unwrap();
    let reconciled_2 = keeper
        .reconcile_order_signature(&order_current)
        .await
        .unwrap();
    assert_eq!(
        reconciled_2,
        LimitOrderStatus::Expired,
        "Order must be marked expired once transaction blockhash is confirmed dead!"
    );
}

#[tokio::test]
async fn test_reconciliation_confirmed_failed_rpc_error_and_missing_validity() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};

    // Mode:
    // 0 = confirmed
    // 1 = on-chain err
    // 2 = null status + getBlockHeight HTTP 500
    // 3 = getSignatureStatuses JSON-RPC error
    // 4 = null status + blockhash still valid (height 100 <= 200)
    // 5 = processed status (non-null, non-final) + expired blockhash (height 999 > 200)
    let mode = Arc::new(AtomicU8::new(0));
    let mode_clone = mode.clone();

    let rpc_app = Router::new().route(
        "/",
        post(move |Json(req): Json<serde_json::Value>| {
            let m = mode_clone.load(Ordering::SeqCst);
            async move {
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let id = req.get("id").cloned().unwrap_or_else(|| serde_json::json!(1));
                match (method, m) {
                    ("getSignatureStatuses", 0) => (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": { "context": { "slot": 1 }, "value": [{ "confirmationStatus": "confirmed", "err": null }] },
                            "id": id
                        })),
                    )
                        .into_response(),
                    ("getSignatureStatuses", 1) => (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": { "context": { "slot": 1 }, "value": [{ "confirmationStatus": "confirmed", "err": { "InstructionError": [0, "Custom"] } }] },
                            "id": id
                        })),
                    )
                        .into_response(),
                    ("getSignatureStatuses", 3) => (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "error": { "code": -32005, "message": "Node is behind" },
                            "id": id
                        })),
                    )
                        .into_response(),
                    ("getSignatureStatuses", 5) => (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": { "context": { "slot": 1 }, "value": [{ "confirmationStatus": "processed", "err": null }] },
                            "id": id
                        })),
                    )
                        .into_response(),
                    ("getSignatureStatuses", _) => (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": { "context": { "slot": 1 }, "value": [null] },
                            "id": id
                        })),
                    )
                        .into_response(),
                    ("getBlockHeight", 2) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "error": "rpc down" })),
                    )
                        .into_response(),
                    ("getBlockHeight", 5) => (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": 999u64,
                            "id": id
                        })),
                    )
                        .into_response(),
                    ("getBlockHeight", _) => (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": 100u64,
                            "id": id
                        })),
                    )
                        .into_response(),
                    _ => (
                        StatusCode::OK,
                        Json(serde_json::json!({ "jsonrpc": "2.0", "result": null, "id": id })),
                    )
                        .into_response(),
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        axum::serve(listener, rpc_app).await.unwrap();
    });

    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db));
    let vault_provider = Arc::new(
        trading_server::limit_orders::vault::LocalKmsKeyVaultProvider::new_ephemeral_for_tests(),
    );
    let vault_signer = Arc::new(trading_server::limit_orders::vault::Mode2VaultSigner::new(
        ob.db().clone(),
        vault_provider,
        "mainnet-beta",
    ));
    let mode1_service =
        Arc::new(trading_server::limit_orders::mode1_service::Mode1Service::new(ob.clone()));
    let keeper = trading_server::limit_orders::keeper::LimitOrderKeeper::new(
        ob.clone(),
        mode1_service,
        vault_signer.clone(),
        trading_server::limit_orders::keeper::KeeperConfig {
            rpc_url,
            tick_interval: std::time::Duration::from_millis(50),
            worker_id: "test-reconcile-cases".to_string(),
            pool_cache_ttl: std::time::Duration::from_secs(1),
            max_concurrent_workers: 5,
            cluster: "mainnet-beta".to_string(),
        },
    );

    let shared_user_pk = Keypair::new().pubkey();
    let shared_dedicated_pk = vault_signer
        .provision_dedicated_wallet(&shared_user_pk.to_string())
        .unwrap();
    let make_unknown_order = |expiry_seconds: i64, last_valid: Option<u64>, sig: &str| {
        let user_pk = shared_user_pk;
        let dedicated_pk = shared_dedicated_pk;
        let order = ob
            .create_order(CreateLimitOrderRequest {
                user_pubkey: user_pk.to_string(),
                authorized_signer_pubkey: Some(dedicated_pk.to_string()),
                execution_mode: LimitOrderMode::ServerAuthorized,
                execution_provider: ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: PUMP_AMM_PROGRAM.to_string(),
                base_mint: "Token11111111111111111111111111111111111111".to_string(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 100_000_000,
                target_price_fp: Some(10_000_000),
                minimum_output_atomic: 1_000_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds,
                consent: Some(ServerAuthorizedConsent {
                    user_pubkey: user_pk.to_string(),
                    dedicated_wallet_pubkey: dedicated_pk.to_string(),
                    allowed_order_id: 0,
                    max_input_spend_atomic: 100_000_000,
                    min_output_atomic: 1_000_000,
                    allowed_pool: PUMP_AMM_PROGRAM.to_string(),
                    allowed_program: PUMP_AMM_PROGRAM.to_string(),
                    allowed_provider: ExecutionProvider::PumpSwap,
                    side: TradeSide::Buy,
                    expiry_timestamp: (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as i64)
                        + 7200,
                    consent_token: "consent_sig".to_string(),
                    revoked: false,
                    created_at: 1000,
                }),
            })
            .unwrap();
        ob.transition_status_with_validity(
            order.order_id,
            &[LimitOrderStatus::Open],
            LimitOrderStatus::Unknown,
            Some(sig.to_string()),
            None,
            last_valid,
        )
        .unwrap()
    };

    // 1. Confirmed signature -> Confirmed (even if order expiry_timestamp has passed)
    let o_conf = make_unknown_order(1, Some(200), "sig_confirmed");
    mode.store(0, Ordering::SeqCst);
    assert_eq!(
        keeper.reconcile_order_signature(&o_conf).await.unwrap(),
        LimitOrderStatus::Confirmed
    );
    assert_eq!(
        ob.get_order(o_conf.order_id).unwrap().status,
        LimitOrderStatus::Confirmed
    );

    // 2. On-chain failure -> FailedRetryable
    let o_fail = make_unknown_order(3600, Some(200), "sig_failed");
    mode.store(1, Ordering::SeqCst);
    assert_eq!(
        keeper.reconcile_order_signature(&o_fail).await.unwrap(),
        LimitOrderStatus::FailedRetryable
    );
    assert_eq!(
        ob.get_order(o_fail.order_id).unwrap().status,
        LimitOrderStatus::FailedRetryable
    );

    // 3. RPC errors (getBlockHeight HTTP 500 & getSignatureStatuses JSON-RPC error) -> fail closed in Unknown
    let o_rpc = make_unknown_order(1, Some(200), "sig_rpc_err");
    mode.store(2, Ordering::SeqCst);
    assert!(keeper.reconcile_order_signature(&o_rpc).await.is_err());
    assert_eq!(
        ob.get_order(o_rpc.order_id).unwrap().status,
        LimitOrderStatus::Unknown
    );
    mode.store(3, Ordering::SeqCst);
    assert!(keeper.reconcile_order_signature(&o_rpc).await.is_err());
    assert_eq!(
        ob.get_order(o_rpc.order_id).unwrap().status,
        LimitOrderStatus::Unknown
    );

    // 4. Missing validity data (last_valid_block_height = None) -> fail closed in Unknown,
    // even if expiry_timestamp and elapsed time (>120s) have passed
    let mut o_missing = make_unknown_order(1, None, "sig_missing_lvb");
    o_missing.expiry_timestamp = 1;
    o_missing.last_attempt_at = Some(1);
    o_missing.created_at = 1;
    mode.store(4, Ordering::SeqCst);
    assert_eq!(
        keeper.reconcile_order_signature(&o_missing).await.unwrap(),
        LimitOrderStatus::Unknown
    );
    assert_eq!(
        ob.get_order(o_missing.order_id).unwrap().status,
        LimitOrderStatus::Unknown
    );

    // 5. While locked in Unknown, duplicate execution claim is rejected
    assert!(
        !ob.claim_order_for_execution(o_missing.order_id, "dup-worker", 30)
            .unwrap(),
        "Order in Unknown must never be claimed for duplicate execution"
    );

    // 6. Non-null, non-final "processed" status with an expired blockhash (999 > 200)
    // and past expiry_timestamp must remain in Unknown (it can still confirm on-chain)
    let mut o_proc = make_unknown_order(1, Some(200), "sig_processed_expired_bh");
    o_proc.expiry_timestamp = 1;
    mode.store(5, Ordering::SeqCst);
    assert_eq!(
        keeper.reconcile_order_signature(&o_proc).await.unwrap(),
        LimitOrderStatus::Unknown
    );
    assert_eq!(
        ob.get_order(o_proc.order_id).unwrap().status,
        LimitOrderStatus::Unknown
    );
}

#[tokio::test]
async fn test_multi_user_order_id_isolation_and_cross_user_revoke_rejected() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use shared_types::auth::{AuthEnvelope, canonical_auth_message, compute_payload_digest};
    use tower::ServiceExt;

    let state = trading_server::state::AppState::in_memory_for_tests(
        CONFIGURED_PLATFORM_TREASURY,
        "http://127.0.0.1:8899".to_string(),
    );
    let app = trading_server::create_app(state.clone());

    let user_a = Keypair::new();
    let user_b = Keypair::new();

    // 1. Both users create order #1 independently
    let mk_req = |user_pk: &Pubkey| CreateLimitOrderRequest {
        user_pubkey: user_pk.to_string(),
        authorized_signer_pubkey: None,
        execution_mode: LimitOrderMode::LocalSigning,
        execution_provider: ExecutionProvider::PumpSwap,
        order_type: LimitOrderType::LimitBuy,
        pool_address: PUMP_AMM_PROGRAM.to_string(),
        base_mint: "Token11111111111111111111111111111111111111".to_string(),
        quote_mint: "So11111111111111111111111111111111111111112".to_string(),
        input_amount_atomic: 100_000_000,
        target_price_fp: Some(10_000_000),
        minimum_output_atomic: 1_000_000,
        tp_trigger_price_fp: None,
        tp_min_output_atomic: None,
        sl_trigger_price_fp: None,
        sl_execution_floor_atomic: None,
        slippage_bps: 100,
        expiry_seconds: 3600,
        consent: None,
    };

    let order_a = state
        .inner
        .order_book
        .create_order(mk_req(&user_a.pubkey()))
        .unwrap();
    let order_b = state
        .inner
        .order_book
        .create_order(mk_req(&user_b.pubkey()))
        .unwrap();
    assert_eq!(order_a.order_id, 1);
    assert_eq!(order_b.order_id, 1);

    // Cancelling User B's order #1 must NOT collide with User A's order #1
    let cancelled_b = state
        .inner
        .order_book
        .cancel_order(1, &user_b.pubkey().to_string())
        .unwrap();
    assert_eq!(cancelled_b.status, LimitOrderStatus::Cancelled);
    assert_eq!(
        state
            .inner
            .order_book
            .get_order_for_user(1, &user_a.pubkey().to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Open
    );

    // 2. User B cannot revoke User A's Mode 2 dedicated wallet
    let dedicated_a = state
        .inner
        .mode2_vault
        .provision_dedicated_wallet(&user_a.pubkey().to_string())
        .unwrap();

    let payload = trading_server::routes::limit_orders::Mode2RevokeRequest {
        identifier: dedicated_a.to_string(),
        reason: "Unauthorized cross-user revoke".to_string(),
    };
    let digest = compute_payload_digest(&payload).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let nonce = format!("nonce-cross-revoke-{}", now_ms);
    let msg = canonical_auth_message(
        "mainnet-beta",
        "/api/v1/limit-orders/mode2/revoke",
        "revoke_authority",
        &user_b.pubkey().to_string(),
        &nonce,
        now_ms,
        &digest,
    );
    let sig = user_b.sign_message(msg.as_bytes());
    let envelope = AuthEnvelope::new(
        payload,
        user_b.pubkey().to_string(),
        nonce,
        now_ms,
        "mainnet-beta",
        "/api/v1/limit-orders/mode2/revoke",
        "revoke_authority",
        sig.to_string(),
    );

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/limit-orders/mode2/revoke")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(!state.inner.mode2_vault.is_revoked(&dedicated_a.to_string()));
}
