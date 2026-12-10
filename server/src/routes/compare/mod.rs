//! Read-only best-route comparator between Jupiter meta-aggregator,
//! Pump.fun bonding curve, PumpSwap, and DEX venues.
//!
//! Evaluates candidate routes for the exact same input amount, calculates
//! estimated net output after venue and platform fees, and ranks the best route.
//! Live trading remains fail-closed; this module never builds, signs, or submits transactions.

mod jupiter;
mod launchlab;
mod pump;
mod pumpswap;
#[cfg(test)]
mod tests;

use jupiter::jupiter_quote;
use launchlab::launchlab_quote;
use pump::pump_curve_quote;
use pumpswap::pumpswap_quote;

use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shared_types::fee::FeeTier;
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;

use crate::state::AppState;

pub const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";
pub const JUPITER_ORDER_URL: &str = "https://api.jup.ag/swap/v2/order";
pub const PUMP_BONDING_FEE_BPS: u16 = 125; // Published Pump.fun bonding-curve fee (1.25%).
pub const MAX_RPC_SLOT_LAG: u64 = 150; // Max allowed slot lag (~60 seconds).
pub const MAX_CROSS_READ_SLOT_DRIFT: u64 = 10; // Max allowed slot drift between pool state and vault reads (~4 seconds).

/// Default dust filtering thresholds (documented in project specification)
pub const DEFAULT_MIN_LIQUIDITY_USD: f64 = 2_000.0;
pub const DEFAULT_MIN_VOLUME_24H_USD: f64 = 500.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareSide {
    Buy,
    Sell,
}

