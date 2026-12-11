use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, compute_fee};
use shared_types::limit_order::{
    LimitOrder, LimitOrderMode, LimitOrderType, OrderTriggerLeg,
};
use shared_types::swap::PreparedSwapCandidate;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::message::VersionedMessage;
use solana_sdk::message::v0::Message;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use solana_sdk::transaction::VersionedTransaction;
use tracing::warn;
use transaction_validation::limit_order::{
    TriggerEvaluationResult, evaluate_jupiter_quote_trigger,
};


use crate::jupiter::{
    assemble_jupiter_instructions, extract_alt_addresses,
    extract_jupiter_venue_and_pool, fetch_address_lookup_tables,
};
use crate::solana_rpc::fetch_blockhash_and_slot;


use super::LimitOrderKeeper;


impl LimitOrderKeeper {
    pub(super) async fn evaluate_jupiter_order_and_dispatch(&self, order: LimitOrder) {
        let base_decimals = match self.fetch_mint_decimals(&order.base_mint).await {
            Ok(d) => d,
            Err(e) => {
                warn!(
                    "Failed to fetch base mint decimals for {}: {}",
                    order.base_mint, e
                );
                return;
            }
        };
        let quote_decimals = match self.fetch_mint_decimals(&order.quote_mint).await {
            Ok(d) => d,
            Err(e) => {
                warn!(
                    "Failed to fetch quote mint decimals for {}: {}",
                    order.quote_mint, e
                );
                return;
            }
        };

        let signer_wallet: Pubkey = match order.effective_signer_pubkey().parse() {
            Ok(pk) => pk,
            Err(e) => {
                warn!("Invalid signer pubkey on order {}: {}", order.order_id, e);
                return;
            }
        };

        let is_buy = order.order_type == LimitOrderType::LimitBuy;
        let (in_mint, out_mint, quote_in_amount) = if is_buy {
            let fee = match compute_fee(order.input_amount_atomic, 20) {
                Ok(f) => f,
                Err(_) => return,
            };
            let swap_in = order.input_amount_atomic.saturating_sub(fee);
            if swap_in == 0 {
                return;
            }
            (&order.quote_mint, &order.base_mint, swap_in)
        } else {
            (
                &order.base_mint,
                &order.quote_mint,
                order.input_amount_atomic,
            )
        };

        let (quoted_out, _) = match self
            .jupiter_client
            .fetch_build(
                in_mint,
                out_mint,
                quote_in_amount,
                &signer_wallet,
                order.slippage_bps,
                None,
            )
            .await
        {
            Ok(res) => res,
            Err(e) => {
                warn!("Jupiter quote failed for order {}: {}", order.order_id, e);
                return;
            }
        };

        let eval_res =
            evaluate_jupiter_quote_trigger(&order, quoted_out, base_decimals, quote_decimals);

        match eval_res {
            TriggerEvaluationResult::Met { trigger_leg, .. } => {
                let claimed = self.order_book.claim_order_for_user(
                    order.order_id,
                    &order.user_pubkey,
                    &self.config.worker_id,
                    30,
                );
                if !claimed.unwrap_or(false) {
                    return;
                }

                if order.execution_mode == LimitOrderMode::LocalSigning {
                    self.dispatch_jupiter_mode1_order(
                        order,
                        trigger_leg,
                        base_decimals,
                        quote_decimals,
                    )
                    .await;
                } else {
                    self.dispatch_jupiter_mode2_order(
                        order,
                        trigger_leg,
                        base_decimals,
                        quote_decimals,
                    )
                    .await;
                }
            }
            TriggerEvaluationResult::MetFloorBreached { .. } => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    "Stop-loss triggered on Jupiter quote, but output fell below execution floor; trade safely paused".to_string(),
                );
            }
            TriggerEvaluationResult::NotMet { .. } => {}
        }
    }

    pub(super) async fn quote_jupiter_for_order(
        &self,
        order: &LimitOrder,
        base_decimals: u8,
        quote_decimals: u8,
    ) -> Result<TriggerEvaluationResult, String> {
        let signer_wallet: Pubkey = order
            .effective_signer_pubkey()
            .parse()
            .map_err(|e| format!("Invalid signer pubkey: {}", e))?;

        let is_buy = order.order_type == LimitOrderType::LimitBuy;
        let (in_mint, out_mint, quote_in_amount) = if is_buy {
            let fee = compute_fee(order.input_amount_atomic, 20)
                .map_err(|e| format!("Fee calculation error: {}", e))?;
            let swap_in = order.input_amount_atomic.saturating_sub(fee);
            if swap_in == 0 {
                return Err("Input amount too small after 20 bps platform fee".to_string());
            }
            (&order.quote_mint, &order.base_mint, swap_in)
        } else {
            (
                &order.base_mint,
                &order.quote_mint,
                order.input_amount_atomic,
            )
        };

        let (quoted_out, _) = self
            .jupiter_client
            .fetch_build(
                in_mint,
                out_mint,
                quote_in_amount,
                &signer_wallet,
                order.slippage_bps,
                None,
            )
            .await?;

        if quoted_out == 0 {
            return Err("Jupiter returned zero output".to_string());
        }

        Ok(evaluate_jupiter_quote_trigger(
            order,
            quoted_out,
            base_decimals,
            quote_decimals,
        ))
    }


    /// Rejects if the fresh quote no longer satisfies the order trigger, floor, spend cap, or ALTs.
    pub async fn build_jupiter_prepared_candidate(
        &self,
        order: &LimitOrder,
        trigger_leg: Option<OrderTriggerLeg>,
        base_decimals: u8,
        quote_decimals: u8,
    ) -> Result<(PreparedSwapCandidate, Vec<AddressLookupTableAccount>), String> {
        let signer_wallet: Pubkey = order
            .effective_signer_pubkey()
            .parse()
            .map_err(|e| format!("Invalid signer wallet pubkey: {}", e))?;
        let base_mint: Pubkey = order
            .base_mint
            .parse()
            .map_err(|e| format!("Invalid base mint pubkey: {}", e))?;
        let _quote_mint: Pubkey = order
            .quote_mint
            .parse()
            .map_err(|e| format!("Invalid quote mint pubkey: {}", e))?;

        let (recent_blockhash, current_slot, last_valid_block_height) =
            fetch_blockhash_and_slot(&self.config.rpc_url).await?;

        let is_buy = order.order_type == LimitOrderType::LimitBuy;
        let order_floor = order
            .required_floor_for_leg(trigger_leg)
            .map_err(|e| e.to_string())?;
        let cu_limit = 200_000u32;
        let priority_fee = 10_000u64;

        let (in_mint, out_mint, quote_in_amount, buy_fee_opt) = if is_buy {
            let fee = compute_fee(order.input_amount_atomic, 20)
                .map_err(|e| format!("Fee calculation error: {}", e))?;
            let swap_in = order.input_amount_atomic.saturating_sub(fee);
            if swap_in == 0 {
                return Err("Input amount too small after 20 bps platform fee".to_string());
            }
            (&order.quote_mint, &order.base_mint, swap_in, Some(fee))
        } else {
            (
                &order.base_mint,
                &order.quote_mint,
                order.input_amount_atomic,
                None,
            )
        };

        // Re-quote and build fresh instructions immediately before candidate preparation
        let (quoted_out, build_data) = self
            .jupiter_client
            .fetch_build(
                in_mint,
                out_mint,
                quote_in_amount,
                &signer_wallet,
                order.slippage_bps,
                None,
            )
            .await?;

        // Re-evaluate trigger & floor against the fresh build quote
        match evaluate_jupiter_quote_trigger(order, quoted_out, base_decimals, quote_decimals) {
            TriggerEvaluationResult::Met {
                trigger_leg: fresh_leg,
                ..
            } => {
                if fresh_leg != trigger_leg {
                    return Err("Fresh Jupiter re-quote changed active trigger leg".to_string());
                }
            }
            TriggerEvaluationResult::MetFloorBreached { reason, .. }
            | TriggerEvaluationResult::NotMet { reason } => {
                return Err(format!(
                    "Fresh Jupiter re-quote failed trigger/floor check: {}",
                    reason
                ));
            }
        }

        let (est_out, min_out, fee_atomic) = if is_buy {
            let fee = buy_fee_opt.unwrap_or(0);
            let on_chain_min = if order.slippage_bps >= 10_000 {
                0u64
            } else {
                ((quoted_out as u128 * (10_000u128 - order.slippage_bps as u128)) / 10_000u128)
                    as u64
            };
            if on_chain_min < order_floor {
                return Err(format!(
                    "Fresh Jupiter buy min output {} < order floor {}",
                    on_chain_min, order_floor
                ));
            }
            (quoted_out, on_chain_min, fee)
        } else {
            let min_gross = if order.slippage_bps >= 10_000 {
                0u64
            } else {
                ((quoted_out as u128 * (10_000u128 - order.slippage_bps as u128)) / 10_000u128)
                    as u64
            };
            let fee =
                compute_fee(min_gross, 20).map_err(|e| format!("Fee calculation error: {}", e))?;
            let net_min = min_gross.saturating_sub(fee);
            let net_est = quoted_out.saturating_sub(compute_fee(quoted_out, 20).unwrap_or(0));
            if net_min < order_floor {
                return Err(format!(
                    "Fresh Jupiter sell net min output {} < order floor {}",
                    net_min, order_floor
                ));
            }
            (net_est, net_min, fee)
        };

        let ixs = assemble_jupiter_instructions(
            &build_data,
            &signer_wallet,
            &CONFIGURED_PLATFORM_TREASURY,
            is_buy,
            fee_atomic,
            cu_limit,
            priority_fee,
        )?;

        let alt_addresses = extract_alt_addresses(&build_data);
        let alts = fetch_address_lookup_tables(&self.config.rpc_url, &alt_addresses).await?;

        let msg = Message::try_compile(&signer_wallet, &ixs, &alts, recent_blockhash)
            .map_err(|e| format!("Jupiter message compile error: {}", e))?;
        let versioned_msg = VersionedMessage::V0(msg);
        let tx = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: versioned_msg,
        };

        let tx_bytes = bincode::serialize(&tx)
            .map_err(|e| format!("Serialize Jupiter candidate tx: {}", e))?;
        let unsigned_tx_base64 = STANDARD.encode(&tx_bytes);

        let (created_at, expires_at) = crate::tx_summary::current_iso8601_timestamps();
        let candidate_id = format!("cand-jup-order-{}", order.order_id);
        let (venue, extracted_pool, _) = extract_jupiter_venue_and_pool(&build_data);

        let summary = crate::tx_summary::extract_tx_summary(
            &tx,
            &signer_wallet,
            &base_mint,
            &CONFIGURED_PLATFORM_TREASURY,
            20,
            fee_atomic,
            None,
            0,
            order.input_amount_atomic,
            is_buy,
            50,
            &alts,
        );

        let candidate = PreparedSwapCandidate {
            jito_tip_lamports: 0,
            jito_tip_recipient: None,
            candidate_id,
            selected_route_source: "jupiter".to_string(),
            venue,
            pool_address: extracted_pool,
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
            address_lookup_tables: alts
                .iter()
                .map(|a| shared_types::swap::AddressLookupTableEntry {
                    key: a.key.to_string(),
                    addresses: a.addresses.iter().map(|p| p.to_string()).collect(),
                })
                .collect(),
        };

        Ok((candidate, alts))
    }

}

