use axum::Json;
use axum::http::StatusCode;
use serde_json::json;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::system_instruction;
use std::str::FromStr;
use shared_types::fee::compute_fee;
use super::pumpswap_rpc::fetch_pumpswap_pool_and_vaults;
use super::{PrepareCtx, PreparedVenueResult, WSOL_MINT_STR};

pub(super) async fn prepare_pumpswap_candidate(ctx: &PrepareCtx<'_>) -> PreparedVenueResult {
    let wsol = Pubkey::from_str(WSOL_MINT_STR).unwrap();
    Ok(
        {
            let preferred_pool_pk = ctx.req
                .pool_address
                .as_ref()
                .and_then(|p| p.parse::<Pubkey>().ok());
            let (
                pool_state,
                base_reserve,
                quote_reserve,
                base_token_program,
                quote_token_program,
                pumpswap_fee_bps,
                _,
            ) = fetch_pumpswap_pool_and_vaults(
                &ctx.state.inner.rpc_url,
                &ctx.trade_token_mint,
                &wsol,
                preferred_pool_pk.as_ref(),
                ctx.current_slot,
            )
            .await
            .map_err(|e| {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("Failed to fetch PumpSwap pool ctx.state: {}", e) })),
                )
            })?;

            let mut ixs = Vec::new();
            ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(ctx.cu_limit));
            ixs.push(ComputeBudgetInstruction::set_compute_unit_price(
                ctx.priority_fee,
            ));

            let effective_quote_reserve = pool_state
                .effective_quote_reserve(quote_reserve)
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("{:?}", e) })),
                    )
                })?;

            let (est_out, min_out, fee_lamports, venue_fee) = if ctx.is_buy {
                let fee =
                    compute_fee(ctx.req.input_amount_atomic, ctx.fee_tier.rate_bps()).map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": e.to_string() })),
                        )
                    })?;
                let swap_in = ctx.req.input_amount_atomic.saturating_sub(fee);
                if swap_in == 0 {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Input amount too small after platform fee" })),
                    ));
                }

                let est = protocol_pumpswap::pool::calculate_amm_buy(
                    swap_in,
                    base_reserve,
                    effective_quote_reserve,
                    pumpswap_fee_bps,
                )
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("{:?}", e) })),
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

                let venue_f = (swap_in * pumpswap_fee_bps) / 10_000;

                ixs.push(system_instruction::transfer(
                    &ctx.wallet,
                    &ctx.configured_treasury,
                    fee,
                ));

                let buy_ixs = protocol_pumpswap::instructions::build_pumpswap_buy_instructions(
                    &pool_state,
                    &ctx.wallet,
                    min,
                    swap_in,
                    &base_token_program,
                    &quote_token_program,
                );
                ixs.extend(buy_ixs);

                (est, min, fee, Some(venue_f))
            } else {
                let est_gross = protocol_pumpswap::pool::calculate_amm_sell(
                    ctx.req.input_amount_atomic,
                    base_reserve,
                    effective_quote_reserve,
                    pumpswap_fee_bps,
                )
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("{:?}", e) })),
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

                let venue_f = (est_gross * pumpswap_fee_bps) / 10_000;

                // 1. Swap sell instruction executed first so user ctx.wallet receives SOL proceeds
                let sell_ixs = protocol_pumpswap::instructions::build_pumpswap_sell_instructions(
                    &pool_state,
                    &ctx.wallet,
                    ctx.req.input_amount_atomic,
                    gross_min_bound,
                    &base_token_program,
                    &quote_token_program,
                );
                ixs.extend(sell_ixs);

                // 2. Fee deduction transfer executed second, deducting platform fee from trade proceeds
                ixs.push(system_instruction::transfer(
                    &ctx.wallet,
                    &ctx.configured_treasury,
                    fee,
                ));

                (net_est, net_min, fee, Some(venue_f))
            };

            let rent = if ctx.is_buy { 2_039_280u64 } else { 0u64 };
            let alts: Vec<AddressLookupTableAccount> = Vec::new();
            (
                ixs,
                est_out,
                min_out,
                fee_lamports,
                venue_fee,
                rent,
                alts,
                ctx.req.venue.clone(),
                ctx.req.pool_address.clone(),
            )
        }
    )
}
