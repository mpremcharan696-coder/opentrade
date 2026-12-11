//! Deterministic tests for Raydium LaunchLab Phase 1 (spot quotes, candidate preparation,
//! Token-2022 transfer fees/extensions, graduated pool rejection, and native validation).
//! No real wallets, live RPCs, or broadcast transactions.

use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use protocol_launchlab::addresses::{
    LAUNCHLAB_PROGRAM, TOKEN_2022_PROGRAM, WSOL_MINT, derive_pool_address, derive_pool_vault,
};
use protocol_launchlab::state::{
    GLOBAL_CONFIG_DISCRIMINATOR, GLOBAL_CONFIG_MIN_LEN, PLATFORM_CONFIG_DISCRIMINATOR,
    PLATFORM_CONFIG_MIN_LEN, POOL_MIN_LEN, POOL_STATE_DISCRIMINATOR,
};
use serde_json::json;
use shared_types::fee::{FeeConfig, FeeTier};
use shared_types::intent::TradeSide;
use shared_types::swap::{PrepareSwapRequest, PreparedSwapCandidate};
use solana_sdk::hash::Hash;
use solana_sdk::pubkey::Pubkey;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tower::ServiceExt;
use trading_server::create_app;
use trading_server::state::AppState;
use transaction_validation::validator::validate_swap_candidate_with_alts_and_creator_vault;

fn encode_launchlab_pool(
    base_mint: &Pubkey,
    global_config: &Pubkey,
    platform_config: &Pubkey,
    pool_pda: &Pubkey,
    creator: &Pubkey,
    status: u8,
) -> Vec<u8> {
    let mut data = vec![0u8; POOL_MIN_LEN];
    data[0..8].copy_from_slice(&POOL_STATE_DISCRIMINATOR);
    data[17] = status;
    data[18] = 6; // base_decimals
    data[19] = 9; // quote_decimals
    data[20] = 1; // migrate_type = CPMM
    data[37..45].copy_from_slice(&1_073_000_000_000_000u64.to_le_bytes()); // virtual_base
    data[45..53].copy_from_slice(&30_000_000_000u64.to_le_bytes()); // virtual_quote
    data[53..61].copy_from_slice(&0u64.to_le_bytes()); // real_base
    data[61..69].copy_from_slice(&0u64.to_le_bytes()); // real_quote
    data[141..173].copy_from_slice(global_config.as_ref());
    data[173..205].copy_from_slice(platform_config.as_ref());
    data[205..237].copy_from_slice(base_mint.as_ref());
    data[237..269].copy_from_slice(WSOL_MINT.as_ref());
    let base_vault = derive_pool_vault(pool_pda, base_mint).0;
    let quote_vault = derive_pool_vault(pool_pda, &WSOL_MINT).0;
    data[269..301].copy_from_slice(base_vault.as_ref());
    data[301..333].copy_from_slice(quote_vault.as_ref());
    data[333..365].copy_from_slice(creator.as_ref());
    data[365] = 1; // Token-2022
    data
}

fn encode_global_config(trade_fee_rate_ppm: u64) -> Vec<u8> {
    let mut data = vec![0u8; GLOBAL_CONFIG_MIN_LEN];
    data[0..8].copy_from_slice(&GLOBAL_CONFIG_DISCRIMINATOR);
    data[16] = 0; // constant product curve_type
    data[27..35].copy_from_slice(&trade_fee_rate_ppm.to_le_bytes());
    data[91..123].copy_from_slice(WSOL_MINT.as_ref());
    data
}

fn encode_platform_config(fee_rate_ppm: u64, creator_fee_rate_ppm: u64) -> Vec<u8> {
    let mut data = vec![0u8; PLATFORM_CONFIG_MIN_LEN];
    data[0..8].copy_from_slice(&PLATFORM_CONFIG_DISCRIMINATOR);
    data[104..112].copy_from_slice(&fee_rate_ppm.to_le_bytes());
    data[720..728].copy_from_slice(&creator_fee_rate_ppm.to_le_bytes());
    data
}

fn encode_t22_mint_with_extensions(
    transfer_fee_bps: u16,
    max_fee: u64,
    hook_program: Option<Pubkey>,
) -> Vec<u8> {
    // 82-byte base mint + padding to 165 + AccountType::Mint (1) + TLVs
    let mut data = vec![0u8; 166];
    data[44] = 6; // decimals
    data[165] = 1; // AccountType::Mint

    // TLV 1: TransferFeeConfig (length 108)
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&108u16.to_le_bytes());
    let mut fee_body = vec![0u8; 108];
    fee_body[80..88].copy_from_slice(&max_fee.to_le_bytes());
    fee_body[88..90].copy_from_slice(&transfer_fee_bps.to_le_bytes());
    fee_body[98..106].copy_from_slice(&max_fee.to_le_bytes());
    fee_body[106..108].copy_from_slice(&transfer_fee_bps.to_le_bytes());
    data.extend_from_slice(&fee_body);

    if let Some(hook) = hook_program {
        // TLV 14: TransferHook (length 64)
        data.extend_from_slice(&14u16.to_le_bytes());
        data.extend_from_slice(&64u16.to_le_bytes());
        let mut hook_body = vec![0u8; 64];
        hook_body[32..64].copy_from_slice(hook.as_ref());
        data.extend_from_slice(&hook_body);
    }
    data
}

