use axum::Json;
use axum::http::StatusCode;
use base64::Engine;
use serde_json::json;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::system_instruction;
use shared_types::fee::compute_fee;
use shared_types::platform::Platform;
use shared_types::token::TokenInfo;
use std::str::FromStr;
use super::WSOL_MINT_STR;
use super::{PrepareCtx, PreparedVenueResult};

pub(super) async fn prepare_pump_candidate(ctx: &PrepareCtx<'_>) -> PreparedVenueResult {
    let wsol = Pubkey::from_str(WSOL_MINT_STR).unwrap();
    Ok(
        {
            let (curve_pda, curve_state, _curve_slot) = fetch_pump_curve_account(
                &ctx.state.inner.rpc_url,
                &ctx.trade_token_mint,
                ctx.current_slot,
            )
            .await
            .map_err(|e| {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("Failed to fetch pump curve ctx.state: {}", e) })),
                )
            })?;

            if curve_state.complete {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": format!(
                            "Bonding curve for mint {} has completed (graduated). Route candidate cannot be prepared on bonding curve; please select PumpSwap AMM.",
                            ctx.trade_token_mint
                        )
                    })),
                ));
            }

            let token_info = TokenInfo {
                name: "Pump Token".to_string(),
                symbol: "PUMP".to_string(),
                uri: "https://pump.fun".to_string(),
                mint: ctx.trade_token_mint,
                platform: Platform::PumpFun,
                bonding_curve: Some(curve_pda),
                quote_mint: wsol,
                quote_token_program: spl_token::id(),
                base_token_program: spl_token::id(),
                creator: None,
                creator_vault: None,
                is_mayhem_mode: false,
                is_cashback_coin: false,
                is_holder_reward: false,
                creator_fee_bps: 0,
                transfer_fee_bps: 0,
                virtual_token_reserves: Some(curve_state.virtual_token_reserves),
                virtual_quote_reserves: Some(curve_state.virtual_quote_reserves),
                real_token_reserves: Some(curve_state.real_token_reserves),
            };

            let mut ixs = Vec::new();
            ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(ctx.cu_limit));
            ixs.push(ComputeBudgetInstruction::set_compute_unit_price(
                ctx.priority_fee,
            ));

            let (est_out, min_out, fee_lamports) = if ctx.is_buy {
                let fee =
                    compute_fee(ctx.req.input_amount_atomic, ctx.fee_tier.rate_bps()).map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": e.to_string() })),
                        )
                    })?;

                let est = protocol_pump::curve::calculate_buy_tokens_out(
                    ctx.req.input_amount_atomic,
                    curve_state.virtual_token_reserves,
                    curve_state.virtual_quote_reserves,
                )
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;

                let calculated_min = protocol_pump::curve::apply_slippage_min(est, ctx.slippage_bps);

                if est < ctx.req.expected_minimum_output_atomic {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": format!(
                                "Adverse price movement: fresh on-chain estimated output ({} atomic) is lower than selected route quote minimum ({} atomic). Market conditions changed; please refresh route quote.",
                                est, ctx.req.expected_minimum_output_atomic
                            )
                        })),
                    ));
                }
                let min = calculated_min;

                ixs.push(system_instruction::transfer(
                    &ctx.wallet,
                    &ctx.configured_treasury,
                    fee,
                ));

                let buy_ixs = protocol_pump::instructions::build_buy_v2_instructions(
                    &token_info,
                    &ctx.wallet,
                    min,
                    ctx.req.input_amount_atomic,
                );
                ixs.extend(buy_ixs);

                (est, min, fee)
            } else {
                let est_gross = protocol_pump::curve::calculate_sell_quote_out(
                    ctx.req.input_amount_atomic,
                    curve_state.virtual_token_reserves,
                    curve_state.virtual_quote_reserves,
                )
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;

                let calculated_min_gross =
                    protocol_pump::curve::apply_slippage_min(est_gross, ctx.slippage_bps);
                let rate_bps = ctx.fee_tier.rate_bps();

                let fresh_fee = compute_fee(calculated_min_gross, rate_bps).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;
                let est_fee = compute_fee(est_gross, rate_bps).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;

                let net_est = est_gross.saturating_sub(est_fee);
                let _calculated_net_min = calculated_min_gross.saturating_sub(fresh_fee);

                if net_est < ctx.req.expected_minimum_output_atomic {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": format!(
                                "Adverse price movement: fresh on-chain net estimated output ({} atomic) is lower than selected route quote minimum ({} atomic). Market conditions changed; please refresh route quote.",
                                net_est, ctx.req.expected_minimum_output_atomic
                            )
                        })),
                    ));
                }
                let net_min = ctx.req.expected_minimum_output_atomic;

                // Derive the gross minimum bound from the bound net minimum and calculate the fee from that encoded gross bound,
                // ensuring that even after favorable price movement, the server and native validator agree on the exact allowed fee.
                let gross_min_bound = if rate_bps >= 10_000 {
                    net_min
                } else {
                    let divisor = 10_000u128 - rate_bps as u128;
                    let gross_u128 = (net_min as u128 * 10_000u128 + (divisor - 1)) / divisor;
                    u64::try_from(gross_u128).map_err(|_| {
                            (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": "Overflow calculating gross minimum output bound from net minimum and platform fee"
                                })),
                            )
                        })?
                };

                let fee = compute_fee(gross_min_bound, rate_bps).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;

                // 1. Swap sell instruction executed first so user ctx.wallet receives SOL proceeds
                let sell_ixs = protocol_pump::instructions::build_sell_v2_instructions(
                    &token_info,
                    &ctx.wallet,
                    ctx.req.input_amount_atomic,
                    gross_min_bound,
                );
                ixs.extend(sell_ixs);

                // 2. Fee deduction transfer executed second, deducting platform fee from trade proceeds
                ixs.push(system_instruction::transfer(
                    &ctx.wallet,
                    &ctx.configured_treasury,
                    fee,
                ));

                (net_est, net_min, fee)
            };

            let rent = if ctx.is_buy { 2_039_280u64 } else { 0u64 };
            let alts: Vec<AddressLookupTableAccount> = Vec::new();
            (
                ixs,
                est_out,
                min_out,
                fee_lamports,
                None,
                rent,
                alts,
                ctx.req.venue.clone(),
                ctx.req.pool_address.clone(),
            )
        }
    )
}
/// Fetch real bonding curve state for Pump.fun, validating program owner and slot freshness.
async fn fetch_pump_curve_account(
    rpc_url: &str,
    mint: &Pubkey,
    current_slot: u64,
) -> Result<(Pubkey, protocol_pump::curve::BondingCurveAccount, u64), String> {
    let (curve_pda, _) = protocol_pump::addresses::find_bonding_curve(mint);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(5000))
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", e))?;

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getAccountInfo",
        "params": [
            curve_pda.to_string(),
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let res = client
        .post(rpc_url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC account fetch failed for curve {}: {}", curve_pda, e))?;

    if !res.status().is_success() {
        return Err(format!("RPC returned HTTP error status: {}", res.status()));
    }

    let json = res
        .json::<serde_json::Value>()
        .await
        .map_err(|e| format!("Failed to parse RPC response: {}", e))?;

    if let Some(err) = json.get("error") {
        return Err(format!("RPC error response: {}", err));
    }

    let value = &json["result"]["value"];
    if value.is_null() {
        return Err(format!(
            "Bonding curve account ({}) does not exist on-chain for mint {}.",
            curve_pda, mint
        ));
    }

    // Verify program owner is Pump.fun program
    let owner_str = value["owner"].as_str().unwrap_or_default();
    if owner_str != protocol_pump::addresses::PUMP_PROGRAM.to_string() {
        return Err(format!(
            "Bonding curve account ({}) has unexpected owner: expected {}, got {}",
            curve_pda,
            protocol_pump::addresses::PUMP_PROGRAM,
            owner_str
        ));
    }

    let curve_slot = json["result"]["context"]["slot"].as_u64().unwrap_or(0);
    let max_future_drift = crate::routes::compare::MAX_CROSS_READ_SLOT_DRIFT;
    if curve_slot > current_slot && curve_slot - current_slot > max_future_drift {
        return Err(format!(
            "Pump.fun bonding curve state slot is in the future beyond allowed drift: curve slot {}, current slot {}",
            curve_slot, current_slot
        ));
    }
    let effective_current_slot = std::cmp::max(current_slot, curve_slot);
    if !crate::routes::compare::rpc_slot_is_fresh(curve_slot, effective_current_slot) {
        return Err(format!(
            "Pump.fun bonding curve state is stale (curve slot {}, current slot {})",
            curve_slot, current_slot
        ));
    }

    let data_arr = value["data"]
        .as_array()
        .ok_or_else(|| "Invalid account data format in RPC response".to_string())?;

    let b64_str = data_arr
        .get(0)
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing base64 data string in account data array".to_string())?;

    let data_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64_str)
        .map_err(|e| format!("Failed to decode base64 bonding curve data: {}", e))?;

    let curve_account = protocol_pump::curve::BondingCurveAccount::try_from_slice(&data_bytes)
        .map_err(|e| format!("Failed to decode bonding curve account: {:?}", e))?;

    Ok((curve_pda, curve_account, curve_slot))
}

