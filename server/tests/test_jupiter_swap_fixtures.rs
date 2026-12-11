//! Deterministic offline fixture tests for Jupiter swap candidate construction,
//! native transaction validation, platform fee routing, and failure handling.
//!
//! Runs without SOL, token balances, private keys, or mainnet RPC access.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeConfig, FeeTier};
use shared_types::swap::{PreparedSwapCandidate, SwapCandidateSummary, SwapInstructionDetail};
use solana_sdk::hash::Hash;
use solana_sdk::message::VersionedMessage;
use solana_sdk::message::v0::Message;
use solana_sdk::pubkey;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use solana_sdk::transaction::VersionedTransaction;
use spl_associated_token_account::get_associated_token_address;
use std::str::FromStr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use trading_server::jupiter::{
    JupiterAccountMetaJson, JupiterBuildResponse, JupiterClient, JupiterInstructionJson,
    assemble_jupiter_instructions,
};
use transaction_validation::validator::{
    ValidationError, validate_and_simulate_swap_candidate, validate_swap_candidate,
};

const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";
const BONK_MINT: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
const JUPITER_V6_PROGRAM: Pubkey = pubkey!("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4");
/// `shared_accounts_route_v2` 8-byte Anchor discriminator used by Jupiter V6.
const SHARED_ACCOUNTS_ROUTE_V2_DISC: [u8; 8] = [0xbb, 0x64, 0xfa, 0xcc, 0x31, 0xc4, 0xaf, 0x14];

fn jupiter_v2_build_fixture(
    wallet: &Pubkey,
    swap_program: &Pubkey,
    input_mint: &Pubkey,
    output_mint: &Pubkey,
    in_amount: u64,
    quoted_out_amount: u64,
    slippage_bps: u16,
) -> JupiterBuildResponse {
    let mut swap_data = Vec::with_capacity(39);
    swap_data.extend_from_slice(&SHARED_ACCOUNTS_ROUTE_V2_DISC);
    swap_data.extend_from_slice(&in_amount.to_le_bytes());
    swap_data.extend_from_slice(&quoted_out_amount.to_le_bytes());
    swap_data.extend_from_slice(&slippage_bps.to_le_bytes());
    swap_data.extend_from_slice(&[0u8; 13]);

    let user_source = get_associated_token_address(wallet, input_mint);
    let user_dest = get_associated_token_address(wallet, output_mint);

    JupiterBuildResponse {
        out_amount: quoted_out_amount.to_string(),
        other_amount_threshold: Some(quoted_out_amount.to_string()),
        route_plan: Some(vec![serde_json::json!({
            "swapInfo": { "label": "Raydium CLMM" }
        })]),
        token_ledger_instruction: None,
        compute_budget_instructions: None,
        setup_instructions: None,
        swap_instruction: JupiterInstructionJson {
            program_id: swap_program.to_string(),
            accounts: vec![
                JupiterAccountMetaJson {
                    pubkey: wallet.to_string(),
                    is_signer: true,
                    is_writable: true,
                },
                JupiterAccountMetaJson {
                    pubkey: user_source.to_string(),
                    is_signer: false,
                    is_writable: true,
                },
                JupiterAccountMetaJson {
                    pubkey: user_dest.to_string(),
                    is_signer: false,
                    is_writable: true,
                },
            ],
            data: STANDARD.encode(&swap_data),
        },
        cleanup_instruction: None,
        other_instructions: None,
        address_lookup_table_addresses: Some(vec![]),
        addresses_by_lookup_table_address: None,
    }
}

