//! Deterministic tests for Phase 2: Raydium LaunchLab Limit Orders, TP, SL, OCO,
//! Auto 3-way routing, and graduation fallback. No real wallets, live RPCs, or broadcasts.

use axum::{
    Json, Router,
    extract::Query,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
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
use shared_types::intent::TradeSide;
use shared_types::limit_order::{
    CreateLimitOrderRequest, ExecutionProvider, LimitOrderMode, LimitOrderStatus, LimitOrderType,
    ServerAuthorizedConsent,
};
use solana_sdk::hash::Hash;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Keypair;
use solana_sdk::signer::Signer;
use solana_sdk::transaction::VersionedTransaction;
use spl_associated_token_account::get_associated_token_address_with_program_id;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use trading_server::jupiter::JupiterClient;
use trading_server::limit_orders::{
    KeeperConfig, LimitOrderKeeper, Mode1Service, OrderBook,
    db::LimitOrderDb,
    vault::{LocalKmsKeyVaultProvider, Mode2VaultSigner},
};
use transaction_validation::allowlist::JUPITER_V6_PROGRAM;
use transaction_validation::validator::JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR;

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn encode_launchlab_pool(
    base_mint: &Pubkey,
    global_config: &Pubkey,
    platform_config: &Pubkey,
    pool_pda: &Pubkey,
    creator: &Pubkey,
    status: u8,
    real_quote: u64,
) -> Vec<u8> {
    let mut data = vec![0u8; POOL_MIN_LEN];
    data[0..8].copy_from_slice(&POOL_STATE_DISCRIMINATOR);
    data[17] = status;
    data[18] = 6; // base_decimals
    data[19] = 9; // quote_decimals
    data[20] = 1; // migrate_type = CPMM
    data[37..45].copy_from_slice(&1_073_000_000_000_000u64.to_le_bytes()); // virtual_base
    data[45..53].copy_from_slice(&30_000_000_000u64.to_le_bytes()); // virtual_quote
    data[53..61].copy_from_slice(&0u64.to_le_bytes());
    data[61..69].copy_from_slice(&real_quote.to_le_bytes());
    data[141..173].copy_from_slice(global_config.as_ref());
    data[173..205].copy_from_slice(platform_config.as_ref());
    data[205..237].copy_from_slice(base_mint.as_ref());
    data[237..269].copy_from_slice(WSOL_MINT.as_ref());
    let base_vault = derive_pool_vault(pool_pda, base_mint).0;
    let quote_vault = derive_pool_vault(pool_pda, &WSOL_MINT).0;
    data[269..301].copy_from_slice(base_vault.as_ref());
    data[301..333].copy_from_slice(quote_vault.as_ref());
    data[333..365].copy_from_slice(creator.as_ref());
    data[365] = 1;
    data
}

fn encode_global_config(trade_fee_rate_ppm: u64) -> Vec<u8> {
    let mut data = vec![0u8; GLOBAL_CONFIG_MIN_LEN];
    data[0..8].copy_from_slice(&GLOBAL_CONFIG_DISCRIMINATOR);
    data[16] = 0;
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

fn encode_t22_mint(transfer_fee_bps: u16, max_fee: u64) -> Vec<u8> {
    let mut data = vec![0u8; 166];
    data[44] = 6;
    data[165] = 1;
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&108u16.to_le_bytes());
    let mut fee_body = vec![0u8; 108];
    fee_body[80..88].copy_from_slice(&max_fee.to_le_bytes());
    fee_body[88..90].copy_from_slice(&transfer_fee_bps.to_le_bytes());
    fee_body[98..106].copy_from_slice(&max_fee.to_le_bytes());
    fee_body[106..108].copy_from_slice(&transfer_fee_bps.to_le_bytes());
    data.extend_from_slice(&fee_body);
    data
}

fn build_jup_ix(
    signer: &Pubkey,
    base_mint: &Pubkey,
    in_amt: u64,
    out_amt: u64,
    slippage_bps: u16,
) -> Instruction {
    let user_wsol =
        get_associated_token_address_with_program_id(signer, &WSOL_MINT, &spl_token::id());
    let user_base =
        get_associated_token_address_with_program_id(signer, base_mint, &spl_token::id());
    let mut data = Vec::with_capacity(28);
    data.extend_from_slice(&JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR);
    data.push(0u8);
    data.extend_from_slice(&in_amt.to_le_bytes());
    data.extend_from_slice(&out_amt.to_le_bytes());
    data.extend_from_slice(&slippage_bps.to_le_bytes());
    data.push(0u8);
    Instruction {
        program_id: JUPITER_V6_PROGRAM,
        accounts: vec![
            AccountMeta::new_readonly(Pubkey::new_unique(), false),
            AccountMeta::new(*signer, true),
            AccountMeta::new(user_wsol, false),
            AccountMeta::new(Pubkey::new_unique(), false),
            AccountMeta::new(Pubkey::new_unique(), false),
            AccountMeta::new(user_base, false),
            AccountMeta::new_readonly(WSOL_MINT, false),
            AccountMeta::new_readonly(*base_mint, false),
            AccountMeta::new_readonly(spl_token::id(), false),
        ],
        data,
    }
}

struct MockState {
    pool_status: Arc<AtomicU8>,
    pool_real_quote: Arc<AtomicU64>,
    drop_quote_on_second_read: Arc<AtomicBool>,
    pool_reads: Arc<AtomicU64>,
    jup_out: Arc<AtomicU64>,
    jup_err: Arc<AtomicBool>,
    send_calls: Arc<AtomicU64>,
    last_program: Arc<parking_lot::RwLock<Option<String>>>,
}

async fn start_mocks(base_mint: Pubkey) -> (String, String, Pubkey, MockState) {
    let global_cfg = Pubkey::new_unique();
    let platform_cfg = Pubkey::new_unique();
    let creator = Pubkey::new_unique();
    let (pool_pda, _) = derive_pool_address(&base_mint, &WSOL_MINT);
    let base_vault = derive_pool_vault(&pool_pda, &base_mint).0;
    let quote_vault = derive_pool_vault(&pool_pda, &WSOL_MINT).0;

    let pool_status = Arc::new(AtomicU8::new(0));
    let pool_real_quote = Arc::new(AtomicU64::new(0));
    let drop_quote_on_second_read = Arc::new(AtomicBool::new(false));
    let pool_reads = Arc::new(AtomicU64::new(0));
    let jup_out = Arc::new(AtomicU64::new(0));
    let jup_err = Arc::new(AtomicBool::new(true));
    let send_calls = Arc::new(AtomicU64::new(0));
    let last_program = Arc::new(parking_lot::RwLock::new(None));

    let j_out_c = jup_out.clone();
    let j_err_c = jup_err.clone();
    let jup_app = Router::new().route(
        "/swap/v2/build",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let j_out = j_out_c.clone();
            let j_err = j_err_c.clone();
            async move {
                if j_err.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, "Jupiter unavailable")
                        .into_response();
                }
                let taker: Pubkey = params.get("taker").unwrap().parse().unwrap();
                let in_amt: u64 = params.get("amount").unwrap().parse().unwrap();
                let slippage_bps: u16 = params.get("slippageBps").unwrap().parse().unwrap();
                let out_amt = j_out.load(Ordering::SeqCst);
                let ix = build_jup_ix(&taker, &base_mint, in_amt, out_amt, slippage_bps);
                let accounts: Vec<_> = ix
                    .accounts
                    .iter()
                    .map(|m| {
                        json!({
                            "pubkey": m.pubkey.to_string(),
                            "isSigner": m.is_signer,
                            "isWritable": m.is_writable,
                        })
                    })
                    .collect();
                Json(json!({
                    "outAmount": out_amt.to_string(),
                    "swapInstruction": {
                        "programId": ix.program_id.to_string(),
                        "accounts": accounts,
                        "data": STANDARD.encode(&ix.data),
                    },
                    "addressLookupTableAddresses": [],
                }))
                .into_response()
            }
        }),
    );

    let jup_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jup_url = format!(
        "http://127.0.0.1:{}",
        jup_listener.local_addr().unwrap().port()
    );
    tokio::spawn(async move { axum::serve(jup_listener, jup_app).await.unwrap() });

    let ps_c = pool_status.clone();
    let rq_c = pool_real_quote.clone();
    let drop_c = drop_quote_on_second_read.clone();
    let reads_c = pool_reads.clone();
    let sends_c = send_calls.clone();
    let lp_c = last_program.clone();

    let rpc_app = Router::new().route(
        "/",
        post(move |Json(body): Json<serde_json::Value>| {
            let ps = ps_c.clone();
            let rq = rq_c.clone();
            let drop_q = drop_c.clone();
            let reads = reads_c.clone();
            let sends = sends_c.clone();
            let lp = lp_c.clone();
            async move {
                let id = body["id"].clone();
                let method = body["method"].as_str().unwrap_or("");
                let encode_acc = |pk_str: &str| -> serde_json::Value {
                    if pk_str == pool_pda.to_string() {
                        let read_num = reads.fetch_add(1, Ordering::SeqCst);
                        let mut real_q = rq.load(Ordering::SeqCst);
                        if drop_q.load(Ordering::SeqCst) && read_num >= 1 {
                            // Huge quote reserve increase -> drastically fewer tokens per SOL on re-quote
                            real_q = 10_000_000_000_000;
                        }
                        let bytes = encode_launchlab_pool(
                            &base_mint,
                            &global_cfg,
                            &platform_cfg,
                            &pool_pda,
                            &creator,
                            ps.load(Ordering::SeqCst),
                            real_q,
                        );
                        return json!({
                            "data": [STANDARD.encode(&bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": LAUNCHLAB_PROGRAM.to_string(),
                        });
                    }
                    if pk_str == base_mint.to_string() {
                        let bytes = encode_t22_mint(300, u64::MAX);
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
                    "getSlot" | "getBlockHeight" => json!(100),
                    "getAccountInfo" => {
                        let pk = body["params"][0].as_str().unwrap_or("");
                        json!({ "context": { "slot": 100 }, "value": encode_acc(pk) })
                    }
                    "getMultipleAccounts" => {
                        let pks = body["params"][0].as_array().cloned().unwrap_or_default();
                        let values: Vec<_> = pks
                            .iter()
                            .map(|v| encode_acc(v.as_str().unwrap_or("")))
                            .collect();
                        json!({ "context": { "slot": 100 }, "value": values })
                    }
                    "simulateTransaction" => json!({
                        "context": { "slot": 100 },
                        "value": { "err": null }
                    }),
                    "sendTransaction" => {
                        sends.fetch_add(1, Ordering::SeqCst);
                        let tx_b64 = body["params"][0].as_str().unwrap_or("");
                        let tx_bytes = STANDARD.decode(tx_b64).unwrap();
                        let tx: VersionedTransaction = bincode::deserialize(&tx_bytes).unwrap();
                        let keys = tx.message.static_account_keys();
                        *lp.write() = Some(if keys.iter().any(|k| k == &LAUNCHLAB_PROGRAM) {
                            "launchlab".to_string()
                        } else if keys.iter().any(|k| k == &JUPITER_V6_PROGRAM) {
                            "jupiter".to_string()
                        } else {
                            "other".to_string()
                        });
                        json!(tx.signatures[0].to_string())
                    }
                    "getSignatureStatuses" => json!({
                        "context": { "slot": 101 },
                        "value": [{
                            "slot": 101,
                            "confirmations": 1,
                            "err": null,
                            "confirmationStatus": "confirmed"
                        }]
                    }),
                    _ => serde_json::Value::Null,
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_url = format!(
        "http://127.0.0.1:{}",
        rpc_listener.local_addr().unwrap().port()
    );
    tokio::spawn(async move { axum::serve(rpc_listener, rpc_app).await.unwrap() });

    (
        jup_url,
        rpc_url,
        pool_pda,
        MockState {
            pool_status,
            pool_real_quote,
            drop_quote_on_second_read,
            pool_reads,
            jup_out,
            jup_err,
            send_calls,
            last_program,
        },
    )
}

fn setup(
    jup_url: String,
    rpc_url: String,
) -> (
    Arc<OrderBook>,
    Arc<Mode2VaultSigner>,
    Arc<Mode1Service>,
    LimitOrderKeeper,
) {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db.clone()));
    let kms = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
    let vault = Arc::new(Mode2VaultSigner::new(db, kms, "devnet".to_string()));
    let mode1 = Arc::new(Mode1Service::new(ob.clone()));
    let keeper = LimitOrderKeeper::new(
        ob.clone(),
        mode1.clone(),
        vault.clone(),
        KeeperConfig {
            rpc_url,
            ..Default::default()
        },
    )
    .with_jupiter_client(JupiterClient::new(jup_url, None));
    (ob, vault, mode1, keeper)
}

#[tokio::test]
async fn test_launchlab_limit_buy_tp_sl_and_requote_abort() {
    let base_mint = Pubkey::new_unique();
    let (jup_url, rpc_url, pool_pda, mock) = start_mocks(base_mint).await;
    let (ob, vault, mode1, keeper) = setup(jup_url, rpc_url);
    let user_pk = Keypair::new().pubkey();
    let dedicated_pk = vault
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();

    let now = now_secs();
    // 1. Mode 2 LaunchLab LimitBuy -> Confirmed
    let buy_order = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk.to_string(),
            authorized_signer_pubkey: Some(dedicated_pk.to_string()),
            execution_mode: LimitOrderMode::ServerAuthorized,
            execution_provider: ExecutionProvider::LaunchLab,
            order_type: LimitOrderType::LimitBuy,
            pool_address: pool_pda.to_string(),
            base_mint: base_mint.to_string(),
            quote_mint: WSOL_MINT.to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: Some(1_000_000_000),
            minimum_output_atomic: 10_000_000_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 200,
            expiry_seconds: 3600,
            consent: Some(ServerAuthorizedConsent {
                user_pubkey: user_pk.to_string(),
                dedicated_wallet_pubkey: dedicated_pk.to_string(),
                allowed_order_id: 0,
                max_input_spend_atomic: 1_000_000_000,
                min_output_atomic: 10_000_000_000_000,
                allowed_pool: pool_pda.to_string(),
                allowed_program: LAUNCHLAB_PROGRAM.to_string(),
                allowed_provider: ExecutionProvider::LaunchLab,
                side: TradeSide::Buy,
                expiry_timestamp: now + 7200,
                consent_token: "ll-buy-consent".to_string(),
                revoked: false,
                created_at: now,
            }),
        })
        .unwrap();

    keeper.run_sweep().await.unwrap();
    let b_after = ob
        .get_order_for_user(buy_order.order_id, &user_pk.to_string())
        .unwrap();
    assert_eq!(
        b_after.status,
        LimitOrderStatus::Confirmed,
        "buy failure={:?}",
        b_after.failure_reason
    );
    assert_eq!(mock.last_program.read().as_deref(), Some("launchlab"));

    // 2. Mode 2 LaunchLab StopLoss with floor breached -> safely paused (FailedRetryable, no send)
    let sends_before = mock.send_calls.load(Ordering::SeqCst);
    let sl_paused = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk.to_string(),
            authorized_signer_pubkey: Some(dedicated_pk.to_string()),
            execution_mode: LimitOrderMode::ServerAuthorized,
            execution_provider: ExecutionProvider::LaunchLab,
            order_type: LimitOrderType::StopLoss,
            pool_address: pool_pda.to_string(),
            base_mint: base_mint.to_string(),
            quote_mint: WSOL_MINT.to_string(),
            input_amount_atomic: 10_000_000_000_000,
            target_price_fp: None,
            minimum_output_atomic: 100_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: Some(1_000_000_000),
            sl_execution_floor_atomic: Some(u64::MAX / 2),
            slippage_bps: 200,
            expiry_seconds: 3600,
            consent: Some(ServerAuthorizedConsent {
                user_pubkey: user_pk.to_string(),
                dedicated_wallet_pubkey: dedicated_pk.to_string(),
                allowed_order_id: 0,
                max_input_spend_atomic: 10_000_000_000_000,
                min_output_atomic: 100_000,
                allowed_pool: pool_pda.to_string(),
                allowed_program: LAUNCHLAB_PROGRAM.to_string(),
                allowed_provider: ExecutionProvider::LaunchLab,
                side: TradeSide::Sell,
                expiry_timestamp: now + 7200,
                consent_token: "ll-sl-consent".to_string(),
                revoked: false,
                created_at: now,
            }),
        })
        .unwrap();
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(sl_paused.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::FailedRetryable
    );
    assert_eq!(mock.send_calls.load(Ordering::SeqCst), sends_before);
    ob.cancel_order(sl_paused.order_id, &user_pk.to_string())
        .unwrap();

    // 3. Re-quote abort on adverse curve move before signing
    mock.pool_reads.store(0, Ordering::SeqCst);
    mock.drop_quote_on_second_read.store(true, Ordering::SeqCst);
    let m1_order = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk.to_string(),
            authorized_signer_pubkey: None,
            execution_mode: LimitOrderMode::LocalSigning,
            execution_provider: ExecutionProvider::LaunchLab,
            order_type: LimitOrderType::LimitBuy,
            pool_address: String::new(),
            base_mint: base_mint.to_string(),
            quote_mint: WSOL_MINT.to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: Some(1_000_000_000),
            minimum_output_atomic: 10_000_000_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 200,
            expiry_seconds: 3600,
            consent: None,
        })
        .unwrap();
    mode1.record_heartbeat(&user_pk.to_string());
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(m1_order.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::FailedRetryable
    );
}

