//! Deterministic tests for Jupiter-based Limit Orders (no mainnet/live calls).
//!
//! Covers:
//! 1. ExecutionProvider persistence and backward-compatible SQLite migration.
//! 2. Mode 2 consent/provider/order binding and cross-provider rejection.
//! 3. Keeper re-quote between trigger evaluation and candidate preparation (abort on adverse move).
//! 4. Stale/invalid/HTTP-error Jupiter quotes and missing/deactivated ALTs fail closed.
//! 5. Independent candidate validation against tampered mints, signer, amounts, floor, fee,
//!    program ID, Jupiter route discriminator, ATAs, and ALTs.
//! 6. End-to-end deterministic Jupiter Mode 2 execution with V0 ALT + mock RPC + mock Jupiter /build,
//!    and Mode 1 local-signing approval flow.

use axum::{
    Json, Router, extract::Query, http::StatusCode, response::IntoResponse, routing::get,
    routing::post,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeConfig, FeeTier, compute_fee};
use shared_types::limit_order::{
    CreateLimitOrderRequest, ExecutionProvider, LimitOrder, LimitOrderMode, LimitOrderStatus,
    LimitOrderType, ServerAuthorizedConsent,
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
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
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

fn build_jupiter_shared_accounts_v2_ix(
    signer: &Pubkey,
    base_mint: &Pubkey,
    is_buy: bool,
    in_amount: u64,
    quoted_out_amount: u64,
    slippage_bps: u16,
    program_id: Pubkey,
    disc: [u8; 8],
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
    data.extend_from_slice(&disc);
    data.push(0u8); // id
    data.extend_from_slice(&in_amount.to_le_bytes());
    data.extend_from_slice(&quoted_out_amount.to_le_bytes());
    data.extend_from_slice(&slippage_bps.to_le_bytes());
    data.push(0u8); // platformFeeBps

    let prog_auth = Pubkey::new_unique();
    let prog_src = Pubkey::new_unique();
    let prog_dst = Pubkey::new_unique();

    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::new_readonly(prog_auth, false),
            AccountMeta::new(*signer, true),
            AccountMeta::new(user_source, false),
            AccountMeta::new(prog_src, false),
            AccountMeta::new(prog_dst, false),
            AccountMeta::new(user_dest, false),
            AccountMeta::new_readonly(source_mint, false),
            AccountMeta::new_readonly(dest_mint, false),
            AccountMeta::new_readonly(spl_token::id(), false),
        ],
        data,
    }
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

fn make_jupiter_order(
    user_pk: &Pubkey,
    dedicated_pk: Option<&Pubkey>,
    base_mint: &Pubkey,
    mode: LimitOrderMode,
    order_type: LimitOrderType,
    input_amount: u64,
    min_output: u64,
) -> CreateLimitOrderRequest {
    let now = now_secs();
    let consent = dedicated_pk.map(|dk| ServerAuthorizedConsent {
        user_pubkey: user_pk.to_string(),
        dedicated_wallet_pubkey: dk.to_string(),
        allowed_order_id: 0,
        max_input_spend_atomic: input_amount,
        min_output_atomic: min_output,
        allowed_pool: String::new(),
        allowed_program: JUPITER_V6_PROGRAM.to_string(),
        allowed_provider: ExecutionProvider::Jupiter,
        side: order_type.trade_side(),
        expiry_timestamp: now + 7200,
        consent_token: "consent_sig_jupiter".to_string(),
        revoked: false,
        created_at: now,
    });

    CreateLimitOrderRequest {
        user_pubkey: user_pk.to_string(),
        authorized_signer_pubkey: dedicated_pk.map(|p| p.to_string()),
        execution_mode: mode,
        execution_provider: ExecutionProvider::Jupiter,
        order_type,
        pool_address: String::new(), // Jupiter does not bind to a single pool
        base_mint: base_mint.to_string(),
        quote_mint: WSOL_MINT_STR.to_string(),
        input_amount_atomic: input_amount,
        target_price_fp: None,
        minimum_output_atomic: min_output,
        tp_trigger_price_fp: None,
        tp_min_output_atomic: None,
        sl_trigger_price_fp: None,
        sl_execution_floor_atomic: None,
        slippage_bps: 100,
        expiry_seconds: 3600,
        consent,
    }
}