fn build_candidate_fixture(
    wallet: &Pubkey,
    treasury: &Pubkey,
    is_buy: bool,
    input_amount_atomic: u64,
    fee_atomic: u64,
    swap_program: &Pubkey,
) -> (PreparedSwapCandidate, VersionedTransaction) {
    let (input_mint, output_mint, swap_in_amount, estimated_output, ix_quoted_out, minimum_output) =
        if is_buy {
            (
                WSOL_MINT.to_string(),
                BONK_MINT.to_string(),
                input_amount_atomic.saturating_sub(20_000),
                500_000_000,
                495_000_000,
                490_000_000,
            )
        } else {
            (
                BONK_MINT.to_string(),
                WSOL_MINT.to_string(),
                input_amount_atomic,
                10_000_000,
                10_000_000,
                9_800_000,
            )
        };
    let in_mint_pk = Pubkey::from_str(&input_mint).unwrap();
    let out_mint_pk = Pubkey::from_str(&output_mint).unwrap();
    let build_resp = jupiter_v2_build_fixture(
        wallet,
        swap_program,
        &in_mint_pk,
        &out_mint_pk,
        swap_in_amount,
        ix_quoted_out,
        100,
    );
    let ixs = assemble_jupiter_instructions(
        &build_resp,
        wallet,
        treasury,
        is_buy,
        fee_atomic,
        200_000,
        50_000,
    )
    .expect("assemble_jupiter_instructions should succeed");

    let blockhash = Hash::new_unique();
    let msg = Message::try_compile(wallet, &ixs, &[], blockhash).expect("compile v0 message");
    let writable_accounts: Vec<String> = msg
        .account_keys
        .iter()
        .enumerate()
        .filter(|(idx, _)| msg.is_maybe_writable(*idx, None))
        .map(|(_, k)| k.to_string())
        .collect();
    let tx = VersionedTransaction {
        signatures: vec![Signature::default()],
        message: VersionedMessage::V0(msg),
    };
    let tx_bytes = bincode::serialize(&tx).expect("serialize tx");

    let program_ids: Vec<String> = ixs.iter().map(|ix| ix.program_id.to_string()).collect();
    let instructions = ixs
        .iter()
        .map(|ix| SwapInstructionDetail {
            program_id: ix.program_id.to_string(),
            program_name: if ix.program_id == JUPITER_V6_PROGRAM {
                "Jupiter V6".to_string()
            } else {
                "System/Compute".to_string()
            },
            accounts: Vec::new(),
            data_len: ix.data.len(),
            description: "Fixture instruction".to_string(),
        })
        .collect();

    let candidate = PreparedSwapCandidate {
        candidate_id: "fixture-jupiter-1".to_string(),
        selected_route_source: "jupiter_v2_order".to_string(),
        venue: "Jupiter (Raydium CLMM)".to_string(),
        pool_address: None,
        input_mint,
        output_mint,
        input_amount_atomic,
        estimated_output_atomic: estimated_output,
        minimum_output_atomic: minimum_output,
        slippage_bps: 100,
        recent_blockhash: blockhash.to_string(),
        last_valid_block_height: 310_000_150,
        state_slot: 310_000_000,
        created_at: "2026-12-05T00:00:00Z".to_string(),
        expires_at: "2026-12-05T00:01:00Z".to_string(),
        unsigned_tx_base64: STANDARD.encode(&tx_bytes),
        summary: SwapCandidateSummary {
            instructions,
            program_ids,
            writable_accounts,
            signer_accounts: vec![wallet.to_string()],
            compute_unit_limit: 200_000,
            priority_fee_micro_lamports: 50_000,
            platform_fee_bps: 20,
            platform_fee_atomic: fee_atomic,
            platform_fee_recipient: treasury.to_string(),
            venue_fee_atomic: None,
            estimated_rent_lamports: 0,
            total_sol_required_atomic: input_amount_atomic + fee_atomic,
            tx_byte_size: tx_bytes.len(),
            quote_freshness_ms: 100,
        },
        order_trigger_leg: None,
        address_lookup_tables: Vec::new(),
        jito_tip_lamports: 0,
        jito_tip_recipient: None,
    };

    (candidate, tx)
}

fn fee_config() -> FeeConfig {
    FeeConfig {
        version: 1,
        fee_wallet: CONFIGURED_PLATFORM_TREASURY,
        tier: FeeTier::Default,
    }
}

#[test]
fn deterministic_jupiter_buy_candidate_and_fee_routing_pass_validation() {
    let zero_balance_wallet = Pubkey::new_unique();
    let (candidate, tx) = build_candidate_fixture(
        &zero_balance_wallet,
        &CONFIGURED_PLATFORM_TREASURY,
        true,
        10_000_000,
        20_000,
        &JUPITER_V6_PROGRAM,
    );

    let summary = validate_swap_candidate(&candidate, &zero_balance_wallet, &fee_config())
        .expect("Buy fixture should pass native validation without wallet SOL");
    assert_eq!(summary.side, "Buy");
    assert!(summary.platform_fee_recipient_verified);
    assert_eq!(candidate.summary.platform_fee_atomic, 20_000);

    // Verify instruction order: ComputeBudget(2), SystemProgram fee transfer (index 2), Jupiter swap (index 3)
    let keys = tx.message.static_account_keys();
    let ixs = tx.message.instructions();
    assert_eq!(
        keys[ixs[2].program_id_index as usize],
        solana_sdk::system_program::id()
    );
    assert_eq!(
        keys[ixs[2].accounts[1] as usize],
        CONFIGURED_PLATFORM_TREASURY
    );
    assert_eq!(keys[ixs[3].program_id_index as usize], JUPITER_V6_PROGRAM);
}

#[test]
fn deterministic_jupiter_sell_candidate_and_fee_routing_pass_validation() {
    let zero_balance_wallet = Pubkey::new_unique();
    let (candidate, tx) = build_candidate_fixture(
        &zero_balance_wallet,
        &CONFIGURED_PLATFORM_TREASURY,
        false,
        1_000_000_000,
        19_800,
        &JUPITER_V6_PROGRAM,
    );

    let summary = validate_swap_candidate(&candidate, &zero_balance_wallet, &fee_config())
        .expect("Sell fixture should pass native validation without token balance");
    assert_eq!(summary.side, "Sell");
    assert!(summary.platform_fee_recipient_verified);

    // Verify instruction order: ComputeBudget(2), Jupiter swap (index 2), SystemProgram fee transfer (index 3)
    let keys = tx.message.static_account_keys();
    let ixs = tx.message.instructions();
    assert_eq!(keys[ixs[2].program_id_index as usize], JUPITER_V6_PROGRAM);
    assert_eq!(
        keys[ixs[3].program_id_index as usize],
        solana_sdk::system_program::id()
    );
    assert_eq!(
        keys[ixs[3].accounts[1] as usize],
        CONFIGURED_PLATFORM_TREASURY
    );
}

