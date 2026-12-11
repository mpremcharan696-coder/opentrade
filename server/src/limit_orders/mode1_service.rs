//! Mode 1: Local Signing Service and Client Heartbeat Tracking.
//!
//! Enforces:
//! 1. User private key remains on client device.
//! 2. Orders pause if desktop client is offline, sleeping, or locked.
//! 3. Re-evaluates triggers and generates fresh quotes upon reconnect.
//! 4. Never falsely marks orders filled or queues stale transactions when offline.

use parking_lot::RwLock;
use shared_types::limit_order::{LimitOrder, LimitOrderStatus, OrderSignatureRequest};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::order_book::OrderBook;

/// Timeout threshold after which a client is considered offline (e.g. laptop asleep, app closed).
pub const CLIENT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);

/// Service managing Mode 1 desktop notifications, client heartbeats, and online presence.
pub struct Mode1Service {
    order_book: Arc<OrderBook>,
    /// Last seen heartbeat timestamp per user pubkey.
    client_heartbeats: RwLock<HashMap<String, Instant>>,
}

impl Mode1Service {
    pub fn new(order_book: Arc<OrderBook>) -> Self {
        Self {
            order_book,
            client_heartbeats: RwLock::new(HashMap::new()),
        }
    }

    /// Records an active heartbeat from an unlocked, online desktop client.
    pub fn record_heartbeat(&self, user_pubkey: &str) {
        self.client_heartbeats
            .write()
            .insert(user_pubkey.to_string(), Instant::now());
    }

    /// Checks whether the desktop client is currently online and unlocked.
    pub fn is_client_online(&self, user_pubkey: &str) -> bool {
        if let Some(&last_seen) = self.client_heartbeats.read().get(user_pubkey) {
            Instant::now().duration_since(last_seen) < CLIENT_HEARTBEAT_TIMEOUT
        } else {
            false
        }
    }

    /// Dispatches a trigger event for a Mode 1 order.
    ///
    /// If client is offline, does NOT mark the order filled or queue an execution transaction.
    /// Reverts or retains status as `Open` until client is verified online.
    pub fn notify_order_ready(
        &self,
        order: &LimitOrder,
        sig_request: OrderSignatureRequest,
    ) -> Result<LimitOrder, String> {
        let is_online = self.is_client_online(&order.user_pubkey);
        if !is_online {
            return Err(format!(
                "Desktop client for user {} is offline or locked. Order {} paused.",
                order.user_pubkey, order.order_id
            ));
        }

        // Transition order status to AwaitingLocalSignature
        let updated = self.order_book.transition_status_for_user(
            order.order_id,
            &order.user_pubkey,
            &[
                LimitOrderStatus::Open,
                LimitOrderStatus::FailedRetryable,
                LimitOrderStatus::TriggerDetected,
            ],
            LimitOrderStatus::AwaitingLocalSignature,
            None,
            None,
        )?;

        // Store pending signature request for the desktop app to retrieve
        self.order_book
            .set_pending_signature(order.order_id, &order.user_pubkey, sig_request);

        Ok(updated)
    }

    /// Called on routine client heartbeats:
    /// Records online liveness and only expires `AwaitingLocalSignature` requests whose
    /// pending candidate has expired or is missing. Valid pending signature requests stay intact.
    pub fn handle_client_heartbeat(&self, user_pubkey: &str) -> Vec<LimitOrder> {
        self.record_heartbeat(user_pubkey);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let pending_by_order: std::collections::HashMap<u64, i64> = self
            .order_book
            .list_pending_signatures_for_user(user_pubkey)
            .into_iter()
            .map(|req| (req.order_id, req.candidate_expires_at))
            .collect();

        let user_orders = self.order_book.list_orders_for_user(user_pubkey);
        let mut expired_or_missing = Vec::new();

        for o in user_orders {
            if o.status == LimitOrderStatus::AwaitingLocalSignature {
                let is_expired_or_missing = pending_by_order
                    .get(&o.order_id)
                    .map(|&exp| now >= exp)
                    .unwrap_or(true);
                if is_expired_or_missing
                    && let Ok(updated) = self.order_book.transition_status_for_user(
                        o.order_id,
                        user_pubkey,
                        &[LimitOrderStatus::AwaitingLocalSignature],
                        LimitOrderStatus::Open,
                        None,
                        Some(
                            "Pending local signature expired; re-evaluating fresh trigger"
                                .to_string(),
                        ),
                    )
                {
                    self.order_book
                        .clear_pending_signature(o.order_id, user_pubkey);
                    expired_or_missing.push(updated);
                }
            }
        }

        expired_or_missing
    }

