use axum::Json;
use axum::http::StatusCode;
use serde_json::json;
use shared_types::fee::compute_fee;
use crate::jupiter::{
    JupiterClient, assemble_jupiter_instructions, extract_alt_addresses,
    extract_jupiter_venue_and_pool, fetch_address_lookup_tables,
};
use super::{PrepareCtx, PreparedVenueResult, WSOL_MINT_STR};

pub(super) async fn prepare_jupiter_candidate(ctx: &PrepareCtx<'_>) -> PreparedVenueResult {
    Ok({
            let jupiter = JupiterClient::from_env();

            let is_raydium_requested = ctx.req.venue.to_lowercase().contains("raydium")
                || ctx.req.selected_route_source.to_lowercase().contains("raydium");
            let dex_filter = if is_raydium_requested {
                Some("&dexes=Raydium,Raydium%20CLMM,Raydium%20CP")
            } else {
                None
            };

            let (est_out, min_out, fee_lamports, build_data) = if ctx.is_buy {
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

                let (est, b_data) = jupiter
                    .fetch_build(
                        WSOL_MINT_STR,
                        &ctx.trade_token_mint.to_string(),
                        swap_in,
                        &ctx.wallet,
                        ctx.slippage_bps,
                        dex_filter,
                    )
                    .await
                    .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))))?;

                let min = if ctx.slippage_bps >= 10_000 {
                    0u64
                } else {
                    ((est as u128 * (10_000u128 - ctx.slippage_bps as u128)) / 10_000u128) as u64
                };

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

                (est, min, fee, b_data)
            } else {
                let (est_gross, b_data) = jupiter
                    .fetch_build(
                        &ctx.trade_token_mint.to_string(),
                        WSOL_MINT_STR,
                        ctx.req.input_amount_atomic,
                        &ctx.wallet,
                        ctx.slippage_bps,
                        dex_filter,
                    )
                    .await
                    .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))))?;

                let min_gross = if ctx.slippage_bps >= 10_000 {
                    0u64
                } else {
                    ((est_gross as u128 * (10_000u128 - ctx.slippage_bps as u128)) / 10_000u128) as u64
                };

                let fee = compute_fee(min_gross, ctx.fee_tier.rate_bps()).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                })?;

                let net_min = min_gross.saturating_sub(fee);
                let net_est = est_gross
                    .saturating_sub(compute_fee(est_gross, ctx.fee_tier.rate_bps()).unwrap_or(0));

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

                (net_est, net_min, fee, b_data)
            };

            let ixs = assemble_jupiter_instructions(
                &build_data,
                &ctx.wallet,
                &ctx.configured_treasury,
                ctx.is_buy,
                fee_lamports,
                ctx.cu_limit,
                ctx.priority_fee,
            )
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
            })?;

            let alt_addresses = extract_alt_addresses(&build_data);
            let alts = fetch_address_lookup_tables(&ctx.state.inner.rpc_url, &alt_addresses)
                .await
                .map_err(|e| {
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": format!("Failed to fetch ALTs: {}", e) })),
                    )
                })?;

            let (actual_venue, extracted_pool_address, dex_labels) =
                extract_jupiter_venue_and_pool(&build_data);

            // Raydium verification: fail closed if Raydium was requested but routePlan does not confirm Raydium pools
            if is_raydium_requested {
                if dex_labels.is_empty()
                    || !dex_labels
                        .iter()
                        .any(|l| l.to_lowercase().contains("raydium"))
                {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": format!(
                                "Requested Raydium route, but Jupiter quote routePlan did not confirm Raydium pool execution: labels={:?}",
                                dex_labels
                            )
                        })),
                    ));
                }
            }

            let final_pool_address = extracted_pool_address.or_else(|| ctx.req.pool_address.clone());

            (
                ixs,
                est_out,
                min_out,
                fee_lamports,
                None,
                0u64,
                alts,
                actual_venue,
                final_pool_address,
            )
    })
}
