use base64::Engine;
use serde_json::{Value, json};
use shared_types::fee::compute_fee;
use solana_sdk::pubkey::Pubkey;

use super::{
    CompareSide, FeeBreakdown, MAX_CROSS_READ_SLOT_DRIFT, RouteQuote, WSOL_MINT, fail_quote, now_ms, parse_token_account_balance, verify_cross_read_slots,
};
pub(super) async fn pumpswap_quote(
    client: &reqwest::Client,
    rpc_url: &str,
    mint: &Pubkey,
    side: &CompareSide,
    amount: u64,
    platform_bps: u16,
) -> RouteQuote {
    let (in_mint, out_mint) = match side {
        CompareSide::Buy => (WSOL_MINT.to_string(), mint.to_string()),
        CompareSide::Sell => (mint.to_string(), WSOL_MINT.to_string()),
    };

    let wsol = protocol_pump::addresses::WRAPPED_SOL_MINT;
    let (pool_pda, _) = protocol_pumpswap::addresses::find_canonical_pool(mint, &wsol);

    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getAccountInfo",
        "params": [
            pool_pda.to_string(),
            {
                "encoding": "base64",
                "commitment": "confirmed"
            }
        ]
    });

    let res = match client.post(rpc_url).json(&request).send().await {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => v,
            Err(e) => {
                return fail_quote(
                    "pumpswap",
                    "PumpSwap Canonical AMM",
                    &in_mint,
                    &out_mint,
                    amount,
                    format!("Invalid RPC response: {e}"),
                );
            }
        },
        _ => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                "RPC request failed for PumpSwap pool",
            );
        }
    };

    let state_val = &res["result"]["value"];
    if state_val.is_null() {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "Canonical PumpSwap pool not created (token is still on bonding curve or migrated to Raydium)",
        );
    }

    let data_str = state_val["data"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_str);

    let Some(data_str) = data_str else {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "Missing pool account data",
        );
    };

    let bytes = match base64::engine::general_purpose::STANDARD.decode(data_str) {
        Ok(b) => b,
        Err(e) => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                format!("Failed to decode pool bytes: {e}"),
            );
        }
    };

    let pool_state =
        match protocol_pumpswap::pool::PumpSwapPoolState::try_from_slice(pool_pda, &bytes) {
            Ok(p) => p,
            Err(e) => {
                return fail_quote(
                    "pumpswap",
                    "PumpSwap Canonical AMM",
                    &in_mint,
                    &out_mint,
                    amount,
                    format!("Failed to parse PumpSwap pool: {e}"),
                );
            }
        };

    let pool_slot = res["result"]["context"]["slot"].as_u64();
    let Some(pool_slot) = pool_slot else {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "RPC response omitted the pool state slot",
        );
    };

    // Query vault accounts and fee config PDA via getMultipleAccounts
    let (fee_config_pda, _) = protocol_pumpswap::addresses::find_fee_config();
    let vaults_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "getMultipleAccounts",
        "params": [
            [
                pool_state.base_account.to_string(),
                pool_state.quote_account.to_string(),
                fee_config_pda.to_string(),
            ],
            {
                "encoding": "base64",
                "commitment": "confirmed"
            }
        ]
    });

    let vaults_res = match client.post(rpc_url).json(&vaults_req).send().await {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => v,
            Err(e) => {
                return fail_quote(
                    "pumpswap",
                    "PumpSwap Canonical AMM",
                    &in_mint,
                    &out_mint,
                    amount,
                    format!("Failed to query PumpSwap vault accounts: {e}"),
                );
            }
        },
        _ => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                "RPC request failed for PumpSwap vaults",
            );
        }
    };

    let vault_slot = vaults_res["result"]["context"]["slot"].as_u64();
    let Some(vault_slot) = vault_slot else {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "RPC response omitted the vault accounts state slot",
        );
    };

    // Query current network slot from RPC to verify freshness of both reads
    let slot_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "getSlot",
        "params": [{"commitment": "confirmed"}]
    });
    let current_slot = match client.post(rpc_url).json(&slot_req).send().await {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => v.get("result").and_then(Value::as_u64),
            Err(_) => None,
        },
        _ => None,
    };
    let Some(current_slot) = current_slot else {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "Could not verify PumpSwap state freshness: getSlot failed",
        );
    };

    let max_future_drift = MAX_CROSS_READ_SLOT_DRIFT;
    if (pool_slot > current_slot && pool_slot - current_slot > max_future_drift)
        || (vault_slot > current_slot && vault_slot - current_slot > max_future_drift)
    {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            format!(
                "PumpSwap state slot in future beyond allowed drift: pool {}, vault {}, current {}",
                pool_slot, vault_slot, current_slot
            ),
        );
    }
    let effective_current_slot = std::cmp::max(current_slot, std::cmp::max(pool_slot, vault_slot));
    let state_slot = match verify_cross_read_slots(pool_slot, vault_slot, effective_current_slot) {
        Ok(slot) => slot,
        Err(reason) => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                reason,
            );
        }
    };

    let accounts = vaults_res["result"]["value"].as_array();
    let Some(accounts) = accounts else {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "No vault accounts returned by RPC",
        );
    };

    if accounts.len() < 2 || accounts[0].is_null() || accounts[1].is_null() {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "PumpSwap base or quote vault does not exist on-chain",
        );
    }

    let base_bytes_str = accounts[0]["data"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_str);
    let quote_bytes_str = accounts[1]["data"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_str);

    let (Some(b_str), Some(q_str)) = (base_bytes_str, quote_bytes_str) else {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "Missing vault data",
        );
    };

    let base_bytes = match base64::engine::general_purpose::STANDARD.decode(b_str) {
        Ok(b) => b,
        Err(_) => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                "Failed to decode base vault",
            );
        }
    };
    let quote_bytes = match base64::engine::general_purpose::STANDARD.decode(q_str) {
        Ok(b) => b,
        Err(_) => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                "Failed to decode quote vault",
            );
        }
    };

    let base_reserve = match parse_token_account_balance(&base_bytes) {
        Ok(b) => b,
        Err(e) => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                e,
            );
        }
    };
    let quote_vault_balance = match parse_token_account_balance(&quote_bytes) {
        Ok(q) => q,
        Err(e) => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                e,
            );
        }
    };

    let effective_quote_reserve = match pool_state.effective_quote_reserve(quote_vault_balance) {
        Ok(eq) => eq,
        Err(e) => {
            return fail_quote(
                "pumpswap",
                "PumpSwap Canonical AMM",
                &in_mint,
                &out_mint,
                amount,
                format!("Invalid effective quote reserve: {e}"),
            );
        }
    };

    if base_reserve == 0 || effective_quote_reserve == 0 {
        return fail_quote(
            "pumpswap",
            "PumpSwap Canonical AMM",
            &in_mint,
            &out_mint,
            amount,
            "Zero pool reserves in PumpSwap AMM vaults",
        );
    }

    // Derive active dynamic fee tier from fee config PDA and pool creator fee
    let mut parsed_fee_config: Option<protocol_pumpswap::pool::PumpSwapFeeConfig> = None;
    if accounts.len() >= 3 && !accounts[2].is_null() {
        let fee_acc = &accounts[2];
        let acc_owner = fee_acc["owner"].as_str().unwrap_or_default();
        if acc_owner == protocol_pumpswap::addresses::PUMP_FEE_PROGRAM.to_string() {
            if let Some(b64) = fee_acc["data"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_str)
            {
                if let Ok(fee_bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    if let Ok(cfg) =
                        protocol_pumpswap::pool::PumpSwapFeeConfig::try_from_slice(&fee_bytes)
                    {
                        parsed_fee_config = Some(cfg);
                    }
                }
            }
        }
    }

    let fee_bps = pool_state.derive_dynamic_fee_bps(
        parsed_fee_config.as_ref(),
        base_reserve,
        effective_quote_reserve,
    ) as u16;

    let (gross, net, platform_fee, venue_fee_atomic, price_impact_pct) = match side {
        CompareSide::Buy => {
            let platform = match compute_fee(amount, platform_bps) {
                Ok(f) => f,
                Err(e) => {
                    return fail_quote(
                        "pumpswap",
                        "PumpSwap Canonical AMM",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let spendable = amount.saturating_sub(platform);
            let venue_fee = (spendable as u128 * fee_bps as u128 / 10_000) as u64;
            let tokens_out = match protocol_pumpswap::pool::calculate_amm_buy(
                spendable,
                base_reserve,
                effective_quote_reserve,
                fee_bps as u64,
            ) {
                Ok(out) => out,
                Err(e) => {
                    return fail_quote(
                        "pumpswap",
                        "PumpSwap Canonical AMM",
                        &in_mint,
                        &out_mint,
                        amount,
                        format!("AMM buy calculation error: {e}"),
                    );
                }
            };

            let impact = if tokens_out > 0 {
                let spot = (effective_quote_reserve as f64 / 1e9) / (base_reserve as f64 / 1e6);
                let exec = (spendable as f64 / 1e9) / (tokens_out as f64 / 1e6);
                let pct = ((exec - spot) / spot) * 100.0;
                Some(pct.max(0.0))
            } else {
                None
            };

            (tokens_out, tokens_out, platform, Some(venue_fee), impact)
        }
        CompareSide::Sell => {
            let gross_quote = match protocol_pumpswap::pool::calculate_amm_sell(
                amount,
                base_reserve,
                effective_quote_reserve,
                0,
            ) {
                Ok(out) => out,
                Err(e) => {
                    return fail_quote(
                        "pumpswap",
                        "PumpSwap Canonical AMM",
                        &in_mint,
                        &out_mint,
                        amount,
                        format!("AMM sell calculation error: {e}"),
                    );
                }
            };
            let venue_fee = (gross_quote as u128 * fee_bps as u128 / 10_000) as u64;
            let after_venue_fee = gross_quote.saturating_sub(venue_fee);
            let platform = match compute_fee(after_venue_fee, platform_bps) {
                Ok(f) => f,
                Err(e) => {
                    return fail_quote(
                        "pumpswap",
                        "PumpSwap Canonical AMM",
                        &in_mint,
                        &out_mint,
                        amount,
                        e.to_string(),
                    );
                }
            };
            let net_sol = after_venue_fee.saturating_sub(platform);

            let impact = if gross_quote > 0 {
                let spot = (effective_quote_reserve as f64 / 1e9) / (base_reserve as f64 / 1e6);
                let exec = (gross_quote as f64 / 1e9) / (amount as f64 / 1e6);
                let pct = ((spot - exec) / spot) * 100.0;
                Some(pct.max(0.0))
            } else {
                None
            };

            (gross_quote, net_sol, platform, Some(venue_fee), impact)
        }
    };

    let fee_breakdown = FeeBreakdown {
        venue_fee_bps: Some(fee_bps),
        venue_fee_atomic,
        platform_fee_bps: platform_bps,
        platform_fee_atomic: platform_fee,
    };

    RouteQuote {
        source: "pumpswap_canonical".into(),
        venue: "PumpSwap Canonical AMM".into(),
        pool_address: Some(pool_pda.to_string()),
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

