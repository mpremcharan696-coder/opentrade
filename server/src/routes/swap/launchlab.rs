use axum::Json;
use axum::http::StatusCode;
use serde_json::json;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::system_instruction;
use std::str::FromStr;
use shared_types::fee::compute_fee;
use super::WSOL_MINT_STR;
use super::launchlab_rpc::fetch_launchlab_pool_and_configs;
use super::{PrepareCtx, PreparedVenueResult};

pub(super) async fn prepare_launchlab_candidate(ctx: &PrepareCtx<'_>) -> PreparedVenueResult {
    let wsol = Pubkey::from_str(WSOL_MINT_STR).unwrap();
    Ok(
        {
            let preferred_pool_pk = ctx.req
                .pool_address
                .as_ref()
                .and_then(|p| p.parse::<Pubkey>().ok());
            let (pool_state, total_fee_rate_ppm, base_token_program, transfer_fee, _) =
                fetch_launchlab_pool_and_configs(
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
                        Json(json!({ "error": format!("LaunchLab pool unavailable: {}", e) })),
                    )
                })?;

            let mut ixs = Vec::new();
            ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(ctx.cu_limit));
            ixs.push(ComputeBudgetInstruction::set_compute_unit_price(
                ctx.priority_fee,
            ));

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

                let est = protocol_launchlab::curve_math::calculate_buy_amount_out(
                    &pool_state,
                    swap_in,
                    total_fee_rate_ppm,
                    transfer_fee,
                )
                .map_err(|e| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": format!("LaunchLab buy calculation error: {}", e) })),
                    )
                })?;
                let min = if ctx.req.slippage_bps >= 10_000 {
                    0
                } else {
                    ((est as u128 * (10_000u128 - ctx.req.slippage_bps as u128)) / 10_000u128) as u64
                };
                if min < ctx.req.expected_minimum_output_atomic {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": format!(
                                "Adverse price movement: fresh LaunchLab minimum output ({} atomic) is lower than selected route quote minimum ({} atomic). Please refresh route quote.",
                                min, ctx.req.expected_minimum_output_atomic
                            )
                        })),
                    ));
                }
                let venue_f = protocol_launchlab::curve_math::ceil_div(
                    swap_in as u128 * total_fee_rate_ppm as u128,
                    protocol_launchlab::curve_math::FEE_RATE_DENOMINATOR,
                )
                .unwrap_or(0) as u64;

                ixs.push(system_instruction::transfer(
                    &ctx.wallet,
                    &ctx.configured_treasury,
                    fee,
                ));
                ixs.extend(
                    protocol_launchlab::instructions::build_launchlab_buy_instructions(
                        &pool_state,
                        &ctx.wallet,
                        swap_in,
                        min,
                        &base_token_program,
                    ),
                );
                (est, min, fee, Some(venue_f))
            } else {
                let est_gross = protocol_launchlab::curve_math::calculate_sell_amount_out(
                    &pool_state,
                    ctx.req.input_amount_atomic,
                    total_fee_rate_ppm,
                    transfer_fee,
                )
                .map_err(|e| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(
                            json!({ "error": format!("LaunchLab sell calculation error: {}", e) }),
                        ),
                    )
                })?;
                let min_gross = if ctx.req.slippage_bps >= 10_000 {
                    0
                } else {
                    ((est_gross as u128 * (10_000u128 - ctx.req.slippage_bps as u128)) / 10_000u128)
                        as u64
                };
                let fee = compute_fee(min_gross, ctx.fee_tier.rate_bps()).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;
                let est_fee = compute_fee(est_gross, ctx.fee_tier.rate_bps()).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;
                let net_min = min_gross.saturating_sub(fee);
                if net_min < ctx.req.expected_minimum_output_atomic {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": format!(
                                "Adverse price movement: fresh LaunchLab net minimum output ({} atomic) is lower than selected route quote minimum ({} atomic). Please refresh route quote.",
                                net_min, ctx.req.expected_minimum_output_atomic
                            )
                        })),
                    ));
                }
                let net_est = est_gross.saturating_sub(est_fee);
                let venue_f = protocol_launchlab::curve_math::ceil_div(
                    est_gross as u128 * total_fee_rate_ppm as u128,
                    protocol_launchlab::curve_math::FEE_RATE_DENOMINATOR,
                )
                .unwrap_or(0) as u64;

                ixs.extend(
                    protocol_launchlab::instructions::build_launchlab_sell_instructions(
                        &pool_state,
                        &ctx.wallet,
                        ctx.req.input_amount_atomic,
                        min_gross,
                        &base_token_program,
                    ),
                );
                ixs.push(system_instruction::transfer(
                    &ctx.wallet,
                    &ctx.configured_treasury,
                    fee,
                ));
                (net_est, net_min, fee, Some(venue_f))
            };

            let rent = if ctx.is_buy { 2_039_280u64 } else { 0u64 };
            (
                ixs,
                est_out,
                min_out,
                fee_lamports,
                venue_fee,
                rent,
                Vec::new(),
                "Raydium LaunchLab".to_string(),
                Some(pool_state.pool_address.to_string()),
            )
        }
    )
}
