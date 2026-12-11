use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, compute_fee};
use shared_types::limit_order::{
    LimitOrder, LimitOrderMode, LimitOrderType,
    OrderSignatureRequest, OrderTriggerLeg,
};
use shared_types::swap::PreparedSwapCandidate;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::message::VersionedMessage;
use solana_sdk::message::v0::Message;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use solana_sdk::system_instruction;
use solana_sdk::transaction::VersionedTransaction;
use tracing::warn;
use transaction_validation::limit_order::{
    TriggerEvaluationResult, evaluate_launchlab_quote_trigger,
    validate_limit_order_candidate_with_creator_vault,
};


use crate::solana_rpc::fetch_blockhash_and_slot;


use super::{LimitOrderKeeper, now_secs};


impl LimitOrderKeeper {
    pub(super) async fn quote_launchlab_for_order(
        &self,
        order: &LimitOrder,
    ) -> Result<
        (
            protocol_launchlab::state::LaunchLabPoolState,
            u64,
            Pubkey,
            (u16, u64),
            u64,
            TriggerEvaluationResult,
        ),
        String,
    > {
        let base_mint: Pubkey = order
            .base_mint
            .parse()
            .map_err(|e| format!("Invalid base mint pubkey: {}", e))?;
        let quote_mint: Pubkey = order
            .quote_mint
            .parse()
            .map_err(|e| format!("Invalid quote mint pubkey: {}", e))?;
        let pool_override = if !order.pool_address.is_empty() {
            Some(
                order
                    .pool_address
                    .parse::<Pubkey>()
                    .map_err(|e| format!("Invalid LaunchLab pool address: {}", e))?,
            )
        } else {
            None
        };

        let (_, current_slot, _) = fetch_blockhash_and_slot(&self.config.rpc_url).await?;
        let (pool_state, total_fee_rate_ppm, base_token_program, transfer_fee, sync_slot) =
            crate::routes::swap::fetch_launchlab_pool_and_configs(
                &self.config.rpc_url,
                &base_mint,
                &quote_mint,
                pool_override.as_ref(),
                current_slot,
            )
            .await?;

        let eval_res =
            evaluate_launchlab_quote_trigger(order, &pool_state, total_fee_rate_ppm, transfer_fee);
        Ok((
            pool_state,
            total_fee_rate_ppm,
            base_token_program,
            transfer_fee,
            sync_slot,
            eval_res,
        ))
    }

