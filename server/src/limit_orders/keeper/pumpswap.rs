use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::Client;
use serde_json::Value;
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, compute_fee};
use shared_types::limit_order::{
    LimitOrder, LimitOrderType, OrderTriggerLeg,
};
use shared_types::swap::PreparedSwapCandidate;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::message::VersionedMessage;
use solana_sdk::message::v0::Message;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use solana_sdk::system_instruction;
use solana_sdk::transaction::VersionedTransaction;
use std::time::Duration;
use transaction_validation::limit_order::{
    TriggerEvaluationResult,
    evaluate_limit_order_trigger,
};

use protocol_pumpswap::instructions::{
    build_pumpswap_buy_instructions, build_pumpswap_sell_instructions,
};
use protocol_pumpswap::pool::{calculate_amm_buy, calculate_amm_sell};

use crate::routes::swap::fetch_pumpswap_pool_and_vaults;
use crate::solana_rpc::fetch_blockhash_and_slot;


use super::{CachedPoolState, LimitOrderKeeper};


impl LimitOrderKeeper {
    pub(super) async fn quote_pumpswap_for_order(
        &self,
        order: &LimitOrder,
    ) -> Result<(CachedPoolState, TriggerEvaluationResult), String> {
        let pool_address = if !order.pool_address.is_empty() {
            order.pool_address.clone()
        } else {
            let base_pk: Pubkey = order
                .base_mint
                .parse()
                .map_err(|e| format!("Invalid base mint pubkey: {}", e))?;
            let quote_pk: Pubkey = order
                .quote_mint
                .parse()
                .map_err(|e| format!("Invalid quote mint pubkey: {}", e))?;
            protocol_pumpswap::addresses::find_canonical_pool(&base_pk, &quote_pk)
                .0
                .to_string()
        };

        let pool = self.fetch_pool_from_rpc(&pool_address).await?;
        let eval_res = evaluate_limit_order_trigger(
            order,
            pool.base_reserve,
            pool.vault_quote,
            pool.virtual_quote,
            pool.amm_fee_bps,
        );
        Ok((pool, eval_res))
    }


    /// 20 bps fee policy, and output floor as the trigger evaluation.
    pub(super) async fn build_prepared_candidate(
        &self,
        order: &LimitOrder,
        _pool: &CachedPoolState,
        trigger_leg: Option<OrderTriggerLeg>,
    ) -> Result<PreparedSwapCandidate, String> {
        let signer_wallet: Pubkey = order
            .effective_signer_pubkey()
            .parse()
            .map_err(|e| format!("Invalid signer wallet pubkey: {}", e))?;
        let base_mint: Pubkey = order
            .base_mint
            .parse()
            .map_err(|e| format!("Invalid base mint pubkey: {}", e))?;
        let quote_mint: Pubkey = order
            .quote_mint
            .parse()
            .map_err(|e| format!("Invalid quote mint pubkey: {}", e))?;
        let pool_pk: Pubkey = if !order.pool_address.is_empty() {
            order
                .pool_address
                .parse()
                .map_err(|e| format!("Invalid pool address pubkey: {}", e))?
        } else {
            protocol_pumpswap::addresses::find_canonical_pool(&base_mint, &quote_mint).0
        };

        let (recent_blockhash, current_slot, last_valid_block_height) =
            fetch_blockhash_and_slot(&self.config.rpc_url).await?;

        let (
            pool_state,
            base_reserve,
            quote_reserve,
            base_token_prog,
            quote_token_prog,
            fee_bps,
            _,
        ) = fetch_pumpswap_pool_and_vaults(
            &self.config.rpc_url,
            &base_mint,
            &quote_mint,
            Some(&pool_pk),
            current_slot,
        )
        .await?;

        let is_buy = order.order_type == LimitOrderType::LimitBuy;
        let order_floor = order
            .required_floor_for_leg(trigger_leg)
            .map_err(|e| e.to_string())?;
        let cu_limit = 200_000u32;
        let priority_fee = 10_000u64;

        let mut ixs = Vec::new();
        ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(cu_limit));
        ixs.push(ComputeBudgetInstruction::set_compute_unit_price(
            priority_fee,
        ));

        let effective_quote = pool_state
            .effective_quote_reserve(quote_reserve)
            .map_err(|e| format!("Effective quote reserve derivation error: {:?}", e))?;
        match evaluate_limit_order_trigger(
            order,
            base_reserve,
            quote_reserve,
            pool_state.virtual_quote_reserves,
            fee_bps as u16,
        ) {
            TriggerEvaluationResult::Met {
                trigger_leg: fresh_leg,
                ..
            } => {
                if fresh_leg != trigger_leg {
                    return Err("Fresh PumpSwap re-quote changed active trigger leg".to_string());
                }
            }
            TriggerEvaluationResult::MetFloorBreached { reason, .. }
            | TriggerEvaluationResult::NotMet { reason } => {
                return Err(format!(
                    "Fresh PumpSwap re-quote failed trigger/floor check: {}",
                    reason
                ));
            }
        }