    /// Called when a client explicitly reconnects or resets local session state:
    /// Resumes monitoring and cleans up any expired `AwaitingLocalSignature` requests so triggers
    /// are freshly re-evaluated.
    pub fn handle_client_reconnect(&self, user_pubkey: &str) -> Vec<LimitOrder> {
        self.record_heartbeat(user_pubkey);

        let user_orders = self.order_book.list_orders_for_user(user_pubkey);
        let mut resumed = Vec::new();

        for o in user_orders {
            if o.status == LimitOrderStatus::AwaitingLocalSignature {
                // Return to Open to force a fresh quote and trigger re-check
                if let Ok(updated) = self.order_book.transition_status_for_user(
                    o.order_id,
                    user_pubkey,
                    &[LimitOrderStatus::AwaitingLocalSignature],
                    LimitOrderStatus::Open,
                    None,
                    Some("Resumed after client reconnect; re-evaluating fresh trigger".to_string()),
                ) {
                    self.order_book
                        .clear_pending_signature(o.order_id, user_pubkey);
                    resumed.push(updated);
                }
            }
        }

        resumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limit_orders::db::LimitOrderDb;
    use shared_types::limit_order::LimitOrderMode;
    use shared_types::limit_order::LimitOrderType;
    use shared_types::swap::PreparedSwapCandidate;
    use shared_types::swap::SwapCandidateSummary;

    #[test]
    fn test_mode1_offline_pauses_order() {
        let db = LimitOrderDb::in_memory().unwrap();
        let ob = Arc::new(OrderBook::new(db));
        let svc = Mode1Service::new(ob.clone());
        let user = "UserWallet1111111111111111111111111111111";

        let order = ob
            .create_order(shared_types::limit_order::CreateLimitOrderRequest {
                user_pubkey: user.to_string(),
                authorized_signer_pubkey: None,
                execution_mode: LimitOrderMode::LocalSigning,
                execution_provider: shared_types::limit_order::ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA".to_string(),
                base_mint: "Mint111111111111111111111111111111111111111".to_string(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 1_000_000_000,
                target_price_fp: Some(10_000_000),
                minimum_output_atomic: 50_000_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds: 3600,
                consent: None,
            })
            .unwrap();

        let sig_req = OrderSignatureRequest {
            order_id: order.order_id,
            execution_mode: LimitOrderMode::LocalSigning,
            candidate: make_dummy_candidate(user),
            trigger_reason: "Target price reached".to_string(),
            quote_freshness_slot: 12345,
            candidate_expires_at: 2000,
        };

        // Client has NOT sent heartbeat -> offline!
        let res = svc.notify_order_ready(&order, sig_req.clone());
        assert!(res.is_err());
        assert_eq!(
            ob.get_order(order.order_id).unwrap().status,
            LimitOrderStatus::Open
        );

        // Now client comes online
        svc.record_heartbeat(user);
        assert!(svc.is_client_online(user));

        let res_online = svc.notify_order_ready(&order, sig_req);
        assert!(res_online.is_ok());
        assert_eq!(
            ob.get_order(order.order_id).unwrap().status,
            LimitOrderStatus::AwaitingLocalSignature
        );
    }

    #[test]
    fn test_routine_heartbeat_preserves_valid_pending_signatures() {
        let db = LimitOrderDb::in_memory().unwrap();
        let ob = Arc::new(OrderBook::new(db));
        let svc = Mode1Service::new(ob.clone());
        let user = "UserWallet1111111111111111111111111111111";

        let order = ob
            .create_order(shared_types::limit_order::CreateLimitOrderRequest {
                user_pubkey: user.to_string(),
                authorized_signer_pubkey: None,
                execution_mode: LimitOrderMode::LocalSigning,
                execution_provider: shared_types::limit_order::ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA".to_string(),
                base_mint: "Mint111111111111111111111111111111111111111".to_string(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 1_000_000_000,
                target_price_fp: Some(10_000_000),
                minimum_output_atomic: 50_000_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds: 3600,
                consent: None,
            })
            .unwrap();

        svc.record_heartbeat(user);
        let future_exp = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            + 300) as i64;
        let sig_req = OrderSignatureRequest {
            order_id: order.order_id,
            execution_mode: LimitOrderMode::LocalSigning,
            candidate: make_dummy_candidate(user),
            trigger_reason: "Target price reached".to_string(),
            quote_freshness_slot: 12345,
            candidate_expires_at: future_exp,
        };
        svc.notify_order_ready(&order, sig_req).unwrap();

        // Routine heartbeat must keep valid pending signature intact
        let reset = svc.handle_client_heartbeat(user);
        assert!(reset.is_empty());
        assert_eq!(
            ob.get_order(order.order_id).unwrap().status,
            LimitOrderStatus::AwaitingLocalSignature
        );
        assert_eq!(ob.list_pending_signatures_for_user(user).len(), 1);
    }

    fn make_dummy_candidate(signer: &str) -> PreparedSwapCandidate {
        PreparedSwapCandidate {
            candidate_id: "cand_test".to_string(),
            selected_route_source: "pumpswap".to_string(),
            venue: "PumpSwap AMM".to_string(),
            pool_address: Some("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA".to_string()),
            input_mint: "So11111111111111111111111111111111111111112".to_string(),
            output_mint: "TokenMint1111111111111111111111111111111111".to_string(),
            input_amount_atomic: 1_000_000_000,
            estimated_output_atomic: 60_000_000,
            minimum_output_atomic: 55_000_000,
            slippage_bps: 100,
            recent_blockhash: "GHtXQBsoZHVnNFa9BpUCqW5W4fbd23vmaWJwgLrhUBjg".to_string(),
            last_valid_block_height: 1000,
            state_slot: 100,
            created_at: "2026-11-06T12:00:00Z".to_string(),
            expires_at: "2026-11-06T12:01:00Z".to_string(),
            unsigned_tx_base64: "".to_string(),
            summary: SwapCandidateSummary {
                instructions: Vec::new(),
                program_ids: vec!["pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA".to_string()],
                writable_accounts: Vec::new(),
                signer_accounts: vec![signer.to_string()],
                compute_unit_limit: 200_000,
                priority_fee_micro_lamports: 50_000,
                platform_fee_bps: 20,
                platform_fee_atomic: 2_000_000,
                platform_fee_recipient: shared_types::fee::CONFIGURED_PLATFORM_TREASURY.to_string(),
                venue_fee_atomic: None,
                estimated_rent_lamports: 0,
                total_sol_required_atomic: 1_002_000_000,
                tx_byte_size: 250,
                quote_freshness_ms: 50,
            },
            order_trigger_leg: None,
            address_lookup_tables: Vec::new(),
            jito_tip_lamports: 0,
            jito_tip_recipient: None,
        }
    }
}