    /// Re-quotes and builds a fresh LaunchLab `PreparedSwapCandidate` immediately before execution,
    /// returning `(candidate, expected_creator_fee_vault)`.
    pub async fn build_launchlab_prepared_candidate(
        &self,
        order: &LimitOrder,
        trigger_leg: Option<OrderTriggerLeg>,
    ) -> Result<(PreparedSwapCandidate, Pubkey), String> {
        let signer_wallet: Pubkey = order
            .effective_signer_pubkey()
            .parse()
            .map_err(|e| format!("Invalid signer wallet pubkey: {}", e))?;
        let base_mint: Pubkey = order
            .base_mint
            .parse()
            .map_err(|e| format!("Invalid base mint pubkey: {}", e))?;

        let (recent_blockhash, current_slot, last_valid_block_height) =
            fetch_blockhash_and_slot(&self.config.rpc_url).await?;

        let (pool_state, total_fee_rate_ppm, base_token_program, transfer_fee, _, eval_res) =
            self.quote_launchlab_for_order(order).await?;

        match eval_res {
            TriggerEvaluationResult::Met {
                trigger_leg: fresh_leg,
                ..
            } => {
                if fresh_leg != trigger_leg {
                    return Err("Fresh LaunchLab re-quote changed active trigger leg".to_string());
                }
            }
            TriggerEvaluationResult::MetFloorBreached { reason, .. }
            | TriggerEvaluationResult::NotMet { reason } => {
                return Err(format!(
                    "Fresh LaunchLab re-quote failed trigger/floor check: {}",
                    reason
                ));
            }
        }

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

        let (est_out, min_out, fee_atomic, venue_fee_atomic) = if is_buy {
            let fee = compute_fee(order.input_amount_atomic, 20)
                .map_err(|e| format!("Fee calculation error: {}", e))?;
            let swap_in = order.input_amount_atomic.saturating_sub(fee);
            if swap_in == 0 {
                return Err("Input amount too small after 20 bps platform fee".to_string());
            }
            let est = protocol_launchlab::curve_math::calculate_buy_amount_out(
                &pool_state,
                swap_in,
                total_fee_rate_ppm,
                transfer_fee,
            )
            .map_err(|e| format!("LaunchLab buy calculation error: {}", e))?;
            let min = if order.slippage_bps >= 10_000 {
                0
            } else {
                ((est as u128 * (10_000u128 - order.slippage_bps as u128)) / 10_000u128) as u64
            };
            if min < order_floor {
                return Err(format!(
                    "Fresh LaunchLab buy min output {} < order floor {}",
                    min, order_floor
                ));
            }
            let venue_f = protocol_launchlab::curve_math::ceil_div(
                swap_in as u128 * total_fee_rate_ppm as u128,
                protocol_launchlab::curve_math::FEE_RATE_DENOMINATOR,
            )
            .unwrap_or(0) as u64;

            ixs.push(system_instruction::transfer(
                &signer_wallet,
                &CONFIGURED_PLATFORM_TREASURY,
                fee,
            ));
            ixs.extend(
                protocol_launchlab::instructions::build_launchlab_buy_instructions(
                    &pool_state,
                    &signer_wallet,
                    swap_in,
                    min,
                    &base_token_program,
                ),
            );
            (est, min, fee, Some(venue_f))
        } else {
            let est_gross = protocol_launchlab::curve_math::calculate_sell_amount_out(
                &pool_state,
                order.input_amount_atomic,
                total_fee_rate_ppm,
                transfer_fee,
            )
            .map_err(|e| format!("LaunchLab sell calculation error: {}", e))?;
            let min_gross = if order.slippage_bps >= 10_000 {
                0
            } else {
                ((est_gross as u128 * (10_000u128 - order.slippage_bps as u128)) / 10_000u128)
                    as u64
            };
            let fee =
                compute_fee(min_gross, 20).map_err(|e| format!("Fee calculation error: {}", e))?;
            let est_fee =
                compute_fee(est_gross, 20).map_err(|e| format!("Fee calculation error: {}", e))?;
            let net_min = min_gross.saturating_sub(fee);
            let net_est = est_gross.saturating_sub(est_fee);
            if net_min < order_floor {
                return Err(format!(
                    "Fresh LaunchLab sell net min output {} < order floor {}",
                    net_min, order_floor
                ));
            }
            let venue_f = protocol_launchlab::curve_math::ceil_div(
                est_gross as u128 * total_fee_rate_ppm as u128,
                protocol_launchlab::curve_math::FEE_RATE_DENOMINATOR,
            )
            .unwrap_or(0) as u64;

            ixs.extend(
                protocol_launchlab::instructions::build_launchlab_sell_instructions(
                    &pool_state,
                    &signer_wallet,
                    order.input_amount_atomic,
                    min_gross,
                    &base_token_program,
                ),
            );
            ixs.push(system_instruction::transfer(
                &signer_wallet,
                &CONFIGURED_PLATFORM_TREASURY,
                fee,
            ));
            (net_est, net_min, fee, Some(venue_f))
        };

        let msg = Message::try_compile(&signer_wallet, &ixs, &[], recent_blockhash)
            .map_err(|e| format!("LaunchLab message compile error: {}", e))?;
        let tx = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::V0(msg),
        };
        let tx_bytes =
            bincode::serialize(&tx).map_err(|e| format!("Serialize candidate tx: {}", e))?;
        let unsigned_tx_base64 = STANDARD.encode(&tx_bytes);
        let (created_at, expires_at) = crate::tx_summary::current_iso8601_timestamps();
        let candidate_id = format!("cand-ll-order-{}", order.order_id);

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

