use base64::Engine;
use serde_json::{Value, json};
use shared_types::fee::compute_fee;
use solana_sdk::pubkey::Pubkey;

use super::{
    CompareSide, FeeBreakdown, MAX_CROSS_READ_SLOT_DRIFT, RouteQuote, WSOL_MINT, fail_quote, now_ms,
    rpc_slot_is_fresh,
};
pub(super) async fn pump_curve_quote(
    client: &reqwest::Client,
    rpc_url: &str,
    mint: &Pubkey,
    side: &CompareSide,
    amount: u64,
    fee_bps: u16,
    platform_bps: u16,
) -> RouteQuote {
    let (in_mint, out_mint) = match side {
        CompareSide::Buy => (WSOL_MINT.to_string(), mint.to_string()),
        CompareSide::Sell => (mint.to_string(), WSOL_MINT.to_string()),
    };

    let (curve, _) = protocol_pump::addresses::find_bonding_curve(mint);
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getAccountInfo",
        "params": [
            curve.to_string(),
            {
                "encoding": "base64",
                "commitment": "confirmed"
            }
        ]
    });

    let response = match client.post(rpc_url).json(&request).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            return fail_quote(
                "pump_curve",
                "Pump.fun Bonding Curve",
                &in_mint,
                &out_mint,
                amount,
                format!("RPC returned HTTP {}", r.status()),
            );
        }
        Err(e) => {
            return fail_quote(
                "pump_curve",
                "Pump.fun Bonding Curve",
                &in_mint,
                &out_mint,
                amount,
                format!("RPC request failed: {e}"),
            );
        }
    };

    let value: Value = match response.json().await {
        Ok(v) => v,
        Err(e) => {
            return fail_quote(
                "pump_curve",
                "Pump.fun Bonding Curve",
                &in_mint,
                &out_mint,
                amount,
                format!("Invalid RPC response: {e}"),
            );
        }
    };

    if let Some(err) = value.get("error") {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            format!("RPC error: {err}"),
        );
    }

    let state = &value["result"]["value"];
    if state.is_null() {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            "Bonding curve account does not exist on-chain",
        );
    }

    let data = state["data"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_str);

    let Some(data) = data else {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            "Bonding curve account data is missing",
        );
    };

    let bytes = match base64::engine::general_purpose::STANDARD.decode(data) {
        Ok(b) => b,
        Err(e) => {
            return fail_quote(
                "pump_curve",
                "Pump.fun Bonding Curve",
                &in_mint,
                &out_mint,
                amount,
                format!("Invalid curve account base64: {e}"),
            );
        }
    };

    let curve_state = match protocol_pump::curve::BondingCurveAccount::try_from_slice(&bytes) {
        Ok(s) => s,
        Err(e) => {
            return fail_quote(
                "pump_curve",
                "Pump.fun Bonding Curve",
                &in_mint,
                &out_mint,
                amount,
                format!("Curve decode failed: {e}"),
            );
        }
    };

    if curve_state.complete {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            "Curve has graduated; direct bonding-curve quote is unavailable",
        );
    }

    let state_slot = value["result"]["context"]["slot"].as_u64();
    let Some(state_slot) = state_slot else {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            "RPC response omitted the curve state slot",
        );
    };

    let slot_request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "getSlot",
        "params": [{"commitment": "confirmed"}]
    });

    let current_slot = match client.post(rpc_url).json(&slot_request).send().await {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => v.get("result").and_then(Value::as_u64),
            Err(_) => None,
        },
        _ => None,
    };

    let Some(current_slot) = current_slot else {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            "Could not verify bonding-curve state freshness",
        );
    };

    let max_future_drift = MAX_CROSS_READ_SLOT_DRIFT;
    if state_slot > current_slot && state_slot - current_slot > max_future_drift {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            format!(
                "Bonding-curve state slot is in future beyond allowed drift: state slot {state_slot}, current slot {current_slot}"
            ),
        );
    }
    let effective_current_slot = std::cmp::max(current_slot, state_slot);
    if !rpc_slot_is_fresh(state_slot, effective_current_slot) {
        return fail_quote(
            "pump_curve",
            "Pump.fun Bonding Curve",
            &in_mint,
            &out_mint,
            amount,
            format!(
                "Bonding-curve state is stale (state slot {state_slot}, current slot {current_slot})"
            ),
        );
    }

    let (gross, venue_fee_atomic, platform_fee, price_impact_pct) = match side {
        CompareSide::Buy => {
            let platform = match compute_fee(amount, platform_bps) {
                Ok(v) => v,
                Err(e) => {
                    return fail_quote(
                        "pump_curve",
                        "Pump.fun Bonding Curve",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let spendable = amount.saturating_sub(platform);
            let venue_fee = (spendable as u128 * fee_bps as u128 / 10_000) as u64;
            let curve_input = spendable.saturating_sub(venue_fee);
            let tokens_out = match curve_state.calculate_buy_tokens_out(curve_input) {
                Ok(out) => out,
                Err(e) => {
                    return fail_quote(
                        "pump_curve",
                        "Pump.fun Bonding Curve",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };

            let spot = curve_state.spot_price(9).unwrap_or(0.0);
            let impact = if spot > 0.0 && tokens_out > 0 {
                let effective_sol_per_token =
                    (curve_input as f64 / 1e9) / (tokens_out as f64 / 1e6);
                let pct = ((effective_sol_per_token - spot) / spot) * 100.0;
                Some(pct.max(0.0))
            } else {
                None
            };

            (tokens_out, Some(venue_fee), platform, impact)
        }
        CompareSide::Sell => {
            let gross_before_fee = match curve_state.calculate_sell_quote_out(amount) {
                Ok(v) => v,
                Err(e) => {
                    return fail_quote(
                        "pump_curve",
                        "Pump.fun Bonding Curve",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let venue_fee = (gross_before_fee as u128 * fee_bps as u128 / 10_000) as u64;
            let after_venue = gross_before_fee.saturating_sub(venue_fee);
            let platform = match compute_fee(after_venue, platform_bps) {
                Ok(v) => v,
                Err(e) => {
                    return fail_quote(
                        "pump_curve",
                        "Pump.fun Bonding Curve",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };

            let spot = curve_state.spot_price(9).unwrap_or(0.0);
            let impact = if spot > 0.0 && amount > 0 {
                let effective_sol_per_token =
                    (gross_before_fee as f64 / 1e9) / (amount as f64 / 1e6);
                let pct = ((spot - effective_sol_per_token) / spot) * 100.0;
                Some(pct.max(0.0))
            } else {
                None
            };

            (after_venue, Some(venue_fee), platform, impact)
        }
    };

    let net = if matches!(side, CompareSide::Sell) {
        gross.saturating_sub(platform_fee)
    } else {
        gross
    };

    let fee_breakdown = FeeBreakdown {
        venue_fee_bps: Some(fee_bps),
        venue_fee_atomic,
        platform_fee_bps: platform_bps,
        platform_fee_atomic: platform_fee,
    };

    RouteQuote {
        source: "pump_fun_curve".into(),
        venue: "Pump.fun Bonding Curve".into(),
        pool_address: Some(curve.to_string()),
        input_mint: in_mint,
        output_mint: out_mint,
        input_amount_atomic: amount,
        gross_output_atomic: Some(gross),
        net_output_atomic: Some(net),
        price_impact_pct,
        venue_fee_bps: Some(fee_bps),
        platform_fee_atomic: Some(platform_fee),
        fee_breakdown: Some(fee_breakdown),
        state_slot: Some(state_slot),
        quoted_at_unix_ms: now_ms(),
        status: "estimated".into(),
        error: None,
        reason_unavailable: None,
    }
}

