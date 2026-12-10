use serde_json::Value;
use shared_types::fee::compute_fee;

use super::{
    CompareSide, FeeBreakdown, JUPITER_ORDER_URL, RouteQuote, WSOL_MINT, fail_quote, now_ms,
};
pub(super) async fn jupiter_quote(
    client: &reqwest::Client,
    mint: &str,
    side: &CompareSide,
    amount: u64,
    fee_bps: u16,
) -> RouteQuote {
    let (in_mint, out_mint) = match side {
        CompareSide::Buy => (WSOL_MINT, mint),
        CompareSide::Sell => (mint, WSOL_MINT),
    };

    let (input_mint_str, output_mint_str, quote_amount) = match side {
        CompareSide::Buy => {
            let fee = match compute_fee(amount, fee_bps) {
                Ok(f) => f,
                Err(e) => {
                    return fail_quote(
                        "jupiter",
                        "Jupiter Meta-Aggregator",
                        in_mint,
                        out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            (
                WSOL_MINT.to_string(),
                mint.to_string(),
                amount.saturating_sub(fee),
            )
        }
        CompareSide::Sell => (mint.to_string(), WSOL_MINT.to_string(), amount),
    };

    if quote_amount == 0 {
        return fail_quote(
            "jupiter",
            "Jupiter Meta-Aggregator",
            in_mint,
            out_mint,
            amount,
            "Amount is too small after platform fee",
        );
    }

    let amount_string = quote_amount.to_string();
    let mut jupiter_request = client.get(JUPITER_ORDER_URL).query(&[
        ("inputMint", input_mint_str.as_str()),
        ("outputMint", output_mint_str.as_str()),
        ("amount", amount_string.as_str()),
    ]);
    if let Ok(api_key) = std::env::var("JUPITER_API_KEY") {
        if !api_key.trim().is_empty() {
            jupiter_request = jupiter_request.header("x-api-key", api_key);
        }
    }

    let response = match jupiter_request.send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            return fail_quote(
                "jupiter",
                "Jupiter Meta-Aggregator",
                in_mint,
                out_mint,
                amount,
                format!("Jupiter quote endpoint returned HTTP {}", r.status()),
            );
        }
        Err(e) => {
            return fail_quote(
                "jupiter",
                "Jupiter Meta-Aggregator",
                in_mint,
                out_mint,
                amount,
                format!("Jupiter request failed: {e}"),
            );
        }
    };

    let body: Value = match response.json().await {
        Ok(v) => v,
        Err(e) => {
            return fail_quote(
                "jupiter",
                "Jupiter Meta-Aggregator",
                in_mint,
                out_mint,
                amount,
                format!("Invalid Jupiter response JSON: {e}"),
            );
        }
    };

    let out = match body
        .get("outAmount")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
    {
        Some(v) if v > 0 => v,
        _ => {
            return fail_quote(
                "jupiter",
                "Jupiter Meta-Aggregator",
                in_mint,
                out_mint,
                amount,
                body.get("errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("Jupiter returned no valid output amount"),
            );
        }
    };

    let platform_fee = if matches!(side, CompareSide::Sell) {
        match compute_fee(out, fee_bps) {
            Ok(f) => f,
            Err(e) => {
                return fail_quote(
                    "jupiter",
                    "Jupiter Meta-Aggregator",
                    in_mint,
                    out_mint,
                    amount,
                    e.to_string(),
                );
            }
        }
    } else {
        amount.saturating_sub(quote_amount)
    };

    let net = if matches!(side, CompareSide::Sell) {
        out.saturating_sub(platform_fee)
    } else {
        out
    };

    let router_name = body
        .get("router")
        .and_then(Value::as_str)
        .unwrap_or("Metis Router");

    // Extract primary venue and pool address from Jupiter's routePlan if available
    let pool_address = body
        .get("routePlan")
        .and_then(Value::as_array)
        .and_then(|plans| plans.first())
        .and_then(|p| p.get("swapInfo"))
        .and_then(|s| s.get("ammKey"))
        .and_then(Value::as_str)
        .map(|s| s.to_string());

    let venue_label = body
        .get("routePlan")
        .and_then(Value::as_array)
        .and_then(|plans| plans.first())
        .and_then(|p| p.get("swapInfo"))
        .and_then(|s| s.get("label"))
        .and_then(Value::as_str)
        .unwrap_or(router_name);

    // Parse price impact: handle both `priceImpact` (numeric %) and `priceImpactPct` (string) as documented by Jupiter
    let price_impact_pct = if let Some(impact_val) = body.get("priceImpact") {
        if let Some(f) = impact_val.as_f64() {
            Some(f.abs())
        } else if let Some(s) = impact_val.as_str() {
            s.parse::<f64>().ok().map(|v| v.abs())
        } else {
            None
        }
    } else if let Some(impact_pct_val) = body.get("priceImpactPct") {
        if let Some(s) = impact_pct_val.as_str() {
            s.parse::<f64>().ok().map(|v| v.abs() * 100.0)
        } else if let Some(f) = impact_pct_val.as_f64() {
            Some(f.abs() * 100.0)
        } else {
            None
        }
    } else {
        None
    };

    let venue_fee_bps = body
        .get("feeBps")
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok());

    let fee_breakdown = FeeBreakdown {
        venue_fee_bps,
        venue_fee_atomic: None,
        platform_fee_bps: fee_bps,
        platform_fee_atomic: platform_fee,
    };

    RouteQuote {
        source: "jupiter_v2_order".into(),
        venue: format!("Jupiter ({venue_label})"),
        pool_address,
        input_mint: in_mint.into(),
        output_mint: out_mint.into(),
        input_amount_atomic: amount,
        gross_output_atomic: Some(out),
        net_output_atomic: Some(net),
        price_impact_pct,
        venue_fee_bps,
        platform_fee_atomic: Some(platform_fee),
        fee_breakdown: Some(fee_breakdown),
        state_slot: body.get("contextSlot").and_then(Value::as_u64),
        quoted_at_unix_ms: now_ms(),
        status: "estimated".into(),
        error: None,
        reason_unavailable: None,
    }
}