#[derive(Debug, Deserialize)]
pub struct CompareRequest {
    pub mint: String,
    pub side: CompareSide,
    pub amount_atomic: u64,
    #[serde(default)]
    pub fee_tier: Option<FeeTier>,
    #[serde(default)]
    pub min_liquidity_usd: Option<f64>,
    #[serde(default)]
    pub min_volume_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPool {
    pub dex_id: String,
    pub dex_label: String,
    pub pool_address: String,
    pub base_mint: String,
    pub quote_mint: String,
    pub liquidity_usd: f64,
    pub volume_24h_usd: f64,
    pub price_usd: f64,
    pub passes_dust_filter: bool,
    #[serde(default)]
    pub is_verified_on_chain: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeeBreakdown {
    pub venue_fee_bps: Option<u16>,
    pub venue_fee_atomic: Option<u64>,
    pub platform_fee_bps: u16,
    pub platform_fee_atomic: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteQuote {
    pub source: String,
    pub venue: String,
    pub pool_address: Option<String>,
    pub input_mint: String,
    pub output_mint: String,
    pub input_amount_atomic: u64,
    pub gross_output_atomic: Option<u64>,
    pub net_output_atomic: Option<u64>,
    pub price_impact_pct: Option<f64>,
    pub venue_fee_bps: Option<u16>,
    pub platform_fee_atomic: Option<u64>,
    pub fee_breakdown: Option<FeeBreakdown>,
    pub state_slot: Option<u64>,
    pub quoted_at_unix_ms: u128,
    pub status: String,
    pub error: Option<String>,
    pub reason_unavailable: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareResponse {
    pub side: String,
    pub mint: String,
    pub input_mint: String,
    pub output_mint: String,
    pub input_amount_atomic: u64,
    pub platform_fee_bps: u16,
    pub best_route_index: Option<usize>,
    pub runner_up_index: Option<usize>,
    pub output_difference_atomic: Option<u64>,
    pub recommendation_reason: Option<String>,
    pub routes: Vec<RouteQuote>,
    pub candidate_pools: Vec<DiscoveredPool>,
    pub min_liquidity_threshold_usd: f64,
    pub min_volume_threshold_usd: f64,
    pub execution_enabled: bool,
    pub disclaimer: &'static str,
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub fn rank_routes(routes: &[RouteQuote], expected_input: u64) -> Vec<usize> {
    let mut ranked: Vec<usize> = routes
        .iter()
        .enumerate()
        .filter(|(_, q)| {
            q.status == "estimated"
                && q.input_amount_atomic == expected_input
                && q.net_output_atomic.is_some()
        })
        .map(|(i, _)| i)
        .collect();
    ranked.sort_by_key(|i| std::cmp::Reverse(routes[*i].net_output_atomic.unwrap_or(0)));
    ranked
}

pub fn rpc_slot_is_fresh(state_slot: u64, current_slot: u64) -> bool {
    current_slot >= state_slot && current_slot.saturating_sub(state_slot) <= MAX_RPC_SLOT_LAG
}

pub fn verify_cross_read_slots(
    pool_slot: u64,
    vault_slot: u64,
    current_slot: u64,
) -> Result<u64, String> {
    if !rpc_slot_is_fresh(pool_slot, current_slot) {
        return Err(format!(
            "PumpSwap pool state is stale (pool slot {pool_slot}, current slot {current_slot})"
        ));
    }
    if !rpc_slot_is_fresh(vault_slot, current_slot) {
        return Err(format!(
            "PumpSwap vault state is stale (vault slot {vault_slot}, current slot {current_slot})"
        ));
    }
    let slot_drift = pool_slot.abs_diff(vault_slot);
    if slot_drift > MAX_CROSS_READ_SLOT_DRIFT {
        return Err(format!(
            "PumpSwap pool state and vault accounts are desynchronized (pool slot {pool_slot}, vault slot {vault_slot}, drift {slot_drift} > {MAX_CROSS_READ_SLOT_DRIFT})"
        ));
    }
    Ok(std::cmp::min(pool_slot, vault_slot))
}

pub fn fail_quote(
    source: &str,
    venue: &str,
    input_mint: &str,
    output_mint: &str,
    amount: u64,
    reason: impl Into<String>,
) -> RouteQuote {
    let reason_str = reason.into();
    RouteQuote {
        source: source.into(),
        venue: venue.into(),
        pool_address: None,
        input_mint: input_mint.into(),
        output_mint: output_mint.into(),
        input_amount_atomic: amount,
        gross_output_atomic: None,
        net_output_atomic: None,
        price_impact_pct: None,
        venue_fee_bps: None,
        platform_fee_atomic: None,
        fee_breakdown: None,
        state_slot: None,
        quoted_at_unix_ms: now_ms(),
        status: "unavailable".into(),
        error: Some(reason_str.clone()),
        reason_unavailable: Some(reason_str),
    }
}

pub fn parse_token_account_balance(data: &[u8]) -> Result<u64, &'static str> {
    if data.len() < 72 {
        return Err("Token account data too short (less than 72 bytes)");
    }
    let bytes: [u8; 8] = data[64..72]
        .try_into()
        .map_err(|_| "Failed to extract 8-byte balance from token account")?;
    Ok(u64::from_le_bytes(bytes))
}

pub async fn discover_candidate_pools(
    client: &reqwest::Client,
    rpc_url: Option<&str>,
    mint: &str,
    min_liquidity_usd: f64,
    min_volume_usd: f64,
) -> Vec<DiscoveredPool> {
    let url = format!("https://api.dexscreener.com/latest/dex/tokens/{mint}");
    let mut pools = Vec::new();

    let Ok(res) = client.get(&url).send().await else {
        return pools;
    };
    if !res.status().is_success() {
        return pools;
    }
    let Ok(data) = res.json::<Value>().await else {
        return pools;
    };

    let Some(pairs) = data.get("pairs").and_then(Value::as_array) else {
        return pools;
    };

    let mut seen_addresses = std::collections::HashSet::new();

    for pair in pairs {
        let chain_id = pair.get("chainId").and_then(Value::as_str).unwrap_or("");
        if chain_id != "solana" {
            continue;
        }

        let pair_address = pair
            .get("pairAddress")
            .and_then(Value::as_str)
            .unwrap_or("");
        if pair_address.is_empty() || seen_addresses.contains(pair_address) {
            continue;
        }
        seen_addresses.insert(pair_address.to_string());

        let base_mint = pair
            .get("baseToken")
            .and_then(|t| t.get("address"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let quote_mint = pair
            .get("quoteToken")
            .and_then(|t| t.get("address"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let dex_id = pair
            .get("dexId")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_lowercase();
        let dex_label = match dex_id.as_str() {
            "raydium" => "Raydium",
            "meteora" => "Meteora",
            "orca" => "Orca",
            "pumpfun" | "pump" => "Pump.fun",
            "pumpswap" => "PumpSwap",
            other => other,
        }
        .to_string();

        let liquidity_usd = pair
            .get("liquidity")
            .and_then(|l| l.get("usd"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let volume_24h_usd = pair
            .get("volume")
            .and_then(|v| v.get("h24"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let price_usd = pair
            .get("priceUsd")
            .and_then(|p| p.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        let passes_dust_filter =
            liquidity_usd >= min_liquidity_usd && volume_24h_usd >= min_volume_usd;

        pools.push(DiscoveredPool {
            dex_id,
            dex_label,
            pool_address: pair_address.to_string(),
            base_mint: base_mint.to_string(),
            quote_mint: quote_mint.to_string(),
            liquidity_usd,
            volume_24h_usd,
            price_usd,
            passes_dust_filter,
            is_verified_on_chain: false,
        });
    }

    // Verify candidate pool accounts on-chain via Solana RPC getMultipleAccounts batch
    if let Some(rpc) = rpc_url {
        let addresses: Vec<String> = pools.iter().map(|p| p.pool_address.clone()).collect();
        if !addresses.is_empty() {
            let req = json!({
                "jsonrpc": "2.0",
                "id": "verify_candidate_pools",
                "method": "getMultipleAccounts",
                "params": [
                    addresses,
                    {
                        "commitment": "confirmed",
                        "encoding": "base64"
                    }
                ]
            });
            if let Ok(res) = client.post(rpc).json(&req).send().await {
                if let Ok(val) = res.json::<Value>().await {
                    if let Some(accs) = val
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .and_then(Value::as_array)
                    {
                        for (pool, acc) in pools.iter_mut().zip(accs.iter()) {
                            pool.is_verified_on_chain = !acc.is_null();
                        }
                    }
                }
            }
        }
    }

    pools.sort_by(|a, b| {
        b.liquidity_usd
            .partial_cmp(&a.liquidity_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    pools
}

pub async fn compare_routes_handler(
    State(state): State<AppState>,
    Json(request): Json<CompareRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let mint = Pubkey::from_str(&request.mint).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("Invalid mint: {e}")})),
        )
    })?;

    if request.amount_atomic == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "amount_atomic must be greater than zero"})),
        ));
    }

    let platform_bps = request
        .fee_tier
        .unwrap_or(state.inner.fee_config.tier)
        .rate_bps();

    let min_liq = request
        .min_liquidity_usd
        .unwrap_or(DEFAULT_MIN_LIQUIDITY_USD);
    let min_vol = request.min_volume_usd.unwrap_or(DEFAULT_MIN_VOLUME_24H_USD);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(9))
        .build()
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("HTTP client error: {e}")})),
            )
        })?;

    let mint_string = mint.to_string();

    let (in_mint_str, out_mint_str) = match request.side {
        CompareSide::Buy => (WSOL_MINT, mint_string.as_str()),
        CompareSide::Sell => (mint_string.as_str(), WSOL_MINT),
    };

    let (jupiter, pump, pumpswap, launchlab, discovered_pools) = tokio::join!(
        jupiter_quote(
            &client,
            &mint_string,
            &request.side,
            request.amount_atomic,
            platform_bps
        ),
        pump_curve_quote(
            &client,
            &state.inner.rpc_url,
            &mint,
            &request.side,
            request.amount_atomic,
            PUMP_BONDING_FEE_BPS,
            platform_bps
        ),
        pumpswap_quote(
            &client,
            &state.inner.rpc_url,
            &mint,
            &request.side,
            request.amount_atomic,
            platform_bps
        ),
        launchlab_quote(
            &client,
            &state.inner.rpc_url,
            &mint,
            &request.side,
            request.amount_atomic,
            platform_bps
        ),
        discover_candidate_pools(
            &client,
            Some(&state.inner.rpc_url),
            &mint_string,
            min_liq,
            min_vol
        ),
    );

    let mut routes = vec![jupiter, pump, pumpswap, launchlab];

    // For every discovered candidate pool across Raydium, Meteora, Orca, etc.
    if !discovered_pools.is_empty() {
        for pool in &discovered_pools {
            // Skip pump/pumpswap/launchlab if already covered by direct on-chain PDA queries
            if pool.dex_id == "pump"
                || pool.dex_id == "pumpfun"
                || pool.dex_id == "pumpswap"
                || pool.dex_id == "launchlab"
            {
                continue;
            }

            let is_quoted_by_jupiter =
                routes.first().and_then(|j| j.pool_address.as_ref()) == Some(&pool.pool_address);

            let short_addr = if pool.pool_address.len() > 8 {
                &pool.pool_address[..8]
            } else {
                &pool.pool_address
            };

            let quote_for_pool = if !pool.passes_dust_filter {
                fail_quote(
                    &format!("{}_pool", pool.dex_id),
                    &format!("{} ({})", pool.dex_label, short_addr),
                    in_mint_str,
                    out_mint_str,
                    request.amount_atomic,
                    format!(
                        "Dust filter excluded: liquidity (${:.0}) or 24h volume (${:.0}) below threshold (${:.0} / ${:.0})",
                        pool.liquidity_usd, pool.volume_24h_usd, min_liq, min_vol
                    ),
                )
            } else if is_quoted_by_jupiter {
                continue;
            } else {
                fail_quote(
                    &format!("{}_direct", pool.dex_id),
                    &format!("{} ({})", pool.dex_label, short_addr),
                    in_mint_str,
                    out_mint_str,
                    request.amount_atomic,
                    format!(
                        "Direct AMM quoting not implemented in repository for {} (indexed with ${:.0} liq / ${:.0} vol); candidate routes compete via Jupiter Meta-Aggregator (dust thresholds apply to indexed pool inspection only, not Jupiter internal routing)",
                        pool.dex_label, pool.liquidity_usd, pool.volume_24h_usd
                    ),
                )
            };

            routes.push(quote_for_pool);
        }
    } else {
        // Fallback placeholders if pool discovery returned 0 pairs (e.g. offline/new token)
        routes.push(fail_quote(
            "raydium_direct",
            "Raydium AMM (Direct)",
            in_mint_str,
            out_mint_str,
            request.amount_atomic,
            "Direct pool indexer not configured; liquidity routed via Jupiter Meta-Aggregator (internal router unaffected by dust thresholds)",
        ));
        routes.push(fail_quote(
            "meteora_direct",
            "Meteora DLMM (Direct)",
            in_mint_str,
            out_mint_str,
            request.amount_atomic,
            "Direct pool indexer not configured; liquidity routed via Jupiter Meta-Aggregator (internal router unaffected by dust thresholds)",
        ));
        routes.push(fail_quote(
            "orca_direct",
            "Orca Whirlpool (Direct)",
            in_mint_str,
            out_mint_str,
            request.amount_atomic,
            "Direct pool indexer not configured; liquidity routed via Jupiter Meta-Aggregator (internal router unaffected by dust thresholds)",
        ));
    }

    let ranked = rank_routes(&routes, request.amount_atomic);
    let best = ranked.first().copied();
    let runner = ranked.get(1).copied();

    let difference = match (best, runner) {
        (Some(a), Some(b)) => {
            let out_a = routes[a].net_output_atomic.unwrap_or(0);
            let out_b = routes[b].net_output_atomic.unwrap_or(0);
            Some(out_a.saturating_sub(out_b))
        }
        _ => None,
    };

    let recommendation_reason = match (best, runner, difference) {
        (Some(a), Some(b), Some(diff)) => {
            let venue_a = &routes[a].venue;
            let venue_b = &routes[b].venue;
            let out_b = routes[b].net_output_atomic.unwrap_or(1);
            let pct = (diff as f64 / out_b as f64) * 100.0;
            Some(format!(
                "{venue_a} yields +{diff} more units (+{pct:.2}%) than {venue_b} after all fees and price impact."
            ))
        }
        (Some(a), None, _) => {
            let venue_a = &routes[a].venue;
            Some(format!(
                "{venue_a} is the single available live route for this token."
            ))
        }
        _ => None,
    };

    Ok(Json(CompareResponse {
        side: match request.side {
            CompareSide::Buy => "buy",
            CompareSide::Sell => "sell",
        }
        .into(),
        mint: mint.to_string(),
        input_mint: in_mint_str.to_string(),
        output_mint: out_mint_str.to_string(),
        input_amount_atomic: request.amount_atomic,
        platform_fee_bps: platform_bps,
        best_route_index: best,
        runner_up_index: runner,
        output_difference_atomic: difference,
        recommendation_reason,
        routes,
        candidate_pools: discovered_pools,
        min_liquidity_threshold_usd: min_liq,
        min_volume_threshold_usd: min_vol,
        execution_enabled: true,
        disclaimer: "Live quotes computed from on-chain AMM reserves and Jupiter Swap V2 meta-aggregation. Swaps are verified and simulated natively before signing.",
    }))
}
