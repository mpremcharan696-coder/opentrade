use base64::Engine;
use shared_types::limit_order::{
    ExecutionProvider, LimitOrder, LimitOrderMode,
    OrderSignatureRequest, OrderTriggerLeg,
};
use shared_types::swap::PreparedSwapCandidate;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::pubkey::Pubkey;
use tracing::warn;
use transaction_validation::limit_order::{
    TriggerEvaluationResult,
    validate_limit_order_candidate_with_creator_vault,
};




use super::{LimitOrderKeeper, now_secs};


impl LimitOrderKeeper {
    pub(super) async fn build_auto_candidate_for_route(
        &self,
        route: ExecutionProvider,
        order: &LimitOrder,
        expected_leg: Option<OrderTriggerLeg>,
        decimals: Option<(u8, u8)>,
    ) -> Result<
        (
            PreparedSwapCandidate,
            Vec<AddressLookupTableAccount>,
            Option<Pubkey>,
        ),
        String,
    > {
        match route {
            ExecutionProvider::Jupiter => {
                let (base_dec, quote_dec) = match decimals {
                    Some(d) => d,
                    None => (
                        self.fetch_mint_decimals(&order.base_mint).await?,
                        self.fetch_mint_decimals(&order.quote_mint).await?,
                    ),
                };
                let (cand, alts) = self
                    .build_jupiter_prepared_candidate(order, expected_leg, base_dec, quote_dec)
                    .await?;
                Ok((cand, alts, None))
            }
            ExecutionProvider::PumpSwap => {
                let (pool, eval_res) = self.quote_pumpswap_for_order(order).await?;
                match eval_res {
                    TriggerEvaluationResult::Met {
                        executable_output_atomic,
                        trigger_leg,
                        ..
                    } => {
                        if executable_output_atomic == 0 {
                            return Err("Fresh PumpSwap quote returned zero output".to_string());
                        }
                        if trigger_leg != expected_leg {
                            return Err(
                                "Fresh PumpSwap re-quote changed active trigger leg".to_string()
                            );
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
                let candidate = self
                    .build_prepared_candidate(order, &pool, expected_leg)
                    .await?;
                Ok((candidate, Vec::new(), None))
            }
            ExecutionProvider::LaunchLab => {
                let (candidate, creator_vault) = self
                    .build_launchlab_prepared_candidate(order, expected_leg)
                    .await?;
                Ok((candidate, Vec::new(), Some(creator_vault)))
            }
            ExecutionProvider::Auto => Err("Auto is not a concrete execution route".to_string()),
        }
    }


    pub(super) async fn evaluate_auto_order_and_dispatch(&self, order: LimitOrder) {
        let (base_dec_res, quote_dec_res) = tokio::join!(
            self.fetch_mint_decimals(&order.base_mint),
            self.fetch_mint_decimals(&order.quote_mint),
        );
        let decimals = match (base_dec_res, quote_dec_res) {
            (Ok(b), Ok(q)) => Some((b, q)),
            _ => None,
        };

        let jup_fut = async {
            match decimals {
                Some((b, q)) => self.quote_jupiter_for_order(&order, b, q).await,
                None => Err("Mint decimals unavailable for Jupiter quote".to_string()),
            }
        };
        let ps_fut = self.quote_pumpswap_for_order(&order);
        let ll_fut = self.quote_launchlab_for_order(&order);

        let (jup_res, ps_res, ll_res) = tokio::join!(jup_fut, ps_fut, ll_fut);

        let mut jup_valid: Option<(u64, Option<OrderTriggerLeg>)> = None;
        let mut jup_reason: Option<String> = None;
        let mut jup_had_issue = false;
        match jup_res {
            Ok(TriggerEvaluationResult::Met {
                executable_output_atomic,
                trigger_leg,
                ..
            }) if executable_output_atomic > 0 => {
                jup_valid = Some((executable_output_atomic, trigger_leg));
            }
            Ok(TriggerEvaluationResult::Met { .. }) => {
                jup_had_issue = true;
                jup_reason = Some("Jupiter returned zero net output".to_string());
            }
            Ok(TriggerEvaluationResult::MetFloorBreached { reason, .. }) => {
                jup_had_issue = true;
                jup_reason = Some(reason);
            }
            Ok(TriggerEvaluationResult::NotMet { reason }) => {
                jup_reason = Some(reason);
            }
            Err(e) => {
                jup_had_issue = true;
                jup_reason = Some(format!("Jupiter unavailable: {}", e));
            }
        }

        let mut ps_valid: Option<(u64, Option<OrderTriggerLeg>)> = None;
        let mut ps_reason: Option<String> = None;
        let mut ps_had_issue = false;
        match ps_res {
            Ok((
                _,
                TriggerEvaluationResult::Met {
                    executable_output_atomic,
                    trigger_leg,
                    ..
                },
            )) if executable_output_atomic > 0 => {
                ps_valid = Some((executable_output_atomic, trigger_leg));
            }
            Ok((_, TriggerEvaluationResult::Met { .. })) => {
                ps_had_issue = true;
                ps_reason = Some("PumpSwap returned zero net output".to_string());
            }
            Ok((_, TriggerEvaluationResult::MetFloorBreached { reason, .. })) => {
                ps_had_issue = true;
                ps_reason = Some(reason);
            }
            Ok((_, TriggerEvaluationResult::NotMet { reason })) => {
                ps_reason = Some(reason);
            }
            Err(e) => {
                ps_had_issue = true;
                ps_reason = Some(format!("PumpSwap unavailable: {}", e));
            }
        }

        let mut ll_valid: Option<(u64, Option<OrderTriggerLeg>)> = None;
        let mut ll_reason: Option<String> = None;
        let mut ll_had_issue = false;
        match ll_res {
            Ok((
                _,
                _,
                _,
                _,
                _,
                TriggerEvaluationResult::Met {
                    executable_output_atomic,
                    trigger_leg,
                    ..
                },
            )) if executable_output_atomic > 0 => {
                ll_valid = Some((executable_output_atomic, trigger_leg));
            }
            Ok((_, _, _, _, _, TriggerEvaluationResult::Met { .. })) => {
                ll_had_issue = true;
                ll_reason = Some("LaunchLab returned zero net output".to_string());
            }
            Ok((_, _, _, _, _, TriggerEvaluationResult::MetFloorBreached { reason, .. })) => {
                ll_had_issue = true;
                ll_reason = Some(reason);
            }
            Ok((_, _, _, _, _, TriggerEvaluationResult::NotMet { reason })) => {
                ll_reason = Some(reason);
            }
            Err(e) => {
                ll_had_issue = true;
                ll_reason = Some(format!("LaunchLab unavailable: {}", e));
            }
        }

        let mut candidates: Vec<(u64, ExecutionProvider, Option<OrderTriggerLeg>)> = Vec::new();
        if let Some((out, leg)) = jup_valid {
            candidates.push((out, ExecutionProvider::Jupiter, leg));
        }
        if let Some((out, leg)) = ps_valid {
            candidates.push((out, ExecutionProvider::PumpSwap, leg));
        }
        if let Some((out, leg)) = ll_valid {
            candidates.push((out, ExecutionProvider::LaunchLab, leg));
        }
        candidates.sort_by(|a, b| b.0.cmp(&a.0));

        if candidates.is_empty() {
            if jup_had_issue || ps_had_issue || ll_had_issue {
                let msg = format!(
                    "No executable Auto route available (Jupiter: {}; PumpSwap: {}; LaunchLab: {})",
                    jup_reason.unwrap_or_else(|| "not met".to_string()),
                    ps_reason.unwrap_or_else(|| "not met".to_string()),
                    ll_reason.unwrap_or_else(|| "not met".to_string()),
                );
                let _ = self
                    .order_book
                    .record_failure(order.order_id, &order.user_pubkey, msg);
            }
            return;
        }
        let primary = (candidates[0].1, candidates[0].2);
        let fallback = candidates.get(1).map(|c| (c.1, c.2));

        let claimed = self.order_book.claim_order_for_user(
            order.order_id,
            &order.user_pubkey,
            &self.config.worker_id,
            30,
        );
        if !claimed.unwrap_or(false) {
            return;
        }

        if order.execution_mode == LimitOrderMode::LocalSigning
            && !self.mode1_service.is_client_online(&order.user_pubkey)
        {
            self.order_book
                .release_order_claim_for_user(order.order_id, &order.user_pubkey);
            return;
        }

        // Re-quote and rebuild chosen primary route immediately before validation/signing.
        // If primary no longer meets conditions, re-evaluate alternate route once using a fresh quote.
        let mut selected_route = primary.0;
        let build_res = match self
            .build_auto_candidate_for_route(primary.0, &order, primary.1, decimals)
            .await
        {
            Ok(res) => Ok(res),
            Err(primary_err) => {
                warn!(
                    "Auto primary route {:?} failed on fresh re-quote/rebuild for order {}: {}",
                    primary.0, order.order_id, primary_err
                );
                if let Some((alt_route, alt_leg)) = fallback {
                    selected_route = alt_route;
                    self.build_auto_candidate_for_route(alt_route, &order, alt_leg, decimals)
                        .await
                        .map_err(|alt_err| {
                            format!(
                                "Primary ({:?}) failed: {}; alternate ({:?}) failed: {}",
                                primary.0, primary_err, alt_route, alt_err
                            )
                        })
                } else {
                    Err(format!(
                        "Primary ({:?}) failed on fresh re-quote: {}",
                        primary.0, primary_err
                    ))
                }
            }
        };

        let (candidate, on_chain_alts, ll_creator_vault) = match build_res {
            Ok(res) => res,
            Err(e) => {
                let _ = self
                    .order_book
                    .record_failure(order.order_id, &order.user_pubkey, e);
                return;
            }
        };

        if order.execution_mode == LimitOrderMode::LocalSigning {
            let fee_config = shared_types::fee::FeeConfig::default();
            if let Err(e) = validate_limit_order_candidate_with_creator_vault(
                &candidate,
                &order,
                &on_chain_alts,
                &fee_config,
                ll_creator_vault,
            ) {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    format!("Mode 1 Auto candidate validation failed: {}", e),
                );
                return;
            }

            let quote_slot = candidate.state_slot;
            let sig_request = OrderSignatureRequest {
                order_id: order.order_id,
                execution_mode: LimitOrderMode::LocalSigning,
                candidate,
                trigger_reason: format!(
                    "Auto-routed via {:?} for {}/{}",
                    selected_route, order.base_mint, order.quote_mint
                ),
                quote_freshness_slot: quote_slot,
                candidate_expires_at: now_secs() + 60,
            };

            if let Err(e) = self.mode1_service.notify_order_ready(&order, sig_request) {
                warn!(
                    "Failed to notify desktop client for Auto order {}: {}",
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
            self.execute_mode2_candidate(
                order,
                candidate,
                &on_chain_alts,
                ll_creator_vault,
                permit,
            )
            .await;
        }
    }

}