        let creator_fee_vault = protocol_launchlab::addresses::derive_creator_fee_vault(
            &pool_state.creator,
            &pool_state.quote_mint,
        )
        .0;

        Ok((
            PreparedSwapCandidate {
                jito_tip_lamports: 0,
                jito_tip_recipient: None,
                candidate_id,
                selected_route_source: "launchlab".to_string(),
                venue: "Raydium LaunchLab".to_string(),
                pool_address: Some(pool_state.pool_address.to_string()),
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
                address_lookup_tables: Vec::new(),
                summary,
                order_trigger_leg: trigger_leg,
            },
            creator_fee_vault,
        ))
    }

    pub(super) async fn evaluate_launchlab_order_and_dispatch(&self, order: LimitOrder) {
        let (_, _, _, _, _, eval_res) = match self.quote_launchlab_for_order(&order).await {
            Ok(res) => res,
            Err(e) => {
                if e.contains("graduated") || e.contains("not active") {
                    let _ = self.order_book.record_failure(
                        order.order_id,
                        &order.user_pubkey,
                        format!("LaunchLab curve graduated/migrated; {}", e),
                    );
                } else {
                    warn!("LaunchLab quote failed for order {}: {}", order.order_id, e);
                }
                return;
            }
        };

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
                    if !self.mode1_service.is_client_online(&order.user_pubkey) {
                        self.order_book
                            .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                        return;
                    }
                    let (candidate, creator_vault) = match self
                        .build_launchlab_prepared_candidate(&order, trigger_leg)
                        .await
                    {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = self.order_book.record_failure(
                                order.order_id,
                                &order.user_pubkey,
                                format!("LaunchLab Mode 1 candidate build failed: {}", e),
                            );
                            return;
                        }
                    };
                    let fee_config = shared_types::fee::FeeConfig::default();
                    if let Err(e) = validate_limit_order_candidate_with_creator_vault(
                        &candidate,
                        &order,
                        &[],
                        &fee_config,
                        Some(creator_vault),
                    ) {
                        let _ = self.order_book.record_failure(
                            order.order_id,
                            &order.user_pubkey,
                            format!("LaunchLab Mode 1 validation failed: {}", e),
                        );
                        return;
                    }
                    let quote_slot = candidate.state_slot;
                    let sig_request = OrderSignatureRequest {
                        order_id: order.order_id,
                        execution_mode: LimitOrderMode::LocalSigning,
                        candidate,
                        trigger_reason: format!(
                            "LaunchLab curve met trigger condition for {}/{}",
                            order.base_mint, order.quote_mint
                        ),
                        quote_freshness_slot: quote_slot,
                        candidate_expires_at: now_secs() + 60,
                    };
                    if let Err(e) = self.mode1_service.notify_order_ready(&order, sig_request) {
                        warn!(
                            "Failed to notify desktop client for LaunchLab order {}: {}",
                            order.order_id, e
                        );
                        self.order_book
                            .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                    }
                } else {
                    let permit = match self.semaphore.clone().acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => {
                            self.order_book
                                .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                            return;
                        }
                    };
                    let (candidate, creator_vault) = match self
                        .build_launchlab_prepared_candidate(&order, trigger_leg)
                        .await
                    {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = self.order_book.record_failure(
                                order.order_id,
                                &order.user_pubkey,
                                format!("LaunchLab Mode 2 candidate build failed: {}", e),
                            );
                            return;
                        }
                    };
                    self.execute_mode2_candidate(
                        order,
                        candidate,
                        &[],
                        Some(creator_vault),
                        permit,
                    )
                    .await;
                }
            }
            TriggerEvaluationResult::MetFloorBreached { .. } => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    "Stop-loss triggered on LaunchLab curve, but output fell below execution floor; trade safely paused".to_string(),
                );
            }
            TriggerEvaluationResult::NotMet { .. } => {}
        }
    }

}

