use serde_json::{Value, json};
use shared_types::fee::compute_fee;
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;

use super::{
    CompareSide, FeeBreakdown, RouteQuote, WSOL_MINT, fail_quote, now_ms,
};
pub(super) async fn launchlab_quote(
    client: &reqwest::Client,
    rpc_url: &str,
    mint: &Pubkey,
    side: &CompareSide,
    amount: u64,
    platform_bps: u16,
) -> RouteQuote {
    let wsol = Pubkey::from_str(WSOL_MINT).expect("Valid WSOL mint");
    let (in_mint, out_mint) = match side {
        CompareSide::Buy => (WSOL_MINT.to_string(), mint.to_string()),
        CompareSide::Sell => (mint.to_string(), WSOL_MINT.to_string()),
    };

    let slot_req = json!({ "jsonrpc": "2.0", "id": 1, "method": "getSlot", "params": [{ "commitment": "confirmed" }] });
    let current_slot = match client.post(rpc_url).json(&slot_req).send().await {
        Ok(res) => match res.json::<Value>().await {
            Ok(v) => match v.get("result").and_then(|r| r.as_u64()) {
                Some(s) => s,
                None => {
                    return fail_quote(
                        "launchlab",
                        "Raydium LaunchLab",
                        &in_mint,
                        &out_mint,
                        amount,
                        "Could not verify LaunchLab state freshness: getSlot failed",
                    );
                }
            },
            Err(e) => {
                return fail_quote(
                    "launchlab",
                    "Raydium LaunchLab",
                    &in_mint,
                    &out_mint,
                    amount,
                    format!("RPC getSlot parse error: {e}"),
                );
            }
        },
        Err(e) => {
            return fail_quote(
                "launchlab",
                "Raydium LaunchLab",
                &in_mint,
                &out_mint,
                amount,
                format!("RPC getSlot failed: {e}"),
            );
        }
    };

    let (pool_state, total_fee_rate_ppm, _base_prog, transfer_fee, state_slot) =
        match crate::routes::swap::fetch_launchlab_pool_and_configs(
            rpc_url,
            mint,
            &wsol,
            None,
            current_slot,
        )
        .await
        {
            Ok(res) => res,
            Err(e) => {
                return fail_quote(
                    "launchlab",
                    "Raydium LaunchLab",
                    &in_mint,
                    &out_mint,
                    amount,
                    e,
                );
            }
        };

    let venue_fee_bps = (total_fee_rate_ppm / 100) as u64;
    let (gross, net, platform_fee, venue_fee_atomic) = match side {
        CompareSide::Buy => {
            let platform_fee = match compute_fee(amount, platform_bps) {
                Ok(f) => f,
                Err(e) => {
                    return fail_quote(
                        "launchlab",
                        "Raydium LaunchLab",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let swap_in = amount.saturating_sub(platform_fee);
            let net_tokens = match protocol_launchlab::curve_math::calculate_buy_amount_out(
                &pool_state,
                swap_in,
                total_fee_rate_ppm,
                transfer_fee,
            ) {
                Ok(v) => v,
                Err(e) => {
                    return fail_quote(
                        "launchlab",
                        "Raydium LaunchLab",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let gross_tokens = match protocol_launchlab::curve_math::calculate_buy_amount_out(
                &pool_state,
                amount,
                total_fee_rate_ppm,
                transfer_fee,
            ) {
                Ok(v) => v,
                Err(_) => net_tokens,
            };
            let venue_fee = protocol_launchlab::curve_math::ceil_div(
                swap_in as u128 * total_fee_rate_ppm as u128,
                protocol_launchlab::curve_math::FEE_RATE_DENOMINATOR,
            )
            .unwrap_or(0) as u64;
            (gross_tokens, net_tokens, platform_fee, venue_fee)
        }
        CompareSide::Sell => {
            let gross_sol = match protocol_launchlab::curve_math::calculate_sell_amount_out(
                &pool_state,
                amount,
                total_fee_rate_ppm,
                transfer_fee,
            ) {
                Ok(v) => v,
                Err(e) => {
                    return fail_quote(
                        "launchlab",
                        "Raydium LaunchLab",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let platform_fee = match compute_fee(gross_sol, platform_bps) {
                Ok(f) => f,
                Err(e) => {
                    return fail_quote(
                        "launchlab",
                        "Raydium LaunchLab",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let net_sol = gross_sol.saturating_sub(platform_fee);
            let venue_fee = protocol_launchlab::curve_math::ceil_div(
                gross_sol as u128 * total_fee_rate_ppm as u128,
                protocol_launchlab::curve_math::FEE_RATE_DENOMINATOR,
            )
            .unwrap_or(0) as u64;
            (gross_sol, net_sol, platform_fee, venue_fee)
        }
    };

    RouteQuote {
        source: "launchlab".into(),
        venue: "Raydium LaunchLab".into(),
        pool_address: Some(pool_state.pool_address.to_string()),
        input_mint: in_mint,
        output_mint: out_mint,
        input_amount_atomic: amount,
        gross_output_atomic: Some(gross),
        net_output_atomic: Some(net),
        price_impact_pct: None,
        venue_fee_bps: Some(venue_fee_bps as u16),
        platform_fee_atomic: Some(platform_fee),
        fee_breakdown: Some(FeeBreakdown {
            venue_fee_bps: Some(venue_fee_bps as u16),
            venue_fee_atomic: Some(venue_fee_atomic),
            platform_fee_bps: platform_bps,
            platform_fee_atomic: platform_fee,
        }),
        state_slot: Some(state_slot),
        quoted_at_unix_ms: now_ms(),
        status: "estimated".into(),
        error: None,
        reason_unavailable: None,
    }
}

