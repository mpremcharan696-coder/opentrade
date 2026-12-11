//! Unsigned Swap Transaction Preparation Route.
//!
//! Enforces Phase 3 contract requirements:
//! - Validates mints, exact atomic amounts, and trade side.
//! - Enforces quote freshness (fails if quote > 60s or slot lag > 150).
//! - Fetches real on-chain state and fresh recent blockhash via Solana RPC.
//! - Uses official Rust instruction builders for Pump.fun v2, PumpSwap AMM, and Jupiter Swap V2 /build.
//! - Enforces strict platform fee transfer to native CONFIGURED_PLATFORM_TREASURY.
//! - Supports Pump.fun, PumpSwap, and Jupiter/Raydium native routes.
//! - Never returns fabricated blockhashes, signatures, or success states.

mod jupiter;
mod launchlab;
mod launchlab_rpc;
mod pump;
mod pumpswap;
mod pumpswap_rpc;
mod submit;

pub use launchlab_rpc::fetch_launchlab_pool_and_configs;
pub use pumpswap_rpc::fetch_pumpswap_pool_and_vaults;
pub use submit::submit_signed_swap_handler;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use base64::Engine;
use serde_json::{Value, json};
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::instruction::Instruction;
use solana_sdk::message::VersionedMessage;
use solana_sdk::message::v0::Message;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::transaction::VersionedTransaction;
use std::str::FromStr;

use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeTier};
use shared_types::intent::TradeSide;
use shared_types::swap::{PrepareSwapRequest, PreparedSwapCandidate};

use crate::state::AppState;
use crate::tx_summary::{current_iso8601_timestamps, extract_tx_summary};

pub const WSOL_MINT_STR: &str = "So11111111111111111111111111111111111111112";
pub const MAX_QUOTE_AGE_MS: u128 = 60_000; // 60 seconds max quote age
pub const MAX_SLOT_LAG: u64 = 150; // ~60 seconds max slot lag

pub use crate::solana_rpc::{fetch_blockhash_and_slot, redact_url_credentials};

pub(super) type SwapErr = (StatusCode, Json<Value>);
pub(super) type PreparedVenueResult = Result<
    (
        Vec<Instruction>,
        u64,
        u64,
        u64,
        Option<u64>,
        u64,
        Vec<AddressLookupTableAccount>,
        String,
        Option<String>,
    ),
    SwapErr,
>;

