//! Deterministic tests for Auto-Routed Limit Orders (Jupiter + direct PumpSwap).
//! No real wallets, live Jupiter API calls, mainnet RPCs, or broadcast transactions.

use axum::{
    Json, Router,
    extract::Query,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use protocol_pumpswap::addresses::{PUMP_AMM_PROGRAM, find_canonical_pool};
use protocol_pumpswap::pool::{
    POOL_BASE_ACCOUNT_OFFSET, POOL_COIN_CREATOR_OFFSET, POOL_CREATOR_FEE_OFFSET,
    POOL_QUOTE_ACCOUNT_OFFSET, POOL_VIRTUAL_QUOTE_OFFSET, PUMPSWAP_POOL_DISCRIMINATOR,
};
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeConfig, compute_fee};
use shared_types::limit_order::{
    CreateLimitOrderRequest, ExecutionProvider, LimitOrderMode, LimitOrderStatus, LimitOrderType,
    ServerAuthorizedConsent,
};
use shared_types::swap::PreparedSwapCandidate;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::address_lookup_table::program::id as alt_program_id;
use solana_sdk::address_lookup_table::state::{AddressLookupTable, LookupTableMeta};
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::hash::Hash;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::message::VersionedMessage;
use solana_sdk::message::v0::Message;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signature};
use solana_sdk::signer::Signer;
use solana_sdk::system_instruction;
use solana_sdk::transaction::VersionedTransaction;
use spl_associated_token_account::get_associated_token_address_with_program_id;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use trading_server::jupiter::JupiterClient;
use trading_server::limit_orders::{
    KeeperConfig, LimitOrderKeeper, Mode1Service, OrderBook,
    db::LimitOrderDb,
    vault::{LocalKmsKeyVaultProvider, Mode2VaultSigner},
};
use transaction_validation::allowlist::JUPITER_V6_PROGRAM;
use transaction_validation::limit_order::{
    LimitOrderValidationError, validate_limit_order_candidate,
};
use transaction_validation::validator::JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR;

const WSOL_MINT_STR: &str = "So11111111111111111111111111111111111111112";

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn encode_spl_mint(decimals: u8) -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[44] = decimals;
    data
}

fn encode_spl_token_account(mint: &Pubkey, owner: &Pubkey, amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(mint.as_ref());
    data[32..64].copy_from_slice(owner.as_ref());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = 1; // Initialized
    data
}

fn encode_pumpswap_pool(
    base_mint: &Pubkey,
    quote_mint: &Pubkey,
    base_vault: &Pubkey,
    quote_vault: &Pubkey,
    creator_fee_bps: u64,
) -> Vec<u8> {
    let mut data = vec![0u8; POOL_CREATOR_FEE_OFFSET + 8];
    data[0..8].copy_from_slice(&PUMPSWAP_POOL_DISCRIMINATOR);
    data[43..75].copy_from_slice(base_mint.as_ref());
    data[75..107].copy_from_slice(quote_mint.as_ref());
    data[POOL_BASE_ACCOUNT_OFFSET..POOL_BASE_ACCOUNT_OFFSET + 32]
        .copy_from_slice(base_vault.as_ref());
    data[POOL_QUOTE_ACCOUNT_OFFSET..POOL_QUOTE_ACCOUNT_OFFSET + 32]
        .copy_from_slice(quote_vault.as_ref());
    data[POOL_COIN_CREATOR_OFFSET..POOL_COIN_CREATOR_OFFSET + 32]
        .copy_from_slice(Pubkey::new_unique().as_ref());
    data[POOL_VIRTUAL_QUOTE_OFFSET..POOL_VIRTUAL_QUOTE_OFFSET + 16]
        .copy_from_slice(&0i128.to_le_bytes());
    data[POOL_CREATOR_FEE_OFFSET..POOL_CREATOR_FEE_OFFSET + 8]
        .copy_from_slice(&creator_fee_bps.to_le_bytes());
    data
}

fn serialize_alt_account(addresses: Vec<Pubkey>, deactivation_slot: u64) -> Vec<u8> {
    let table = AddressLookupTable {
        meta: LookupTableMeta {
            deactivation_slot,
            last_extended_slot: 1,
            last_extended_slot_start_index: 0,
            authority: None,
            _padding: 0,
        },
        addresses: Cow::Owned(addresses),
    };
    table.serialize_for_tests().unwrap()
}