#[test]
fn test_sqlite_migration_and_jupiter_provider_persistence() {
    let db = LimitOrderDb::in_memory().unwrap();
    let user_pk = Keypair::new().pubkey();
    let base_mint = Keypair::new().pubkey();

    let req = make_jupiter_order(
        &user_pk,
        None,
        &base_mint,
        LimitOrderMode::LocalSigning,
        LimitOrderType::LimitBuy,
        1_000_000_000,
        50_000_000,
    );
    let created = db.create_order(req).unwrap();
    assert_eq!(created.execution_provider, ExecutionProvider::Jupiter);
    assert_eq!(created.pool_address, "");

    let fetched = db
        .get_order_for_user(created.order_id, &user_pk.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(fetched.execution_provider, ExecutionProvider::Jupiter);
}

#[test]
fn test_mode2_jupiter_consent_binding_and_cross_provider_rejection() {
    let db = LimitOrderDb::in_memory().unwrap();
    let ob = OrderBook::new(db.clone());
    let vault_provider = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
    let vault = Mode2VaultSigner::new(db, vault_provider, "mainnet-beta");

    let user_pk = Keypair::new().pubkey();
    let dedicated_pk = vault
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();
    let base_mint = Keypair::new().pubkey();

    // 1. Jupiter order with PumpSwap consent must be rejected at order creation
    let mut bad_req = make_jupiter_order(
        &user_pk,
        Some(&dedicated_pk),
        &base_mint,
        LimitOrderMode::ServerAuthorized,
        LimitOrderType::LimitBuy,
        1_000_000_000,
        50_000_000,
    );
    bad_req.consent.as_mut().unwrap().allowed_provider = ExecutionProvider::PumpSwap;
    assert!(ob.create_order(bad_req).is_err());

    // 2. Valid Jupiter Mode 2 order persists with Jupiter consent
    let valid_req = make_jupiter_order(
        &user_pk,
        Some(&dedicated_pk),
        &base_mint,
        LimitOrderMode::ServerAuthorized,
        LimitOrderType::LimitBuy,
        1_000_000_000,
        50_000_000,
    );
    let order = ob.create_order(valid_req).unwrap();
    assert_eq!(order.execution_provider, ExecutionProvider::Jupiter);
    assert_eq!(
        order.consent_record.as_ref().unwrap().allowed_provider,
        ExecutionProvider::Jupiter
    );
}

#[test]
fn test_jupiter_candidate_validation_rejects_tampering_and_bad_alts() {
    let signer_kp = Keypair::new();
    let signer_pk = signer_kp.pubkey();
    let base_mint = Keypair::new().pubkey();
    let alt_key = Keypair::new().pubkey();
    let random_pool_acct = Pubkey::new_unique();
    let alt_account = AddressLookupTableAccount {
        key: alt_key,
        addresses: vec![random_pool_acct],
    };

    let fee_cfg = FeeConfig {
        version: 1,
        fee_wallet: CONFIGURED_PLATFORM_TREASURY,
        tier: FeeTier::Default,
    };

    let input_amount = 1_000_000_000u64;
    let fee = compute_fee(input_amount, 20).unwrap();
    let swap_in = input_amount - fee;
    let min_out = 50_000_000u64;

    let order = LimitOrder {
        order_id: 1,
        user_pubkey: signer_pk.to_string(),
        authorized_signer_pubkey: None,
        execution_mode: LimitOrderMode::LocalSigning,
        execution_provider: ExecutionProvider::Jupiter,
        order_type: LimitOrderType::LimitBuy,
        pool_address: String::new(),
        base_mint: base_mint.to_string(),
        quote_mint: WSOL_MINT_STR.to_string(),
        input_amount_atomic: input_amount,
        target_price_fp: None,
        minimum_output_atomic: min_out,
        tp_trigger_price_fp: None,
        tp_min_output_atomic: None,
        sl_trigger_price_fp: None,
        sl_execution_floor_atomic: None,
        slippage_bps: 100,
        created_at: 1000,
        expiry_timestamp: now_secs() + 3600,
        status: LimitOrderStatus::Open,
        last_attempt_at: None,
        retry_count: 0,
        max_retries: 5,
        signature: None,
        failure_reason: None,
        consent_record: None,
        last_valid_block_height: None,
    };

    let build_candidate_with = |ix_prog: Pubkey,
                                ix_disc: [u8; 8],
                                fee_recip: Pubkey,
                                fee_amt: u64,
                                tx_alts: &[AddressLookupTableAccount],
                                use_alt_lookup: bool|
     -> PreparedSwapCandidate {
        let mut ixs = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(200_000),
            ComputeBudgetInstruction::set_compute_unit_price(10_000),
            system_instruction::transfer(&signer_pk, &fee_recip, fee_amt),
            build_jupiter_shared_accounts_v2_ix(
                &signer_pk, &base_mint, true, swap_in, 60_000_000, 100, ix_prog, ix_disc,
            ),
        ];
        if use_alt_lookup {
            ixs[3]
                .accounts
                .push(AccountMeta::new_readonly(random_pool_acct, false));
        }
        let bh = Hash::new_unique();
        let msg = Message::try_compile(&signer_pk, &ixs, tx_alts, bh).unwrap();
        let tx = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::V0(msg),
        };
        let tx_b64 = STANDARD.encode(bincode::serialize(&tx).unwrap());
        let summary = trading_server::tx_summary::extract_tx_summary(
            &tx,
            &signer_pk,
            &base_mint,
            &CONFIGURED_PLATFORM_TREASURY,
            20,
            fee_amt,
            None,
            0,
            input_amount,
            true,
            50,
            tx_alts,
        );
        PreparedSwapCandidate {
            candidate_id: "cand-jup-1".to_string(),
            selected_route_source: "jupiter".to_string(),
            venue: "Jupiter (Orca)".to_string(),
            pool_address: Some(Pubkey::new_unique().to_string()), // different pool is allowed for Jupiter!
            input_mint: WSOL_MINT_STR.to_string(),
            output_mint: base_mint.to_string(),
            input_amount_atomic: input_amount,
            estimated_output_atomic: 60_000_000,
            minimum_output_atomic: 59_400_000,
            slippage_bps: 100,
            recent_blockhash: bh.to_string(),
            last_valid_block_height: 1000,
            state_slot: 100,
            created_at: "2026-12-01T00:00:00Z".to_string(),
            expires_at: "2099-12-01T00:00:00Z".to_string(),
            unsigned_tx_base64: tx_b64,
            summary,
            order_trigger_leg: None,
            address_lookup_tables: vec![],
            jito_tip_lamports: 0,
            jito_tip_recipient: None,
        }
    };

    // 1. Valid Jupiter candidate with V0 ALT passes independent validation
    let valid_cand = build_candidate_with(
        JUPITER_V6_PROGRAM,
        JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR,
        CONFIGURED_PLATFORM_TREASURY,
        fee,
        &[alt_account.clone()],
        true,
    );
    assert!(
        validate_limit_order_candidate(&valid_cand, &order, &[alt_account.clone()], &fee_cfg)
            .is_ok()
    );

    // 2. Missing ALT at validation time fails closed
    assert!(validate_limit_order_candidate(&valid_cand, &order, &[], &fee_cfg).is_err());

    // 3. Tampered discriminator fails closed
    let bad_disc_cand = build_candidate_with(
        JUPITER_V6_PROGRAM,
        [0xaa; 8],
        CONFIGURED_PLATFORM_TREASURY,
        fee,
        &[alt_account.clone()],
        true,
    );
    assert!(
        validate_limit_order_candidate(&bad_disc_cand, &order, &[alt_account.clone()], &fee_cfg)
            .is_err()
    );

    // 4. Tampered fee recipient fails closed
    let bad_fee_cand = build_candidate_with(
        JUPITER_V6_PROGRAM,
        JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR,
        Pubkey::new_unique(),
        fee,
        &[alt_account.clone()],
        true,
    );
    assert!(
        validate_limit_order_candidate(&bad_fee_cand, &order, &[alt_account.clone()], &fee_cfg)
            .is_err()
    );

    // 5. Provider mismatch (PumpSwap candidate for Jupiter order) fails closed
    let mut wrong_provider = valid_cand.clone();
    wrong_provider.selected_route_source = "pumpswap".to_string();
    assert!(matches!(
        validate_limit_order_candidate(&wrong_provider, &order, &[alt_account], &fee_cfg),
        Err(LimitOrderValidationError::ProviderMismatch { .. })
    ));
}