#[test]
fn deterministic_jupiter_rejects_wrong_treasury_underpaid_fee_and_unallowlisted_program() {
    let wallet = Pubkey::new_unique();
    let cfg = fee_config();

    // 1. Wrong treasury recipient
    let attacker_treasury = Pubkey::new_unique();
    let (bad_recipient, _) = build_candidate_fixture(
        &wallet,
        &attacker_treasury,
        true,
        10_000_000,
        20_000,
        &JUPITER_V6_PROGRAM,
    );
    assert!(matches!(
        validate_swap_candidate(&bad_recipient, &wallet, &cfg),
        Err(ValidationError::FeeRecipientMismatch { .. })
    ));

    // 2. Underpaid platform fee (10_000 instead of 20_000 for 0.20% on 10_000_000)
    let (underpaid_fee, _) = build_candidate_fixture(
        &wallet,
        &CONFIGURED_PLATFORM_TREASURY,
        true,
        10_000_000,
        10_000,
        &JUPITER_V6_PROGRAM,
    );
    assert!(matches!(
        validate_swap_candidate(&underpaid_fee, &wallet, &cfg),
        Err(ValidationError::FeeAmountMismatch { .. })
    ));

    // 3. Unallowlisted swap program ID
    let rogue_program = Pubkey::new_unique();
    let (bad_program, _) = build_candidate_fixture(
        &wallet,
        &CONFIGURED_PLATFORM_TREASURY,
        true,
        10_000_000,
        20_000,
        &rogue_program,
    );
    assert!(matches!(
        validate_swap_candidate(&bad_program, &wallet, &cfg),
        Err(ValidationError::ForbiddenProgram(_))
    ));
}

#[tokio::test]
async fn deterministic_jupiter_client_parses_mock_build_and_rejects_zero_amount() {
    let wallet = Pubkey::new_unique();

    // Zero amount fails locally without network call
    let client = JupiterClient::new("http://127.0.0.1:1", None);
    let err = client
        .fetch_build(WSOL_MINT, BONK_MINT, 0, &wallet, 100, None)
        .await
        .unwrap_err();
    assert!(err.contains("greater than zero"));

    // Mock HTTP /swap/v2/build response
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let wallet_str = wallet.to_string();
    let swap_data = STANDARD.encode([0xbb, 0x64, 0xfa, 0xcc, 0x31, 0xc4, 0xaf, 0x14, 1, 2, 3, 4]);
    let mock_body = serde_json::json!({
        "outAmount": "123456789",
        "otherAmountThreshold": "120000000",
        "routePlan": [{ "swapInfo": { "label": "Raydium CLMM" } }],
        "swapInstruction": {
            "programId": JUPITER_V6_PROGRAM.to_string(),
            "accounts": [
                { "pubkey": wallet_str, "isSigner": true, "isWritable": true }
            ],
            "data": swap_data
        },
        "addressLookupTableAddresses": []
    })
    .to_string();

    let server_task = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                mock_body.len(),
                mock_body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });

    let mock_client = JupiterClient::new(format!("http://127.0.0.1:{}", addr.port()), None);
    let (out_amount, build_resp) = mock_client
        .fetch_build(WSOL_MINT, BONK_MINT, 10_000_000, &wallet, 100, None)
        .await
        .expect("mock /swap/v2/build should parse");

    assert_eq!(out_amount, 123_456_789);
    assert_eq!(
        build_resp.swap_instruction.program_id,
        JUPITER_V6_PROGRAM.to_string()
    );
    server_task.abort();
}

#[tokio::test]
async fn deterministic_mock_simulation_preserves_account_not_found_and_insufficient_rent_failures()
{
    let wallet = Pubkey::new_unique();
    let cfg = fee_config();

    for (rpc_err_json, expected_substr) in [
        (r#""AccountNotFound""#, "AccountNotFound"),
        (
            r#"{"InsufficientFundsForRent":{"account_index":5}}"#,
            "InsufficientFundsForRent",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let rpc_body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"value":{{"err":{rpc_err_json},"logs":[]}}}}}}"#
        );

        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    rpc_body.len(),
                    rpc_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let (candidate, _) = build_candidate_fixture(
            &wallet,
            &CONFIGURED_PLATFORM_TREASURY,
            true,
            10_000_000,
            20_000,
            &JUPITER_V6_PROGRAM,
        );
        let mock_rpc = format!("http://127.0.0.1:{}", addr.port());
        let sim_result =
            validate_and_simulate_swap_candidate(&candidate, &wallet, &cfg, &mock_rpc).await;

        assert!(!sim_result.is_valid);
        assert!(!sim_result.is_simulated);
        assert!(
            sim_result
                .validation_errors
                .iter()
                .any(|e| e.contains(expected_substr)),
            "Expected {expected_substr} in validation_errors: {:?}",
            sim_result.validation_errors
        );
        handle.abort();
    }
}