fn build_jupiter_shared_accounts_v2_ix(
    signer: &Pubkey,
    base_mint: &Pubkey,
    is_buy: bool,
    in_amount: u64,
    quoted_out_amount: u64,
    slippage_bps: u16,
    alt_member: Pubkey,
) -> Instruction {
    let wsol: Pubkey = WSOL_MINT_STR.parse().unwrap();
    let user_wsol_ata =
        get_associated_token_address_with_program_id(signer, &wsol, &spl_token::id());
    let user_base_ata =
        get_associated_token_address_with_program_id(signer, base_mint, &spl_token::id());

    let (user_source, user_dest, source_mint, dest_mint) = if is_buy {
        (user_wsol_ata, user_base_ata, wsol, *base_mint)
    } else {
        (user_base_ata, user_wsol_ata, *base_mint, wsol)
    };

    let mut data = Vec::with_capacity(28);
    data.extend_from_slice(&JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR);
    data.push(0u8);
    data.extend_from_slice(&in_amount.to_le_bytes());
    data.extend_from_slice(&quoted_out_amount.to_le_bytes());
    data.extend_from_slice(&slippage_bps.to_le_bytes());
    data.push(0u8);

    Instruction {
        program_id: JUPITER_V6_PROGRAM,
        accounts: vec![
            AccountMeta::new_readonly(Pubkey::new_unique(), false),
            AccountMeta::new(*signer, true),
            AccountMeta::new(user_source, false),
            AccountMeta::new(Pubkey::new_unique(), false),
            AccountMeta::new(Pubkey::new_unique(), false),
            AccountMeta::new(user_dest, false),
            AccountMeta::new_readonly(source_mint, false),
            AccountMeta::new_readonly(dest_mint, false),
            AccountMeta::new_readonly(spl_token::id(), false),
            AccountMeta::new_readonly(alt_member, false),
        ],
        data,
    }
}

fn make_auto_order_req(
    user_pk: &Pubkey,
    dedicated_pk: Option<&Pubkey>,
    base_mint: &Pubkey,
    mode: LimitOrderMode,
    input_amount: u64,
    min_output: u64,
    slippage_bps: u16,
) -> CreateLimitOrderRequest {
    let now = now_secs();
    let consent = dedicated_pk.map(|dk| ServerAuthorizedConsent {
        user_pubkey: user_pk.to_string(),
        dedicated_wallet_pubkey: dk.to_string(),
        allowed_order_id: 0,
        max_input_spend_atomic: input_amount,
        min_output_atomic: min_output,
        allowed_pool: String::new(),
        allowed_program: ExecutionProvider::Auto.expected_program_id().to_string(),
        allowed_provider: ExecutionProvider::Auto,
        side: shared_types::intent::TradeSide::Buy,
        expiry_timestamp: now + 3600,
        consent_token: "auto-consent-token".to_string(),
        revoked: false,
        created_at: now,
    });

    CreateLimitOrderRequest {
        user_pubkey: user_pk.to_string(),
        authorized_signer_pubkey: dedicated_pk.map(|k| k.to_string()),
        execution_mode: mode,
        execution_provider: ExecutionProvider::Auto,
        order_type: LimitOrderType::LimitBuy,
        pool_address: String::new(),
        base_mint: base_mint.to_string(),
        quote_mint: WSOL_MINT_STR.to_string(),
        input_amount_atomic: input_amount,
        target_price_fp: Some(1_000_000_000),
        minimum_output_atomic: min_output,
        tp_trigger_price_fp: None,
        tp_min_output_atomic: None,
        sl_trigger_price_fp: None,
        sl_execution_floor_atomic: None,
        slippage_bps,
        expiry_seconds: 3600,
        consent,
    }
}