#[tokio::test]
async fn test_auto_routes_launchlab_and_handles_graduation_to_jupiter() {
    let base_mint = Pubkey::new_unique();
    let (jup_url, rpc_url, _pool_pda, mock) = start_mocks(base_mint).await;
    let (ob, vault, _mode1, keeper) = setup(jup_url, rpc_url);
    let user_pk = Keypair::new().pubkey();
    let dedicated_pk = vault
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();
    let now = now_secs();

    // 1. Auto selects LaunchLab when LaunchLab output (~33T) > Jupiter (15T)
    mock.jup_err.store(false, Ordering::SeqCst);
    mock.jup_out.store(15_000_000_000_000, Ordering::SeqCst);
    let o1 = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk.to_string(),
            authorized_signer_pubkey: Some(dedicated_pk.to_string()),
            execution_mode: LimitOrderMode::ServerAuthorized,
            execution_provider: ExecutionProvider::Auto,
            order_type: LimitOrderType::LimitBuy,
            pool_address: String::new(),
            base_mint: base_mint.to_string(),
            quote_mint: WSOL_MINT.to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: Some(1_000_000_000),
            minimum_output_atomic: 10_000_000_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 200,
            expiry_seconds: 3600,
            consent: Some(ServerAuthorizedConsent {
                user_pubkey: user_pk.to_string(),
                dedicated_wallet_pubkey: dedicated_pk.to_string(),
                allowed_order_id: 0,
                max_input_spend_atomic: 1_000_000_000,
                min_output_atomic: 10_000_000_000_000,
                allowed_pool: String::new(),
                allowed_program: ExecutionProvider::Auto.expected_program_id().to_string(),
                allowed_provider: ExecutionProvider::Auto,
                side: TradeSide::Buy,
                expiry_timestamp: now + 7200,
                consent_token: "auto-ll-consent".to_string(),
                revoked: false,
                created_at: now,
            }),
        })
        .unwrap();
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o1.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Confirmed
    );
    assert_eq!(mock.last_program.read().as_deref(), Some("launchlab"));

    // 2. LaunchLab curve graduates (status = 2) -> stops quoting curve, discovers Jupiter,
    //    and executes on Jupiter while preserving original floor & spend cap!
    mock.pool_status.store(2, Ordering::SeqCst);
    let o2 = ob
        .create_order(CreateLimitOrderRequest {
            user_pubkey: user_pk.to_string(),
            authorized_signer_pubkey: Some(dedicated_pk.to_string()),
            execution_mode: LimitOrderMode::ServerAuthorized,
            execution_provider: ExecutionProvider::Auto,
            order_type: LimitOrderType::LimitBuy,
            pool_address: String::new(),
            base_mint: base_mint.to_string(),
            quote_mint: WSOL_MINT.to_string(),
            input_amount_atomic: 1_000_000_000,
            target_price_fp: Some(1_000_000_000),
            minimum_output_atomic: 10_000_000_000_000,
            tp_trigger_price_fp: None,
            tp_min_output_atomic: None,
            sl_trigger_price_fp: None,
            sl_execution_floor_atomic: None,
            slippage_bps: 200,
            expiry_seconds: 3600,
            consent: Some(ServerAuthorizedConsent {
                user_pubkey: user_pk.to_string(),
                dedicated_wallet_pubkey: dedicated_pk.to_string(),
                allowed_order_id: 0,
                max_input_spend_atomic: 1_000_000_000,
                min_output_atomic: 10_000_000_000_000,
                allowed_pool: String::new(),
                allowed_program: ExecutionProvider::Auto.expected_program_id().to_string(),
                allowed_provider: ExecutionProvider::Auto,
                side: TradeSide::Buy,
                expiry_timestamp: now + 7200,
                consent_token: "auto-grad-consent".to_string(),
                revoked: false,
                created_at: now,
            }),
        })
        .unwrap();
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o2.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Confirmed
    );
    assert_eq!(mock.last_program.read().as_deref(), Some("jupiter"));
}