        let (est_out, min_out, fee_atomic, venue_fee_atomic) = if is_buy {
            let fee = compute_fee(order.input_amount_atomic, 20)
                .map_err(|e| format!("Fee calculation error: {}", e))?;
            let swap_in = order.input_amount_atomic.saturating_sub(fee);
            if swap_in == 0 {
                return Err("Input amount too small after 20 bps platform fee".to_string());
            }

            let est = calculate_amm_buy(swap_in, base_reserve, effective_quote, fee_bps)
                .map_err(|e| format!("AMM buy calculation error: {:?}", e))?;

            if est < order_floor {
                return Err(format!(
                    "Fresh pool output fell below order minimum output floor: est {} < min floor {}",
                    est, order_floor
                ));
            }

            let venue_f = (swap_in * fee_bps) / 10_000;
            ixs.push(system_instruction::transfer(
                &signer_wallet,
                &CONFIGURED_PLATFORM_TREASURY,
                fee,
            ));

            let buy_ixs = build_pumpswap_buy_instructions(
                &pool_state,
                &signer_wallet,
                order_floor,
                swap_in,
                &base_token_prog,
                &quote_token_prog,
            );
            ixs.extend(buy_ixs);

            (est, order_floor, fee, Some(venue_f))
        } else {
            let est_gross = calculate_amm_sell(
                order.input_amount_atomic,
                base_reserve,
                effective_quote,
                fee_bps,
            )
            .map_err(|e| format!("AMM sell calculation error: {:?}", e))?;

            // Derived gross bound with checked arithmetic so proceeds floor strictly includes platform fee:
            let net_min = order_floor as u128;
            let rate_bps = 20u128;
            let divisor = 10_000u128.checked_sub(rate_bps).ok_or("Invalid fee rate")?;
            let numerator = net_min
                .checked_mul(10_000)
                .and_then(|v| v.checked_add(divisor - 1))
                .ok_or("Arithmetic overflow calculating gross bound")?;
            let gross_u128 = numerator / divisor;
            let gross_min_bound =
                u64::try_from(gross_u128).map_err(|_| "Gross bound overflows u64")?;

            let fee = compute_fee(gross_min_bound, 20)
                .map_err(|e| format!("Fee calculation error: {}", e))?;
            let est_fee =
                compute_fee(est_gross, 20).map_err(|e| format!("Fee calculation error: {}", e))?;
            let net_est = est_gross.saturating_sub(est_fee);

            if est_gross < gross_min_bound || net_est < order_floor {
                return Err(format!(
                    "Fresh net proceeds fell below order minimum output floor: est_gross {} < gross_floor {}, net {} < min floor {}",
                    est_gross, gross_min_bound, net_est, order_floor
                ));
            }

            let venue_f = (est_gross * fee_bps) / 10_000;
            let sell_ixs = build_pumpswap_sell_instructions(
                &pool_state,
                &signer_wallet,
                order.input_amount_atomic,
                gross_min_bound,
                &base_token_prog,
                &quote_token_prog,
            );
            ixs.extend(sell_ixs);
            ixs.push(system_instruction::transfer(
                &signer_wallet,
                &CONFIGURED_PLATFORM_TREASURY,
                fee,
            ));

            (net_est, order_floor, fee, Some(venue_f))
        };

        let msg = Message::try_compile(&signer_wallet, &ixs, &[], recent_blockhash)
            .map_err(|e| format!("Message compile error: {}", e))?;
        let versioned_msg = VersionedMessage::V0(msg);
        let tx = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: versioned_msg,
        };

        let tx_bytes =
            bincode::serialize(&tx).map_err(|e| format!("Serialize candidate tx: {}", e))?;
        let unsigned_tx_base64 = STANDARD.encode(&tx_bytes);

        let (created_at, expires_at) = crate::tx_summary::current_iso8601_timestamps();
        let candidate_id = format!("cand-order-{}", order.order_id);

        let summary = crate::tx_summary::extract_tx_summary(
            &tx,
            &signer_wallet,
            &base_mint,
            &CONFIGURED_PLATFORM_TREASURY,
            20,
            fee_atomic,
            venue_fee_atomic,
            if is_buy { 2_039_280 } else { 0 },
            order.input_amount_atomic,
            is_buy,
            50,
            &[],
        );

        Ok(PreparedSwapCandidate {
            jito_tip_lamports: 0,
            jito_tip_recipient: None,
            candidate_id,
            selected_route_source: "pumpswap".to_string(),
            venue: "PumpSwap AMM".to_string(),
            pool_address: Some(pool_pk.to_string()),
            input_mint: if is_buy {
                order.quote_mint.clone()
            } else {
                order.base_mint.clone()
            },
            output_mint: if is_buy {
                order.base_mint.clone()
            } else {
                order.quote_mint.clone()
            },
            input_amount_atomic: order.input_amount_atomic,
            estimated_output_atomic: est_out,
            minimum_output_atomic: min_out,
            slippage_bps: order.slippage_bps,
            recent_blockhash: recent_blockhash.to_string(),
            last_valid_block_height,
            state_slot: current_slot,
            created_at,
            expires_at,
            unsigned_tx_base64,
            summary,
            order_trigger_leg: trigger_leg,
            address_lookup_tables: vec![],
        })
    }
}

pub(super) async fn poll_transaction_confirmation(
    client: &Client,
    rpc_url: &str,
    sig: &str,
    max_attempts: usize,
) -> Result<bool, String> {
    for _ in 0..max_attempts {
        tokio::time::sleep(Duration::from_millis(1000)).await;

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getSignatureStatuses",
            "params": [
                [sig],
                { "searchTransactionHistory": true }
            ]
        });

        let res = match client.post(rpc_url).json(&req).send().await {
            Ok(r) => r,
            Err(_) => continue,
        };

        let json: Value = match res.json().await {
            Ok(j) => j,
            Err(_) => continue,
        };

        if let Some(statuses) = json["result"]["value"].as_array() {
            if let Some(status) = statuses.first() {
                if !status.is_null() {
                    if let Some(err) = status.get("err") {
                        if !err.is_null() {
                            return Err(format!("Transaction failed on-chain: {:?}", err));
                        }
                    }
                    if let Some(conf) = status.get("confirmationStatus").and_then(|s| s.as_str()) {
                        if conf == "confirmed" || conf == "finalized" {
                            return Ok(true);
                        }
                    }
                }
            }
        }
    }

    Ok(false)
}