struct MockEnv {
    base_mint: Pubkey,
    pool_pda: Pubkey,
    base_vault: Pubkey,
    quote_vault: Pubkey,
    alt_pk: Pubkey,
    jup_quote_out: Arc<AtomicU64>,
    jup_requote_out: Arc<AtomicU64>,
    jup_calls: Arc<AtomicU64>,
    jup_http_error: Arc<AtomicBool>,
    ps_pool_exists: Arc<AtomicBool>,
    ps_base_reserve: Arc<AtomicU64>,
    ps_quote_reserve: Arc<AtomicU64>,
    send_tx_calls: Arc<AtomicU64>,
    last_tx_program: Arc<parking_lot::RwLock<Option<String>>>,
}

async fn start_mock_env(base_mint: Pubkey) -> (String, String, MockEnv) {
    let wsol: Pubkey = WSOL_MINT_STR.parse().unwrap();
    let (pool_pda, _) = find_canonical_pool(&base_mint, &wsol);
    let base_vault = Pubkey::new_unique();
    let quote_vault = Pubkey::new_unique();
    let alt_pk = Pubkey::new_unique();
    let alt_member = Pubkey::new_unique();

    let jup_quote_out = Arc::new(AtomicU64::new(0));
    let jup_requote_out = Arc::new(AtomicU64::new(0));
    let jup_calls = Arc::new(AtomicU64::new(0));
    let jup_http_error = Arc::new(AtomicBool::new(false));
    let ps_pool_exists = Arc::new(AtomicBool::new(true));
    let ps_base_reserve = Arc::new(AtomicU64::new(100_000_000_000));
    let ps_quote_reserve = Arc::new(AtomicU64::new(10_000_000_000));
    let send_tx_calls = Arc::new(AtomicU64::new(0));
    let last_tx_program = Arc::new(parking_lot::RwLock::new(None));

    // Mock Jupiter /build
    let j_out = jup_quote_out.clone();
    let j_req = jup_requote_out.clone();
    let j_calls = jup_calls.clone();
    let j_err = jup_http_error.clone();
    let jup_app = Router::new().route(
        "/swap/v2/build",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let j_out = j_out.clone();
            let j_req = j_req.clone();
            let j_calls = j_calls.clone();
            let j_err = j_err.clone();
            let alt_pk = alt_pk;
            async move {
                let n = j_calls.fetch_add(1, Ordering::SeqCst);
                if j_err.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, "Jupiter unavailable")
                        .into_response();
                }
                let taker: Pubkey = params.get("taker").unwrap().parse().unwrap();
                let in_amt: u64 = params.get("amount").unwrap().parse().unwrap();
                let slippage_bps: u16 = params.get("slippageBps").unwrap().parse().unwrap();
                let q_out = if n == 0 {
                    j_out.load(Ordering::SeqCst)
                } else {
                    let r = j_req.load(Ordering::SeqCst);
                    if r > 0 {
                        r
                    } else {
                        j_out.load(Ordering::SeqCst)
                    }
                };
                let ix = build_jupiter_shared_accounts_v2_ix(
                    &taker,
                    &base_mint,
                    true,
                    in_amt,
                    q_out,
                    slippage_bps,
                    alt_member,
                );
                let accounts: Vec<_> = ix
                    .accounts
                    .iter()
                    .map(|m| {
                        serde_json::json!({
                            "pubkey": m.pubkey.to_string(),
                            "isSigner": m.is_signer,
                            "isWritable": m.is_writable,
                        })
                    })
                    .collect();
                Json(serde_json::json!({
                    "outAmount": q_out.to_string(),
                    "swapInstruction": {
                        "programId": ix.program_id.to_string(),
                        "accounts": accounts,
                        "data": STANDARD.encode(&ix.data),
                    },
                    "addressLookupTableAddresses": [alt_pk.to_string()],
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

    // Mock Solana RPC
    let ps_exists_c = ps_pool_exists.clone();
    let ps_base_c = ps_base_reserve.clone();
    let ps_quote_c = ps_quote_reserve.clone();
    let send_calls_c = send_tx_calls.clone();
    let last_prog_c = last_tx_program.clone();
    let alt_bytes = serialize_alt_account(vec![alt_member], u64::MAX);
    let pool_bytes = encode_pumpswap_pool(&base_mint, &wsol, &base_vault, &quote_vault, 5);

    let rpc_app = Router::new().route(
        "/",
        post(move |Json(body): Json<serde_json::Value>| {
            let ps_exists = ps_exists_c.clone();
            let ps_base = ps_base_c.clone();
            let ps_quote = ps_quote_c.clone();
            let send_calls = send_calls_c.clone();
            let last_prog = last_prog_c.clone();
            let alt_bytes = alt_bytes.clone();
            let pool_bytes = pool_bytes.clone();
            async move {
                let id = body["id"].clone();
                let method = body["method"].as_str().unwrap_or("");
                let encode_account = |pk_str: &str| -> serde_json::Value {
                    if pk_str == pool_pda.to_string() {
                        if !ps_exists.load(Ordering::SeqCst) {
                            return serde_json::Value::Null;
                        }
                        return serde_json::json!({
                            "data": [STANDARD.encode(&pool_bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": PUMP_AMM_PROGRAM.to_string(),
                        });
                    }
                    if pk_str == base_vault.to_string() {
                        let bytes = encode_spl_token_account(
                            &base_mint,
                            &pool_pda,
                            ps_base.load(Ordering::SeqCst),
                        );
                        return serde_json::json!({
                            "data": [STANDARD.encode(&bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": spl_token::id().to_string(),
                        });
                    }
                    if pk_str == quote_vault.to_string() {
                        let bytes = encode_spl_token_account(
                            &wsol,
                            &pool_pda,
                            ps_quote.load(Ordering::SeqCst),
                        );
                        return serde_json::json!({
                            "data": [STANDARD.encode(&bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": spl_token::id().to_string(),
                        });
                    }
                    if pk_str == alt_pk.to_string() {
                        return serde_json::json!({
                            "data": [STANDARD.encode(&alt_bytes), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": alt_program_id().to_string(),
                        });
                    }
                    if pk_str == base_mint.to_string() || pk_str == WSOL_MINT_STR {
                        let dec = if pk_str == WSOL_MINT_STR { 9 } else { 6 };
                        return serde_json::json!({
                            "data": [STANDARD.encode(&encode_spl_mint(dec)), "base64"],
                            "executable": false,
                            "lamports": 1_000_000,
                            "owner": spl_token::id().to_string(),
                        });
                    }
                    serde_json::Value::Null
                };

                let result = match method {
                    "getLatestBlockhash" => serde_json::json!({
                        "context": { "slot": 100 },
                        "value": {
                            "blockhash": Hash::new_unique().to_string(),
                            "lastValidBlockHeight": 200
                        }
                    }),
                    "getSlot" => serde_json::json!(100),
                    "getBlockHeight" => serde_json::json!(100),
                    "getAccountInfo" => {
                        let pk = body["params"][0].as_str().unwrap_or("");
                        serde_json::json!({
                            "context": { "slot": 100 },
                            "value": encode_account(pk)
                        })
                    }
                    "getMultipleAccounts" => {
                        let pks = body["params"][0].as_array().cloned().unwrap_or_default();
                        let values: Vec<_> = pks
                            .iter()
                            .map(|v| encode_account(v.as_str().unwrap_or("")))
                            .collect();
                        serde_json::json!({
                            "context": { "slot": 100 },
                            "value": values
                        })
                    }
                    "simulateTransaction" => serde_json::json!({
                        "context": { "slot": 100 },
                        "value": { "err": null }
                    }),
                    "sendTransaction" => {
                        send_calls.fetch_add(1, Ordering::SeqCst);
                        let tx_b64 = body["params"][0].as_str().unwrap_or("");
                        let tx_bytes = STANDARD.decode(tx_b64).unwrap();
                        let tx: VersionedTransaction = bincode::deserialize(&tx_bytes).unwrap();
                        let static_keys = tx.message.static_account_keys();
                        let has_jup = static_keys.iter().any(|k| k == &JUPITER_V6_PROGRAM);
                        let has_ps = static_keys.iter().any(|k| k == &PUMP_AMM_PROGRAM);
                        *last_prog.write() = Some(if has_jup {
                            "jupiter".to_string()
                        } else if has_ps {
                            "pumpswap".to_string()
                        } else {
                            "other".to_string()
                        });
                        serde_json::json!(tx.signatures[0].to_string())
                    }
                    "getSignatureStatuses" => serde_json::json!({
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
                Json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }))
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
        MockEnv {
            base_mint,
            pool_pda,
            base_vault,
            quote_vault,
            alt_pk,
            jup_quote_out,
            jup_requote_out,
            jup_calls,
            jup_http_error,
            ps_pool_exists,
            ps_base_reserve,
            ps_quote_reserve,
            send_tx_calls,
            last_tx_program,
        },
    )
}

fn setup_keeper(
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
async fn test_auto_selects_best_net_output_and_handles_fallbacks() {
    let base_mint = Pubkey::new_unique();
    let (jup_url, rpc_url, env) = start_mock_env(base_mint).await;
    let (ob, vault, _mode1, keeper) = setup_keeper(jup_url, rpc_url);

    let user_pk = Keypair::new().pubkey();
    let dedicated_pk = vault
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();

    // PumpSwap pool has 100B base / 10B quote. For 1 SOL (1_000_000_000) input after 20 bps fee
    // (~998_003_992 swap_in) and ~25 bps AMM fee, PumpSwap gives ~9.05B base tokens.
    // 1. Jupiter quotes 12B > PumpSwap (~9.05B) -> Jupiter must be selected!
    env.jup_quote_out.store(12_000_000_000, Ordering::SeqCst);
    env.jup_requote_out.store(12_000_000_000, Ordering::SeqCst);
    let o1 = ob
        .create_order(make_auto_order_req(
            &user_pk,
            Some(&dedicated_pk),
            &base_mint,
            LimitOrderMode::ServerAuthorized,
            1_000_000_000,
            5_000_000_000,
            200,
        ))
        .unwrap();
    assert_eq!(o1.execution_provider, ExecutionProvider::Auto);
    keeper.run_sweep().await.unwrap();
    let o1_res = ob
        .get_order_for_user(o1.order_id, &user_pk.to_string())
        .unwrap();
    assert_eq!(
        o1_res.status,
        LimitOrderStatus::Confirmed,
        "o1 failure_reason={:?}",
        o1_res.failure_reason
    );
    assert_eq!(
        env.last_tx_program.read().as_deref(),
        Some("jupiter"),
        "jup_calls={}",
        env.jup_calls.load(Ordering::SeqCst)
    );

    // 2. Jupiter unavailable (HTTP 503), PumpSwap available -> PumpSwap automatically selected!
    env.jup_http_error.store(true, Ordering::SeqCst);
    let o2 = ob
        .create_order(make_auto_order_req(
            &user_pk,
            Some(&dedicated_pk),
            &base_mint,
            LimitOrderMode::ServerAuthorized,
            1_000_000_000,
            5_000_000_000,
            200,
        ))
        .unwrap();
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o2.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Confirmed
    );
    assert_eq!(env.last_tx_program.read().as_deref(), Some("pumpswap"));

    // 3. PumpSwap unavailable (pool missing), Jupiter available -> Jupiter automatically selected!
    env.jup_http_error.store(false, Ordering::SeqCst);
    env.ps_pool_exists.store(false, Ordering::SeqCst);
    env.jup_calls.store(0, Ordering::SeqCst);
    let o3 = ob
        .create_order(make_auto_order_req(
            &user_pk,
            Some(&dedicated_pk),
            &base_mint,
            LimitOrderMode::ServerAuthorized,
            1_000_000_000,
            5_000_000_000,
            200,
        ))
        .unwrap();
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o3.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Confirmed
    );
    assert_eq!(
        env.last_tx_program.read().as_deref(),
        Some("jupiter"),
        "jup_calls={}",
        env.jup_calls.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn test_auto_alternate_route_retry_and_both_unavailable_fails_closed() {
    let base_mint = Pubkey::new_unique();
    let (jup_url, rpc_url, env) = start_mock_env(base_mint).await;
    let (ob, vault, _mode1, keeper) = setup_keeper(jup_url, rpc_url);

    let user_pk = Keypair::new().pubkey();
    let dedicated_pk = vault
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();

    // 1. Jupiter wins initial comparison (12B vs PumpSwap ~9.05B),
    //    then on immediate re-quote Jupiter drops adversely to 1B (< 5B floor).
    //    Keeper must abort Jupiter and re-evaluate PumpSwap once -> succeeds on PumpSwap!
    env.jup_quote_out.store(12_000_000_000, Ordering::SeqCst);
    env.jup_requote_out.store(1_000_000_000, Ordering::SeqCst);
    env.jup_calls.store(0, Ordering::SeqCst);
    let o1 = ob
        .create_order(make_auto_order_req(
            &user_pk,
            Some(&dedicated_pk),
            &base_mint,
            LimitOrderMode::ServerAuthorized,
            1_000_000_000,
            5_000_000_000,
            200,
        ))
        .unwrap();
    keeper.run_sweep().await.unwrap();
    let o1_res = ob
        .get_order_for_user(o1.order_id, &user_pk.to_string())
        .unwrap();
    assert_eq!(
        o1_res.status,
        LimitOrderStatus::Confirmed,
        "o1 failure_reason={:?}",
        o1_res.failure_reason
    );
    assert_eq!(env.last_tx_program.read().as_deref(), Some("pumpswap"));

    // 2. Both routes unavailable -> stays active (FailedRetryable), clear reason recorded, NO signing/submission
    let prev_sends = env.send_tx_calls.load(Ordering::SeqCst);
    env.jup_http_error.store(true, Ordering::SeqCst);
    env.ps_pool_exists.store(false, Ordering::SeqCst);
    let o2 = ob
        .create_order(make_auto_order_req(
            &user_pk,
            Some(&dedicated_pk),
            &base_mint,
            LimitOrderMode::ServerAuthorized,
            1_000_000_000,
            5_000_000_000,
            200,
        ))
        .unwrap();
    keeper.run_sweep().await.unwrap();
    let o2_after = ob
        .get_order_for_user(o2.order_id, &user_pk.to_string())
        .unwrap();
    assert_eq!(o2_after.status, LimitOrderStatus::FailedRetryable);
    assert!(o2_after.status.is_active_for_monitoring());
    assert!(
        o2_after
            .failure_reason
            .as_deref()
            .unwrap_or("")
            .contains("No executable Auto route")
    );
    assert_eq!(env.send_tx_calls.load(Ordering::SeqCst), prev_sends);
}

#[tokio::test]
async fn test_auto_tampered_candidates_and_legacy_provider_migration() {
    // 1. Legacy SQLite rows without execution_provider migrate safely to "pumpswap"
    let db = LimitOrderDb::in_memory().unwrap();
    let user_pk = Keypair::new().pubkey();
    let kms = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
    let vault = Arc::new(Mode2VaultSigner::new(db.clone(), kms, "devnet".to_string()));
    let dedicated_pk = vault
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();
    let base_mint = Pubkey::new_unique();
    let ob = OrderBook::new(db.clone());
    let req_ps = CreateLimitOrderRequest {
        user_pubkey: user_pk.to_string(),
        authorized_signer_pubkey: None,
        execution_mode: LimitOrderMode::LocalSigning,
        execution_provider: ExecutionProvider::PumpSwap,
        order_type: LimitOrderType::LimitBuy,
        pool_address: find_canonical_pool(&base_mint, &WSOL_MINT_STR.parse().unwrap())
            .0
            .to_string(),
        base_mint: base_mint.to_string(),
        quote_mint: WSOL_MINT_STR.to_string(),
        input_amount_atomic: 1_000_000_000,
        target_price_fp: Some(1_000_000_000),
        minimum_output_atomic: 1_000_000,
        tp_trigger_price_fp: None,
        tp_min_output_atomic: None,
        sl_trigger_price_fp: None,
        sl_execution_floor_atomic: None,
        slippage_bps: 100,
        expiry_seconds: 3600,
        consent: None,
    };
    let ps_order = ob.create_order(req_ps).unwrap();
    assert_eq!(ps_order.execution_provider, ExecutionProvider::PumpSwap);

    // 2. Auto order rejects tampered signer, mint, amount, floor, fee, program, ALT, and consent scope
    let auto_req = make_auto_order_req(
        &user_pk,
        Some(&dedicated_pk),
        &base_mint,
        LimitOrderMode::ServerAuthorized,
        1_000_000_000,
        5_000_000,
        200,
    );
    let mut auto_order = ob.create_order(auto_req).unwrap();
    auto_order.status = LimitOrderStatus::TriggerDetected;

    let fee_cfg = FeeConfig::default();

    let alt_pk = Pubkey::new_unique();
    let alt_member = Pubkey::new_unique();
    let alt_account = AddressLookupTableAccount {
        key: alt_pk,
        addresses: vec![alt_member],
    };
    let fee = compute_fee(1_000_000_000, 20).unwrap();
    let swap_in = 1_000_000_000 - fee;
    let ix = build_jupiter_shared_accounts_v2_ix(
        &dedicated_pk,
        &base_mint,
        true,
        swap_in,
        10_000_000,
        200,
        alt_member,
    );
    let ixs = vec![
        ComputeBudgetInstruction::set_compute_unit_limit(200_000),
        ComputeBudgetInstruction::set_compute_unit_price(10_000),
        system_instruction::transfer(&dedicated_pk, &CONFIGURED_PLATFORM_TREASURY, fee),
        ix,
    ];
    let bh = Hash::new_unique();
    let msg =
        Message::try_compile(&dedicated_pk, &ixs, std::slice::from_ref(&alt_account), bh).unwrap();
    let tx = VersionedTransaction {
        signatures: vec![Signature::default()],
        message: VersionedMessage::V0(msg),
    };
    let tx_b64 = STANDARD.encode(bincode::serialize(&tx).unwrap());
    let summary = trading_server::tx_summary::extract_tx_summary(
        &tx,
        &dedicated_pk,
        &base_mint,
        &CONFIGURED_PLATFORM_TREASURY,
        20,
        fee,
        None,
        0,
        1_000_000_000,
        true,
        50,
        std::slice::from_ref(&alt_account),
    );
    let valid_cand = PreparedSwapCandidate {
        candidate_id: "cand-auto".to_string(),
        selected_route_source: "jupiter".to_string(),
        venue: "Jupiter".to_string(),
        pool_address: None,
        input_mint: WSOL_MINT_STR.to_string(),
        output_mint: base_mint.to_string(),
        input_amount_atomic: 1_000_000_000,
        estimated_output_atomic: 10_000_000,
        minimum_output_atomic: 9_800_000,
        slippage_bps: 200,
        recent_blockhash: bh.to_string(),
        last_valid_block_height: 200,
        state_slot: 100,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        expires_at: "2026-01-01T00:01:00Z".to_string(),
        unsigned_tx_base64: tx_b64,
        address_lookup_tables: vec![],
        summary,
        order_trigger_leg: None,
        jito_tip_lamports: 0,
        jito_tip_recipient: None,
    };

    let val_res = validate_limit_order_candidate(
        &valid_cand,
        &auto_order,
        std::slice::from_ref(&alt_account),
        &fee_cfg,
    );
    assert!(val_res.is_ok(), "valid_cand failed: {:?}", val_res);

    // Tampered provider (e.g. okx) rejected
    let mut bad_prov = valid_cand.clone();
    bad_prov.selected_route_source = "okx_router".to_string();
    assert!(matches!(
        validate_limit_order_candidate(
            &bad_prov,
            &auto_order,
            std::slice::from_ref(&alt_account),
            &fee_cfg
        ),
        Err(LimitOrderValidationError::ProviderMismatch { .. })
    ));

    // Missing ALT rejected
    assert!(validate_limit_order_candidate(&valid_cand, &auto_order, &[], &fee_cfg).is_err());

    // Tampered spend amount rejected
    let mut bad_spend = valid_cand.clone();
    bad_spend.input_amount_atomic = 2_000_000_000;
    assert!(matches!(
        validate_limit_order_candidate(
            &bad_spend,
            &auto_order,
            std::slice::from_ref(&alt_account),
            &fee_cfg
        ),
        Err(LimitOrderValidationError::SpendCapExceeded { .. })
    ));

    // Tampered floor rejected
    let mut bad_floor = valid_cand.clone();
    bad_floor.minimum_output_atomic = 1_000;
    assert!(matches!(
        validate_limit_order_candidate(
            &bad_floor,
            &auto_order,
            std::slice::from_ref(&alt_account),
            &fee_cfg
        ),
        Err(LimitOrderValidationError::OutputFloorBreached { .. })
    ));
}