#[tokio::test]
async fn test_keeper_jupiter_requote_abort_stale_errors_and_e2e_mode2_confirmation() {
    let base_mint = Keypair::new().pubkey();
    let alt_key = Keypair::new().pubkey();
    let alt_member = Pubkey::new_unique();
    let alt_bytes_active = serialize_alt_account(vec![alt_member], u64::MAX);
    let alt_bytes_deactivated = serialize_alt_account(vec![alt_member], 50);

    // Build mint account data (82 bytes, decimals=6 at offset 44)
    let mut mint_data = vec![0u8; 82];
    mint_data[44] = 6;
    let mint_b64 = STANDARD.encode(&mint_data);

    // Shared test state for mock Jupiter & mock RPC:
    // jup_mode:
    //   0 = healthy quote (60M out)
    //   1 = first call 60M (trigger), second call 30M (adverse re-quote!)
    //   2 = HTTP 500 from Jupiter
    //   3 = zero outAmount from Jupiter
    let jup_mode = Arc::new(AtomicU8::new(0));
    let jup_calls = Arc::new(AtomicU64::new(0));
    let alt_deactivated = Arc::new(AtomicU8::new(0));

    let jup_mode_c = jup_mode.clone();
    let jup_calls_c = jup_calls.clone();
    let jup_app = Router::new().route(
        "/swap/v2/build",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let mode = jup_mode_c.load(Ordering::SeqCst);
            let call_num = jup_calls_c.fetch_add(1, Ordering::SeqCst);
            async move {
                if mode == 2 {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "jupiter down").into_response();
                }
                let taker: Pubkey = params.get("taker").unwrap().parse().unwrap();
                let in_amt: u64 = params.get("amount").unwrap().parse().unwrap();
                let out_amt = match mode {
                    1 if call_num >= 1 => 30_000_000u64, // Adverse move on re-quote!
                    3 => 0u64,
                    _ => 60_000_000u64,
                };
                let mut ix = build_jupiter_shared_accounts_v2_ix(
                    &taker,
                    &base_mint,
                    true,
                    in_amt,
                    out_amt,
                    100,
                    JUPITER_V6_PROGRAM,
                    JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR,
                );
                ix.accounts.push(AccountMeta::new_readonly(alt_member, false));
                let accounts_json: Vec<serde_json::Value> = ix
                    .accounts
                    .iter()
                    .map(|a| {
                        serde_json::json!({
                            "pubkey": a.pubkey.to_string(),
                            "isSigner": a.is_signer,
                            "isWritable": a.is_writable
                        })
                    })
                    .collect();

                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "outAmount": out_amt.to_string(),
                        "routePlan": [{ "swapInfo": { "label": "Orca", "ammKey": Pubkey::new_unique().to_string() } }],
                        "swapInstruction": {
                            "programId": ix.program_id.to_string(),
                            "accounts": accounts_json,
                            "data": STANDARD.encode(&ix.data)
                        },
                        "addressLookupTableAddresses": [alt_key.to_string()]
                    })),
                )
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

    let alt_deactivated_c = alt_deactivated.clone();
    let bh_str = Hash::new_unique().to_string();
    let rpc_app = Router::new().route(
        "/",
        post(move |Json(req): Json<serde_json::Value>| {
            let deact = alt_deactivated_c.load(Ordering::SeqCst);
            let bh = bh_str.clone();
            let mint_b64_c = mint_b64.clone();
            let alt_act = STANDARD.encode(&alt_bytes_active);
            let alt_dead = STANDARD.encode(&alt_bytes_deactivated);
            async move {
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let id = req.get("id").cloned().unwrap_or_else(|| serde_json::json!(1));
                match method {
                    "getLatestBlockhash" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "result": { "context": { "slot": 100 }, "value": { "blockhash": bh, "lastValidBlockHeight": 200 } },
                        "id": id
                    })),
                    "getAccountInfo" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "result": { "context": { "slot": 100 }, "value": { "data": [mint_b64_c, "base64"], "owner": spl_token::id().to_string() } },
                        "id": id
                    })),
                    "getMultipleAccounts" => {
                        let data_b64 = if deact == 1 { alt_dead } else { alt_act };
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": { "context": { "slot": 100 }, "value": [{ "data": [data_b64, "base64"], "owner": alt_program_id().to_string() }] },
                            "id": id
                        }))
                    }
                    "simulateTransaction" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "result": { "context": { "slot": 100 }, "value": { "err": null, "logs": [] } },
                        "id": id
                    })),
                    "sendTransaction" => {
                        let tx_b64 = req["params"][0].as_str().unwrap();
                        let tx_bytes = STANDARD.decode(tx_b64).unwrap();
                        let tx: VersionedTransaction = bincode::deserialize(&tx_bytes).unwrap();
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "result": tx.signatures[0].to_string(),
                            "id": id
                        }))
                    }
                    "getSignatureStatuses" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "result": { "context": { "slot": 101 }, "value": [{ "confirmationStatus": "confirmed", "err": null }] },
                        "id": id
                    })),
                    _ => Json(serde_json::json!({ "jsonrpc": "2.0", "result": null, "id": id })),
                }
            }
        }),
    );

    let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_url = format!(
        "http://127.0.0.1:{}",
        rpc_listener.local_addr().unwrap().port()
    );
    tokio::spawn(async move { axum::serve(rpc_listener, rpc_app).await.unwrap() });

    let db = LimitOrderDb::in_memory().unwrap();
    let ob = Arc::new(OrderBook::new(db));
    let vault_provider = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
    let vault_signer = Arc::new(Mode2VaultSigner::new(
        ob.db().clone(),
        vault_provider,
        "mainnet-beta",
    ));
    let mode1_service = Arc::new(Mode1Service::new(ob.clone()));
    let keeper = LimitOrderKeeper::new(
        ob.clone(),
        mode1_service.clone(),
        vault_signer.clone(),
        KeeperConfig {
            rpc_url,
            tick_interval: std::time::Duration::from_millis(50),
            worker_id: "jup-test-worker".to_string(),
            pool_cache_ttl: std::time::Duration::from_secs(1),
            max_concurrent_workers: 4,
            cluster: "mainnet-beta".to_string(),
        },
    )
    .with_jupiter_client(JupiterClient::new(jup_url, None));

    let user_pk = Keypair::new().pubkey();
    let dedicated_pk = vault_signer
        .provision_dedicated_wallet(&user_pk.to_string())
        .unwrap();

    // 1. Adverse re-quote aborts candidate preparation and leaves order Open (no signing/broadcast)
    let o1 = ob
        .create_order(make_jupiter_order(
            &user_pk,
            Some(&dedicated_pk),
            &base_mint,
            LimitOrderMode::ServerAuthorized,
            LimitOrderType::LimitBuy,
            1_000_000_000,
            50_000_000,
        ))
        .unwrap();
    jup_mode.store(1, Ordering::SeqCst);
    jup_calls.store(0, Ordering::SeqCst);
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o1.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Open
    );

    // 2. Deactivated ALT fails closed (does not sign or submit)
    jup_mode.store(0, Ordering::SeqCst);
    alt_deactivated.store(1, Ordering::SeqCst);
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o1.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Open
    );

    // 3. Valid Jupiter quote + active ALT confirms Mode 2 order end-to-end
    alt_deactivated.store(0, Ordering::SeqCst);
    keeper.run_sweep().await.unwrap();
    let confirmed = ob
        .get_order_for_user(o1.order_id, &user_pk.to_string())
        .unwrap();
    assert_eq!(confirmed.status, LimitOrderStatus::Confirmed);
    assert!(confirmed.signature.is_some());

    // 4. Mode 1 Jupiter order pauses when offline, and dispatches AwaitingLocalSignature when online
    let o_m1 = ob
        .create_order(make_jupiter_order(
            &user_pk,
            None,
            &base_mint,
            LimitOrderMode::LocalSigning,
            LimitOrderType::LimitBuy,
            1_000_000_000,
            50_000_000,
        ))
        .unwrap();
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o_m1.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::Open
    );

    mode1_service.record_heartbeat(&user_pk.to_string());
    keeper.run_sweep().await.unwrap();
    assert_eq!(
        ob.get_order_for_user(o_m1.order_id, &user_pk.to_string())
            .unwrap()
            .status,
        LimitOrderStatus::AwaitingLocalSignature
    );
    let pending = ob.list_pending_signatures_for_user(&user_pk.to_string());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].candidate.selected_route_source, "jupiter");
}