pub(super) struct PrepareCtx<'a> {
    pub(super) state: &'a AppState,
    pub(super) req: &'a shared_types::swap::PrepareSwapRequest,
    pub(super) wallet: Pubkey,
    pub(super) trade_token_mint: Pubkey,
    pub(super) is_buy: bool,
    pub(super) current_slot: u64,
    pub(super) fee_tier: FeeTier,
    pub(super) slippage_bps: u16,
    pub(super) priority_fee: u64,
    pub(super) cu_limit: u32,
    pub(super) configured_treasury: Pubkey,
    pub(super) route_source: &'a str,
}
pub async fn prepare_swap_candidate_handler(
    State(state): State<AppState>,
    Json(req): Json<PrepareSwapRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    // 1. Quote freshness check: Fail closed if quote is expired (> 60s)
    let quote_age_ms = now.saturating_sub(req.quoted_at_unix_ms);
    if quote_age_ms > MAX_QUOTE_AGE_MS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "Quote is expired: age is {:.1}s (max allowed 60s). Please refresh the route quote.",
                    quote_age_ms as f64 / 1000.0
                )
            })),
        ));
    }

    // 2. Parse and validate wallet and mints
    let wallet = req.wallet_pubkey.parse::<Pubkey>().map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid wallet pubkey: {}", e) })),
        )
    })?;

    let input_mint = req.input_mint.parse::<Pubkey>().map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid input_mint pubkey: {}", e) })),
        )
    })?;

    let output_mint = req.output_mint.parse::<Pubkey>().map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid output_mint pubkey: {}", e) })),
        )
    })?;

    let wsol = Pubkey::from_str(WSOL_MINT_STR).unwrap();

    let (trade_token_mint, is_buy) = match req.side {
        TradeSide::Buy => {
            if input_mint != wsol {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": format!("For buy side, input_mint must be WSOL ({}), got {}", WSOL_MINT_STR, input_mint)
                    })),
                ));
            }
            (output_mint, true)
        }
        TradeSide::Sell => {
            if output_mint != wsol {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": format!("For sell side, output_mint must be WSOL ({}), got {}", WSOL_MINT_STR, output_mint)
                    })),
                ));
            }
            (input_mint, false)
        }
    };

    if req.input_amount_atomic == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "input_amount_atomic must be greater than 0" })),
        ));
    }

    if req.expected_minimum_output_atomic == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(
                json!({ "error": "expected_minimum_output_atomic must be greater than 0 to bind the prepared candidate to a selected route quote" }),
            ),
        ));
    }

    // 3. Fetch fresh recent blockhash and slot from RPC (Fail-closed)
    let (recent_blockhash, current_slot, last_valid_block_height) = fetch_blockhash_and_slot(
        &state.inner.rpc_url,
    )
    .await
    .map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("Failed to fetch live blockhash from RPC: {}", e) })),
        )
    })?;

    // Check slot drift if state_slot was provided in the quote
    if let Some(quote_slot) = req.state_slot {
        let slot_lag = current_slot.saturating_sub(quote_slot);
        if slot_lag > MAX_SLOT_LAG {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Quote state is stale: slot lag is {} slots (max allowed {} slots).",
                        slot_lag, MAX_SLOT_LAG
                    )
                })),
            ));
        }
    }

    let fee_tier = req.fee_tier.unwrap_or(state.inner.fee_config.tier);
    let slippage_bps = req.slippage_bps;
    let priority_fee = req.priority_fee_micro_lamports.unwrap_or(50_000);
    let cu_limit = 200_000u32;

    // Platform fee calculation (enforcing native constant treasury)
    let configured_treasury = CONFIGURED_PLATFORM_TREASURY;

    let route_source = req.selected_route_source.trim().to_lowercase();
    let (
        mut instructions,
        estimated_output_atomic,
        minimum_output_atomic,
        platform_fee_atomic,
        venue_fee_atomic,
        rent_lamports,
        alts,
        candidate_venue,
        candidate_pool_address,
    ) = match route_source.as_str() {
        "pump" | "pump_bonding_curve" | "pump_fun_curve" | "pump_curve" | "pump_fun"
        | "pumpfun" => {
            pump::prepare_pump_candidate(&PrepareCtx {
                state: &state,
                req: &req,
                wallet,
                trade_token_mint,
                is_buy,
                current_slot,
                fee_tier,
                slippage_bps,
                priority_fee,
                cu_limit,
                configured_treasury,
                route_source: &route_source,
            })
            .await?
        }
        "pumpswap" | "pumpswap_canonical" | "pumpswap_amm" => {
            pumpswap::prepare_pumpswap_candidate(&PrepareCtx {
                state: &state,
                req: &req,
                wallet,
                trade_token_mint,
                is_buy,
                current_slot,
                fee_tier,
                slippage_bps,
                priority_fee,
                cu_limit,
                configured_treasury,
                route_source: &route_source,
            })
            .await?
        }
        "launchlab" | "raydium_launchlab" => {
            launchlab::prepare_launchlab_candidate(&PrepareCtx {
                state: &state,
                req: &req,
                wallet,
                trade_token_mint,
                is_buy,
                current_slot,
                fee_tier,
                slippage_bps,
                priority_fee,
                cu_limit,
                configured_treasury,
                route_source: &route_source,
            })
            .await?
        }
        "jupiter" | "jupiter_v2_order" | "jupiter_v6" | "jupiter_swap" | "raydium"
        | "raydium_clmm" | "raydium_cpmm" | "raydium_amm" => {
            jupiter::prepare_jupiter_candidate(&PrepareCtx {
                state: &state,
                req: &req,
                wallet,
                trade_token_mint,
                is_buy,
                current_slot,
                fee_tier,
                slippage_bps,
                priority_fee,
                cu_limit,
                configured_treasury,
                route_source: &route_source,
            })
            .await?
        }
        other => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Route source '{}' is not supported for transaction preparation in Phase 3. Only Pump.fun, PumpSwap, and Jupiter native routes are available for candidate preparation.",
                        other
                    )
                })),
            ));
        }
    };
    let tip_lamports = req
        .jito_tip_lamports
        .as_deref()
        .unwrap_or("10000")
        .parse::<u64>()
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Jito tip must be a valid lamport u64 integer"})),
            )
        })?;
    if tip_lamports < 1_000 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Jito bundle tip minimum is 1,000 lamports"})),
        ));
    }
    let tip_account = crate::jito::select_tip_account().map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e})))
    })?;
    instructions.push(solana_sdk::system_instruction::transfer(
        &wallet,
        &tip_account,
        tip_lamports,
    ));

    // Compile message into VersionedTransaction (v0)
    let message =
        Message::try_compile(&wallet, &instructions, &alts, recent_blockhash).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
        })?;
    if !message.account_keys.iter().any(|key| *key == tip_account) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Jito tip account must be a static message key, not ALT loaded"})),
        ));
    }

    let versioned_msg = VersionedMessage::V0(message);
    let tx = VersionedTransaction {
        signatures: vec![solana_sdk::signature::Signature::default()],
        message: versioned_msg,
    };

    let tx_bytes = bincode::serialize(&tx).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
    })?;

    let unsigned_tx_base64 = base64::engine::general_purpose::STANDARD.encode(&tx_bytes);

    let (created_at, expires_at) = current_iso8601_timestamps();
    let candidate_id = format!("candidate_{}_{}", trade_token_mint, rand::random::<u32>());

    let mut summary = extract_tx_summary(
        &tx,
        &wallet,
        &trade_token_mint,
        &configured_treasury,
        fee_tier.rate_bps(),
        platform_fee_atomic,
        venue_fee_atomic,
        rent_lamports,
        req.input_amount_atomic,
        is_buy,
        now.saturating_sub(req.quoted_at_unix_ms),
        &alts,
    );
    summary.total_sol_required_atomic = summary
        .total_sol_required_atomic
        .checked_add(tip_lamports)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Total SOL requirement overflow"})),
            )
        })?;

    Ok(Json(PreparedSwapCandidate {
        candidate_id,
        selected_route_source: req.selected_route_source,
        venue: candidate_venue,
        pool_address: candidate_pool_address,
        input_mint: req.input_mint,
        output_mint: req.output_mint,
        input_amount_atomic: req.input_amount_atomic,
        estimated_output_atomic,
        minimum_output_atomic,
        slippage_bps,
        recent_blockhash: recent_blockhash.to_string(),
        last_valid_block_height,
        state_slot: current_slot,
        created_at,
        expires_at,
        unsigned_tx_base64,
        summary,
        jito_tip_lamports: tip_lamports,
        jito_tip_recipient: Some(tip_account.to_string()),
        order_trigger_leg: None,
        address_lookup_tables: alts
            .iter()
            .map(|a| shared_types::swap::AddressLookupTableEntry {
                key: a.key.to_string(),
                addresses: a.addresses.iter().map(|p| p.to_string()).collect(),
            })
            .collect(),
    }))
}