async fn start_launchlab_mock_rpc(base_mint: Pubkey) -> (String, Arc<AtomicU8>, Arc<AtomicBool>, Pubkey) {
    let global_cfg = Pubkey::new_unique();
    let platform_cfg = Pubkey::new_unique();
    let creator = Pubkey::new_unique();
    let (pool_pda, _) = derive_pool_address(&base_mint, &WSOL_MINT);
    let base_vault = derive_pool_vault(&pool_pda, &base_mint).0;
    let quote_vault = derive_pool_vault(&pool_pda, &WSOL_MINT).0;

    let pool_status = Arc::new(AtomicU8::new(0));
    let enable_hook = Arc::new(AtomicBool::new(false));
    let pool_status_c = pool_status.clone();
    let enable_hook_c = enable_hook.clone();

    let rpc_app = Router::new().route(
        "/",
        post(move |Json(body): Json<serde_json::Value>| {
            let status = pool_status_c.load(Ordering::SeqCst);
            let hook = enable_hook_c.load(Ordering::SeqCst);
            async move {
                let id = body["id"].clone();
                let method = body["method"].as_str().unwrap_or("");
                let encode_acc = |pk_str: &str| -> serde_json::Value {
                    if pk_str == pool_pda.to_string() {
                        let bytes = encode_launchlab_pool(
                            &base_mint,
                            &global_cfg,
                            &platform_cfg,
                            &pool_pda,
                            &creator,
                            status,
                        );
                        return json!({
                            "data": [STANDARD.encode(&bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": LAUNCHLAB_PROGRAM.to_string(),
                        });
                    }
                    if pk_str == base_mint.to_string() {
                        let hook_prog = if hook {
                            Some(Pubkey::new_unique())
                        } else {
                            None
                        };
                        let bytes = encode_t22_mint_with_extensions(300, u64::MAX, hook_prog);
                        return json!({
                            "data": [STANDARD.encode(&bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": TOKEN_2022_PROGRAM.to_string(),
                        });
                    }
                    if pk_str == global_cfg.to_string() {
                        let bytes = encode_global_config(2_500);
                        return json!({
                            "data": [STANDARD.encode(&bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": LAUNCHLAB_PROGRAM.to_string(),
                        });
                    }
                    if pk_str == platform_cfg.to_string() {
                        let bytes = encode_platform_config(7_500, 2_500);
                        return json!({
                            "data": [STANDARD.encode(&bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": LAUNCHLAB_PROGRAM.to_string(),
                        });
                    }
                    if pk_str == base_vault.to_string() || pk_str == quote_vault.to_string() {
                        return json!({
                            "data": [STANDARD.encode(&vec![0u8; 165]), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": TOKEN_2022_PROGRAM.to_string(),
                        });
                    }
                    serde_json::Value::Null
                };

                let result = match method {
                    "getLatestBlockhash" => json!({
                        "context": { "slot": 100 },
                        "value": {
                            "blockhash": Hash::new_unique().to_string(),
                            "lastValidBlockHeight": 200
                        }
                    }),
                    "getSlot" => json!(100),
                    "getMultipleAccounts" => {
                        let pks = body["params"][0].as_array().cloned().unwrap_or_default();
                        let values: Vec<_> = pks
                            .iter()
                            .map(|v| encode_acc(v.as_str().unwrap_or("")))
                            .collect();
                        json!({
                            "context": { "slot": 100 },
                            "value": values
                        })
                    }
                    "getAccountInfo" => {
                        let pk = body["params"][0].as_str().unwrap_or("");
                        json!({
                            "context": { "slot": 100 },
                            "value": encode_acc(pk)
                        })
                    }
                    _ => serde_json::Value::Null,
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, rpc_app).await.unwrap() });
    (rpc_url, pool_status, enable_hook, creator)
}

#[tokio::test]
async fn test_launchlab_spot_buy_sell_prepare_and_validate() {
    let base_mint = Pubkey::new_unique();
    let (rpc_url, pool_status, enable_hook, creator) = start_launchlab_mock_rpc(base_mint).await;

    let treasury = shared_types::fee::CONFIGURED_PLATFORM_TREASURY;
    let state = AppState::in_memory_for_tests(treasury, rpc_url);
    let app = create_app(state);
    let wallet = Pubkey::new_unique();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();

    // 1. Prepare LaunchLab BUY candidate
    let buy_req = PrepareSwapRequest {
        wallet_pubkey: wallet.to_string(),
        side: TradeSide::Buy,
        selected_route_source: "launchlab".to_string(),
        venue: "Raydium LaunchLab".to_string(),
        pool_address: None,
        input_mint: WSOL_MINT.to_string(),
        output_mint: base_mint.to_string(),
        input_amount_atomic: 1_000_000_000,
        slippage_bps: 100,
        expected_minimum_output_atomic: 1,
        fee_tier: Some(FeeTier::Default),
        quoted_at_unix_ms: now_ms,
        state_slot: Some(100),
        priority_fee_micro_lamports: None,
        jito_tip_lamports: Some("10000".to_string()),
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/swap/prepare")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&buy_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let buy_cand: PreparedSwapCandidate = serde_json::from_slice(&body_bytes).unwrap();
    let expected_creator_vault = protocol_launchlab::addresses::derive_creator_fee_vault(&creator, &WSOL_MINT).0;
    let validate = |candidate: &PreparedSwapCandidate| {
        validate_swap_candidate_with_alts_and_creator_vault(
            candidate, &wallet, &FeeConfig::default(), &[], Some(expected_creator_vault),
        )
    };
    let val_buy = validate(&buy_cand);
    assert!(
        val_buy.is_ok(),
        "LaunchLab buy candidate should pass native validator: {:?}",
        val_buy
    );

    // Tampered buy floor rejected
    let mut bad_buy = buy_cand.clone();
    bad_buy.minimum_output_atomic = buy_cand.minimum_output_atomic.saturating_add(1_000_000);
    assert!(
        validate(&bad_buy).is_err()
    );

    // 1b. LaunchLab buy with missing WSOL wrap or mismatched wrap amount is rejected
    let buy_tx_bytes = STANDARD.decode(&buy_cand.unsigned_tx_base64).unwrap();
    let buy_tx: solana_sdk::transaction::VersionedTransaction =
        bincode::deserialize(&buy_tx_bytes).unwrap();
    let static_keys = buy_tx.message.static_account_keys().to_vec();
    let mut no_wrap_msg = match &buy_tx.message {
        solana_sdk::message::VersionedMessage::V0(m) => m.clone(),
        _ => panic!("expected v0"),
    };
    for ix in &mut no_wrap_msg.instructions {
        let prog = static_keys[ix.program_id_index as usize];
        if prog == solana_sdk::system_program::id() && ix.data.len() >= 12 {
            let to = static_keys[ix.accounts[1] as usize];
            if to != shared_types::fee::CONFIGURED_PLATFORM_TREASURY {
                ix.data[4..12].copy_from_slice(&1u64.to_le_bytes());
            }
        }
    }
    let mut bad_wrap_cand = buy_cand.clone();
    let bad_wrap_tx = solana_sdk::transaction::VersionedTransaction {
        signatures: buy_tx.signatures.clone(),
        message: solana_sdk::message::VersionedMessage::V0(no_wrap_msg),
    };
    bad_wrap_cand.unsigned_tx_base64 = STANDARD.encode(bincode::serialize(&bad_wrap_tx).unwrap());
    assert!(
        validate(&bad_wrap_cand).is_err(),
        "Mismatched WSOL wrap amount must be rejected"
    );

    let mut missing_sync_msg = match &buy_tx.message {
        solana_sdk::message::VersionedMessage::V0(m) => m.clone(),
        _ => panic!("expected v0"),
    };
    missing_sync_msg.instructions.retain(|ix| {
        let program = static_keys[ix.program_id_index as usize];
        !(program == spl_token::id() && ix.data.as_slice() == [17])
    });
    let mut missing_sync_candidate = buy_cand.clone();
    let missing_sync_tx = solana_sdk::transaction::VersionedTransaction {
        signatures: buy_tx.signatures.clone(),
        message: solana_sdk::message::VersionedMessage::V0(missing_sync_msg),
    };
    missing_sync_candidate.unsigned_tx_base64 =
        STANDARD.encode(bincode::serialize(&missing_sync_tx).unwrap());
    assert!(validate(&missing_sync_candidate).is_err(), "LaunchLab buy without SyncNative must fail");

    // 1c. Non-zero share_fee_rate or aliased creator_fee_vault (account 17) is rejected
    let mut bad_ll_msg = match &buy_tx.message {
        solana_sdk::message::VersionedMessage::V0(m) => m.clone(),
        _ => panic!("expected v0"),
    };
    for ix in &mut bad_ll_msg.instructions {
        let prog = static_keys[ix.program_id_index as usize];
        if prog == LAUNCHLAB_PROGRAM && ix.data.len() >= 32 {
            ix.data[24..32].copy_from_slice(&100u64.to_le_bytes());
        }
    }
    let mut bad_share_cand = buy_cand.clone();
    let bad_share_tx = solana_sdk::transaction::VersionedTransaction {
        signatures: buy_tx.signatures.clone(),
        message: solana_sdk::message::VersionedMessage::V0(bad_ll_msg),
    };
    bad_share_cand.unsigned_tx_base64 = STANDARD.encode(bincode::serialize(&bad_share_tx).unwrap());
    assert!(
        validate(&bad_share_cand).is_err(),
        "Non-zero share_fee_rate must be rejected"
    );

    let mut bad_creator_msg = match &buy_tx.message {
        solana_sdk::message::VersionedMessage::V0(m) => m.clone(),
        _ => panic!("expected v0"),
    };
    for ix in &mut bad_creator_msg.instructions {
        let prog = static_keys[ix.program_id_index as usize];
        if prog == LAUNCHLAB_PROGRAM && ix.accounts.len() >= 18 {
            ix.accounts[17] = ix.accounts[16];
        }
    }
    let mut bad_creator_cand = buy_cand.clone();
    let bad_creator_tx = solana_sdk::transaction::VersionedTransaction {
        signatures: buy_tx.signatures.clone(),
        message: solana_sdk::message::VersionedMessage::V0(bad_creator_msg),
    };
    bad_creator_cand.unsigned_tx_base64 =
        STANDARD.encode(bincode::serialize(&bad_creator_tx).unwrap());
    assert!(
        validate(&bad_creator_cand).is_err(),
        "Aliased creator_fee_vault must be rejected"
    );

    let mut wrong_creator_msg = match &buy_tx.message {
        solana_sdk::message::VersionedMessage::V0(m) => m.clone(),
        _ => panic!("expected v0"),
    };
    for ix in &mut wrong_creator_msg.instructions {
        if static_keys[ix.program_id_index as usize] == LAUNCHLAB_PROGRAM {
            ix.accounts[17] = 0; // signer account is not the canonical creator fee vault
        }
    }
    let mut wrong_creator_candidate = buy_cand.clone();
    let wrong_creator_tx = solana_sdk::transaction::VersionedTransaction {
        signatures: buy_tx.signatures.clone(),
        message: solana_sdk::message::VersionedMessage::V0(wrong_creator_msg),
    };
    wrong_creator_candidate.unsigned_tx_base64 =
        STANDARD.encode(bincode::serialize(&wrong_creator_tx).unwrap());
    assert!(validate(&wrong_creator_candidate).is_err(), "Non-canonical creator fee vault must fail");

    // 1d. Adverse quote below expected_minimum_output_atomic is rejected (400 Bad Request)
    let mut adverse_buy_req = buy_req.clone();
    adverse_buy_req.expected_minimum_output_atomic = u64::MAX;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/swap/prepare")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&adverse_buy_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2. Prepare LaunchLab SELL candidate
    let sell_req = PrepareSwapRequest {
        wallet_pubkey: wallet.to_string(),
        side: TradeSide::Sell,
        selected_route_source: "launchlab".to_string(),
        venue: "Raydium LaunchLab".to_string(),
        pool_address: None,
        input_mint: base_mint.to_string(),
        output_mint: WSOL_MINT.to_string(),
        input_amount_atomic: 10_000_000_000_000,
        slippage_bps: 100,
        expected_minimum_output_atomic: 1,
        fee_tier: Some(FeeTier::Default),
        quoted_at_unix_ms: now_ms,
        state_slot: Some(100),
        priority_fee_micro_lamports: None,
        jito_tip_lamports: Some("10000".to_string()),
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/swap/prepare")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&sell_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let sell_cand: PreparedSwapCandidate = serde_json::from_slice(&body_bytes).unwrap();
    let val_sell = validate(&sell_cand);
    assert!(
        val_sell.is_ok(),
        "LaunchLab sell candidate should pass native validator: {:?}",
        val_sell
    );

    // 2b. Adverse sell quote below expected_minimum_output_atomic is rejected (400 Bad Request)
    let mut adverse_sell_req = sell_req.clone();
    adverse_sell_req.expected_minimum_output_atomic = u64::MAX;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/swap/prepare")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&adverse_sell_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 3. Graduated pool (status = 2) fails closed
    pool_status.store(2, Ordering::SeqCst);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/swap/prepare")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&buy_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::OK);

    // 4. Active TransferHook extension fails closed
    pool_status.store(0, Ordering::SeqCst);
    enable_hook.store(true, Ordering::SeqCst);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/swap/prepare")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&buy_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::OK);
}
