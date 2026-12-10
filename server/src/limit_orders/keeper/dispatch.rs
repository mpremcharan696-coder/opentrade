use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use shared_types::limit_order::{
    LimitOrder, LimitOrderMode, LimitOrderStatus,
    OrderSignatureRequest, OrderTriggerLeg,
};
use shared_types::swap::PreparedSwapCandidate;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use solana_sdk::transaction::VersionedTransaction;
use tracing::warn;
use transaction_validation::limit_order::{
    TriggerEvaluationResult,
    evaluate_limit_order_trigger, validate_limit_order_candidate,
    validate_limit_order_candidate_with_creator_vault,
};
use transaction_validation::simulator::simulate_transaction_rpc;




use super::pumpswap::poll_transaction_confirmation;
use super::{CachedPoolState, LimitOrderKeeper, now_secs};


impl LimitOrderKeeper {
    pub(super) async fn evaluate_order_and_dispatch(&self, order: LimitOrder, pool: &CachedPoolState) {
        let eval_res = evaluate_limit_order_trigger(
            &order,
            pool.base_reserve,
            pool.vault_quote,
            pool.virtual_quote,
            pool.amm_fee_bps,
        );

        match eval_res {
            TriggerEvaluationResult::Met { trigger_leg, .. } => {
                // Atomic CAS claim order
                let claimed = self.order_book.claim_order_for_user(
                    order.order_id,
                    &order.user_pubkey,
                    &self.config.worker_id,
                    30, // 30s lease
                );

                if !claimed.unwrap_or(false) {
                    // Another worker claimed or order cancelled
                    return;
                }

                if order.execution_mode == LimitOrderMode::LocalSigning {
                    self.dispatch_mode1_order(order, pool, trigger_leg).await;
                } else {
                    self.dispatch_mode2_order(order, pool, trigger_leg).await;
                }
            }
            TriggerEvaluationResult::MetFloorBreached { .. } => {
                // Stop-loss triggered but output below execution protection floor.
                // Leave open / retryable without asset loss.
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    "Stop-loss triggered but pool output fell below execution floor; trade safely paused".to_string(),
                );
            }
            TriggerEvaluationResult::NotMet { .. } => {
                // Condition not met; order stays Open
            }
        }
    }

    /// Mode 1: Dispatches candidate to desktop app for local signing.
    pub(super) async fn dispatch_mode1_order(
        &self,
        order: LimitOrder,
        pool: &CachedPoolState,
        trigger_leg: Option<OrderTriggerLeg>,
    ) {
        let is_online = self.mode1_service.is_client_online(&order.user_pubkey);
        if !is_online {
            // Client is offline or laptop is asleep. Release claim and pause.
            self.order_book
                .release_order_claim_for_user(order.order_id, &order.user_pubkey);
            return;
        }

        let candidate = match self
            .build_prepared_candidate(&order, pool, trigger_leg)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    "Failed to build prepared candidate for Mode 1 order {}: {}",
                    order.order_id, e
                );
                self.order_book
                    .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                return;
            }
        };

        let sig_request = OrderSignatureRequest {
            order_id: order.order_id,
            execution_mode: LimitOrderMode::LocalSigning,
            candidate,
            trigger_reason: format!(
                "Market price met trigger condition on pool {}",
                order.pool_address
            ),
            quote_freshness_slot: pool.last_slot,
            candidate_expires_at: now_secs() + 60,
        };

        if let Err(e) = self.mode1_service.notify_order_ready(&order, sig_request) {
            warn!(
                "Failed to notify desktop client for order {}: {}",
                order.order_id, e
            );
            self.order_book
                .release_order_claim_for_user(order.order_id, &order.user_pubkey);
        }
    }

    /// Mode 2: Autonomous server-authorized execution.
    pub(super) async fn dispatch_mode2_order(
        &self,
        order: LimitOrder,
        pool: &CachedPoolState,
        trigger_leg: Option<OrderTriggerLeg>,
    ) {
        let permit = match self.semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                self.order_book
                    .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                return;
            }
        };

        // 1. Build fresh candidate from real swap-preparation pipeline
        let candidate = match self
            .build_prepared_candidate(&order, pool, trigger_leg)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    "Failed to build prepared swap candidate for order {}: {}",
                    order.order_id, e
                );
                self.order_book
                    .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                return;
            }
        };

        self.execute_mode2_candidate(order, candidate, &[], None, permit)
            .await;
    }

    /// Evaluates a Jupiter limit order against a fresh Jupiter quote and dispatches if trigger met.

    pub(super) async fn dispatch_jupiter_mode1_order(
        &self,
        order: LimitOrder,
        trigger_leg: Option<OrderTriggerLeg>,
        base_decimals: u8,
        quote_decimals: u8,
    ) {
        if !self.mode1_service.is_client_online(&order.user_pubkey) {
            self.order_book
                .release_order_claim_for_user(order.order_id, &order.user_pubkey);
            return;
        }

        let (candidate, on_chain_alts) = match self
            .build_jupiter_prepared_candidate(&order, trigger_leg, base_decimals, quote_decimals)
            .await
        {
            Ok(res) => res,
            Err(e) => {
                warn!(
                    "Failed to build Jupiter candidate for Mode 1 order {}: {}",
                    order.order_id, e
                );
                self.order_book
                    .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                return;
            }
        };

        let fee_config = shared_types::fee::FeeConfig::default();
        if let Err(e) =
            validate_limit_order_candidate(&candidate, &order, &on_chain_alts, &fee_config)
        {
            warn!(
                "Mode 1 Jupiter candidate validation failed for order {}: {}",
                order.order_id, e
            );
            self.order_book
                .release_order_claim_for_user(order.order_id, &order.user_pubkey);
            return;
        }

        let quote_slot = candidate.state_slot;
        let sig_request = OrderSignatureRequest {
            order_id: order.order_id,
            execution_mode: LimitOrderMode::LocalSigning,
            candidate,
            trigger_reason: format!(
                "Jupiter quote met trigger condition for {}/{}",
                order.base_mint, order.quote_mint
            ),
            quote_freshness_slot: quote_slot,
            candidate_expires_at: now_secs() + 60,
        };

        if let Err(e) = self.mode1_service.notify_order_ready(&order, sig_request) {
            warn!(
                "Failed to notify desktop client for Jupiter order {}: {}",
                order.order_id, e
            );
            self.order_book
                .release_order_claim_for_user(order.order_id, &order.user_pubkey);
        }
    }

    pub(super) async fn dispatch_jupiter_mode2_order(
        &self,
        order: LimitOrder,
        trigger_leg: Option<OrderTriggerLeg>,
        base_decimals: u8,
        quote_decimals: u8,
    ) {
        let permit = match self.semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                self.order_book
                    .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                return;
            }
        };

        let (candidate, on_chain_alts) = match self
            .build_jupiter_prepared_candidate(&order, trigger_leg, base_decimals, quote_decimals)
            .await
        {
            Ok(res) => res,
            Err(e) => {
                warn!(
                    "Failed to build Jupiter candidate for Mode 2 order {}: {}",
                    order.order_id, e
                );
                self.order_book
                    .release_order_claim_for_user(order.order_id, &order.user_pubkey);
                return;
            }
        };

        self.execute_mode2_candidate(order, candidate, &on_chain_alts, None, permit)
            .await;
    }

    pub(super) async fn execute_mode2_candidate(
        &self,
        order: LimitOrder,
        candidate: PreparedSwapCandidate,
        on_chain_alts: &[AddressLookupTableAccount],
        expected_launchlab_creator_fee_vault: Option<Pubkey>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        let sub_wallet_str = match order.authorized_signer_pubkey.as_deref() {
            Some(w) => w.to_string(),
            None => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    "Missing sub-wallet in Mode 2".to_string(),
                );
                return;
            }
        };

        let sub_wallet_pk: Pubkey = match sub_wallet_str.parse() {
            Ok(pk) => pk,
            Err(e) => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    format!("Invalid sub-wallet pubkey: {}", e),
                );
                return;
            }
        };

        // 1a. Independent instruction, account, spend cap, floor, and fee validation before signing
        let fee_config = shared_types::fee::FeeConfig::default();
        if let Err(e) = validate_limit_order_candidate_with_creator_vault(
            &candidate,
            &order,
            on_chain_alts,
            &fee_config,
            expected_launchlab_creator_fee_vault,
        ) {
            let err_msg = format!("Mode 2 candidate validation failed: {}", e);
            warn!("{}", err_msg);
            let _ = self
                .order_book
                .record_failure(order.order_id, &order.user_pubkey, err_msg);
            return;
        }

        // 1b. Read-only RPC simulation check before signing (fails closed on revert or RPC error)
        if let Err(e) =
            simulate_transaction_rpc(&self.config.rpc_url, &candidate.unsigned_tx_base64).await
        {
            let err_msg = format!("Mode 2 pre-signing simulation failed: {}", e);
            warn!("{}", err_msg);
            let _ = self
                .order_book
                .record_failure(order.order_id, &order.user_pubkey, err_msg);
            return;
        }

        // 2. Deserialize VersionedTransaction
        let tx_bytes = match STANDARD.decode(&candidate.unsigned_tx_base64) {
            Ok(b) => b,
            Err(e) => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    format!("Failed to decode candidate tx base64: {}", e),
                );
                return;
            }
        };

        let mut versioned_tx: VersionedTransaction = match bincode::deserialize(&tx_bytes) {
            Ok(tx) => tx,
            Err(e) => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    format!("Failed to deserialize VersionedTransaction: {}", e),
                );
                return;
            }
        };

        // 3. Locate sub_wallet_pk signer index in required signature slots
        let static_keys = versioned_tx.message.static_account_keys();
        let num_required_signatures =
            versioned_tx.message.header().num_required_signatures as usize;
        let signer_idx = match static_keys[..num_required_signatures]
            .iter()
            .position(|key| key == &sub_wallet_pk)
        {
            Some(idx) => idx,
            None => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    format!(
                        "Dedicated wallet {} not found in required transaction signers",
                        sub_wallet_pk
                    ),
                );
                return;
            }
        };

        // 4. Sign serialized message bytes with isolated zeroizing vault signer
        let message_bytes = versioned_tx.message.serialize();
        let sig = match self.vault_signer.sign_message(
            &sub_wallet_pk,
            &order.user_pubkey,
            &message_bytes,
            order.order_id,
            Some(candidate.candidate_id.clone()),
        ) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    format!("Signer error: {}", e),
                );
                return;
            }
        };

        // 5. Place signature in matching slot, preserving all other signature slots
        while versioned_tx.signatures.len() < num_required_signatures {
            versioned_tx.signatures.push(Signature::default());
        }
        versioned_tx.signatures[signer_idx] = sig;

        // 6. Fee-payer signature at index 0 is canonical transaction ID
        let local_sig = versioned_tx.signatures[0].to_string();

        // 7. Serialize signed VersionedTransaction
        let signed_bytes = match bincode::serialize(&versioned_tx) {
            Ok(b) => b,
            Err(e) => {
                let _ = self.order_book.record_failure(
                    order.order_id,
                    &order.user_pubkey,
                    format!("Failed to serialize signed tx: {}", e),
                );
                return;
            }
        };
        let signed_tx_b64 = STANDARD.encode(&signed_bytes);

        // 8. Submit signed transaction via RPC
        let rpc_sig_res = self.broadcast_transaction(&signed_tx_b64).await;
        match rpc_sig_res {
            Ok(rpc_returned_sig) => {
                if rpc_returned_sig != local_sig {
                    warn!(
                        "RPC returned signature mismatch for order {}: expected {}, got {}",
                        order.order_id, local_sig, rpc_returned_sig
                    );
                    let _ = self.order_book.transition_status_with_validity_for_user(
                        order.order_id,
                        &order.user_pubkey,
                        &[LimitOrderStatus::TriggerDetected],
                        LimitOrderStatus::Unknown,
                        Some(local_sig.clone()),
                        Some("RPC returned signature mismatch".to_string()),
                        Some(candidate.last_valid_block_height),
                    );
                    return;
                }

                let _ = self.order_book.transition_status_with_validity_for_user(
                    order.order_id,
                    &order.user_pubkey,
                    &[LimitOrderStatus::TriggerDetected],
                    LimitOrderStatus::Submitted,
                    Some(local_sig.clone()),
                    None,
                    Some(candidate.last_valid_block_height),
                );

                // 9. Poll transaction status on-chain
                match poll_transaction_confirmation(
                    &self.http_client,
                    &self.config.rpc_url,
                    &local_sig,
                    15,
                )
                .await
                {
                    Ok(true) => {
                        let _ = self.order_book.transition_status_with_validity_for_user(
                            order.order_id,
                            &order.user_pubkey,
                            &[LimitOrderStatus::Submitted],
                            LimitOrderStatus::Confirmed,
                            Some(local_sig),
                            None,
                            Some(candidate.last_valid_block_height),
                        );
                    }
                    Ok(false) => {
                        // Ambiguous timeout: mark Unknown and preserve signature for reconciliation before retry
                        let _ = self.order_book.transition_status_with_validity_for_user(
                            order.order_id,
                            &order.user_pubkey,
                            &[LimitOrderStatus::Submitted],
                            LimitOrderStatus::Unknown,
                            Some(local_sig),
                            Some("Confirmation poll timed out. Preserving signature for reconciliation before retry.".to_string()),
                            Some(candidate.last_valid_block_height),
                        );
                    }
                    Err(err) => {
                        let _ = self.order_book.transition_status_with_validity_for_user(
                            order.order_id,
                            &order.user_pubkey,
                            &[LimitOrderStatus::Submitted],
                            LimitOrderStatus::FailedRetryable,
                            Some(local_sig),
                            Some(err),
                            Some(candidate.last_valid_block_height),
                        );
                    }
                }
            }
            Err(e) => {
                // Ambiguous broadcast or network error: mark Unknown, preserve signature, NEVER retry blindly
                warn!(
                    "Broadcast failed or ambiguous for order {}: {}",
                    order.order_id, e
                );
                let _ = self.order_book.transition_status_with_validity_for_user(
                    order.order_id,
                    &order.user_pubkey,
                    &[LimitOrderStatus::TriggerDetected, LimitOrderStatus::Submitted],
                    LimitOrderStatus::Unknown,
                    Some(local_sig),
                    Some(format!("Ambiguous broadcast: {}. Preserving signature for reconciliation before retry.", e)),
                    Some(candidate.last_valid_block_height),
                );
            }
        }

        drop(permit);
    }

}

