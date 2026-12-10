//! Concurrent Transactional Order Book for Limit Orders.
//!
//! Provides atomic lifecycle transitions, deterministic cancel/execute race handling,
//! monotonic order ID generation per user, and retry tracking backed by SQLite WAL persistence.

use super::db::LimitOrderDb;
use shared_types::limit_order::{
    CreateLimitOrderRequest, ExecutionProvider, LimitOrder, LimitOrderMode, LimitOrderStatus,
    OrderSignatureRequest,
};

/// Transactional store for active and historical limit orders backed by SQLite.
#[derive(Clone)]
pub struct OrderBook {
    db: LimitOrderDb,
}

impl OrderBook {
    pub fn new(db: LimitOrderDb) -> Self {
        Self { db }
    }

    /// Creates and persists a new limit order in `Open` state within a database transaction.
    pub fn create_order(&self, req: CreateLimitOrderRequest) -> Result<LimitOrder, String> {
        if req.input_amount_atomic == 0 {
            return Err("Input amount must be greater than zero".to_string());
        }
        if req.minimum_output_atomic == 0 {
            return Err("Minimum output must be greater than zero".to_string());
        }
        if req.expiry_seconds <= 0 {
            return Err("Expiry must be in the future".to_string());
        }
        if req.base_mint == req.quote_mint {
            return Err("Base mint and quote mint must be distinct".to_string());
        }
        if req.execution_provider == ExecutionProvider::PumpSwap
            && req.pool_address.trim().is_empty()
        {
            return Err("PumpSwap limit orders require a pool_address".to_string());
        }

        // Mode 2 specific checks
        if req.execution_mode == LimitOrderMode::ServerAuthorized {
            let authorized = req.authorized_signer_pubkey.as_deref().ok_or(
                "Mode 2 requires an explicit dedicated trading wallet as authorized signer",
            )?;
            if authorized == req.user_pubkey {
                return Err("Mode 2 security violation: Primary user wallet cannot be used as server signer".to_string());
            }
            let consent = req
                .consent
                .as_ref()
                .ok_or("Mode 2 requires an explicit user consent record")?;
            let min_floors = req.required_floors();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let requested_expiry = now.saturating_add(req.expiry_seconds);
            let pool_ok = match req.execution_provider {
                ExecutionProvider::PumpSwap => consent.allowed_pool == req.pool_address,
                ExecutionProvider::LaunchLab => {
                    req.pool_address.is_empty() || consent.allowed_pool == req.pool_address
                }
                ExecutionProvider::Jupiter | ExecutionProvider::Auto => true,
            };
            if consent.user_pubkey != req.user_pubkey
                || consent.dedicated_wallet_pubkey != authorized
                || consent.allowed_provider != req.execution_provider
                || consent.max_input_spend_atomic < req.input_amount_atomic
                || !pool_ok
                || consent.allowed_program != req.execution_provider.expected_program_id()
                || consent.side != req.order_type.trade_side()
                || consent.revoked
                || consent.consent_token.trim().is_empty()
                || consent.expiry_timestamp < requested_expiry
                || min_floors
                    .iter()
                    .any(|floor| *floor < consent.min_output_atomic)
            {
                return Err(
                    "Mode 2 consent does not match the requested order or exceeds its limits"
                        .to_string(),
                );
            }
        }

        self.db
            .create_order(req)
            .map_err(|e| format!("Database error creating order: {}", e))
    }

    /// Fetches an order by its unique order ID.
    pub fn get_order_for_user(&self, order_id: u64, user_pubkey: &str) -> Option<LimitOrder> {
        self.db
            .get_order_for_user(order_id, user_pubkey)
            .ok()
            .flatten()
    }

    /// Compatibility lookup that fails closed when per-user order IDs collide.
    pub fn get_order(&self, order_id: u64) -> Option<LimitOrder> {
        self.db.get_order(order_id).ok().flatten()
    }

    /// Lists all orders for a specific user.
    pub fn list_orders_for_user(&self, user_pubkey: &str) -> Vec<LimitOrder> {
        self.db
            .list_orders_for_user(user_pubkey)
            .unwrap_or_default()
    }

    /// Lists all active orders eligible for trigger monitoring.
    pub fn list_active_orders(&self) -> Vec<LimitOrder> {
        self.db.list_active_orders().unwrap_or_default()
    }

    /// Cancels an active limit order. Deterministic race resolution: fails if already terminal or filled.
    pub fn cancel_order(&self, order_id: u64, user_pubkey: &str) -> Result<LimitOrder, String> {
        self.db
            .cancel_order(order_id, user_pubkey)
            .map_err(|e| e.to_string())
    }

    /// Atomically claims an order for execution by a keeper worker.
    pub fn claim_order_for_user(
        &self,
        order_id: u64,
        user_pubkey: &str,
        worker_id: &str,
        lease_duration_secs: u64,
    ) -> Result<bool, String> {
        self.db
            .claim_order_for_user(order_id, user_pubkey, worker_id, lease_duration_secs)
            .map_err(|e| e.to_string())
    }

    /// Legacy API refuses ambiguous IDs.
    pub fn claim_order_for_execution(
        &self,
        order_id: u64,
        worker_id: &str,
        lease_duration_secs: u64,
    ) -> Result<bool, String> {
        self.db
            .claim_order_for_execution(order_id, worker_id, lease_duration_secs)
            .map_err(|e| e.to_string())
    }

    /// Releases an order claim back to Open state.
    pub fn release_order_claim_for_user(&self, order_id: u64, user_pubkey: &str) {
        let _ = self.db.release_order_claim_for_user(order_id, user_pubkey);
    }

    /// Transitions order status with validation against allowed precursor states and persists validity bound.
    pub fn transition_status_with_validity_for_user(
        &self,
        order_id: u64,
        user_pubkey: &str,
        allowed_precursors: &[LimitOrderStatus],
        new_status: LimitOrderStatus,
        signature: Option<String>,
        failure_reason: Option<String>,
        last_valid_block_height: Option<u64>,
    ) -> Result<LimitOrder, String> {
        self.db
            .transition_status_with_validity_for_user(
                order_id,
                user_pubkey,
                allowed_precursors,
                new_status,
                signature,
                failure_reason,
                last_valid_block_height,
            )
            .map_err(|e| e.to_string())
    }

    /// Legacy transition API refuses ambiguous IDs.
    pub fn transition_status_with_validity(
        &self,
        order_id: u64,
        allowed_precursors: &[LimitOrderStatus],
        new_status: LimitOrderStatus,
        signature: Option<String>,
        failure_reason: Option<String>,
        last_valid_block_height: Option<u64>,
    ) -> Result<LimitOrder, String> {
        let order = self
            .get_order(order_id)
            .ok_or_else(|| format!("Order {} missing or ambiguous", order_id))?;
        self.transition_status_with_validity_for_user(
            order_id,
            &order.user_pubkey,
            allowed_precursors,
            new_status,
            signature,
            failure_reason,
            last_valid_block_height,
        )
    }

    /// Transitions order status with validation against allowed precursor states.
    pub fn transition_status_for_user(
        &self,
        order_id: u64,
        user_pubkey: &str,
        allowed_precursors: &[LimitOrderStatus],
        new_status: LimitOrderStatus,
        signature: Option<String>,
        failure_reason: Option<String>,
    ) -> Result<LimitOrder, String> {
        self.transition_status_with_validity_for_user(
            order_id,
            user_pubkey,
            allowed_precursors,
            new_status,
            signature,
            failure_reason,
            None,
        )
    }

    pub fn transition_status(
        &self,
        order_id: u64,
        allowed_precursors: &[LimitOrderStatus],
        new_status: LimitOrderStatus,
        signature: Option<String>,
        failure_reason: Option<String>,
    ) -> Result<LimitOrder, String> {
        self.transition_status_with_validity(
            order_id,
            allowed_precursors,
            new_status,
            signature,
            failure_reason,
            None,
        )
    }

    /// Records an execution failure, incrementing the retry counter.
    pub fn record_failure(
        &self,
        order_id: u64,
        user_pubkey: &str,
        failure_reason: String,
    ) -> Result<LimitOrder, String> {
        let order = self
            .get_order_for_user(order_id, user_pubkey)
            .ok_or_else(|| format!("Order {} not found", order_id))?;

        let new_status = if order.retry_count + 1 >= order.max_retries {
            LimitOrderStatus::FailedPermanent
        } else {
            LimitOrderStatus::FailedRetryable
        };

        self.transition_status_for_user(
            order_id,
            user_pubkey,
            &[
                LimitOrderStatus::Open,
                LimitOrderStatus::TriggerDetected,
                LimitOrderStatus::AwaitingLocalSignature,
                LimitOrderStatus::Submitted,
                LimitOrderStatus::FailedRetryable,
            ],
            new_status,
            None,
            Some(failure_reason),
        )
    }

    /// Sets a pending Mode 1 signature request for an order whose trigger fired.
    pub fn set_pending_signature(
        &self,
        order_id: u64,
        user_pubkey: &str,
        sig_request: OrderSignatureRequest,
    ) {
        let _ = self
            .db
            .set_pending_signature(order_id, user_pubkey, &sig_request);
    }

    /// Clears a pending Mode 1 signature request.
    pub fn clear_pending_signature(&self, order_id: u64, user_pubkey: &str) {
        let _ = self.db.clear_pending_signature(order_id, user_pubkey);
    }

    /// Lists pending signature requests for a specific user.
    pub fn list_pending_signatures_for_user(
        &self,
        user_pubkey: &str,
    ) -> Vec<OrderSignatureRequest> {
        self.db
            .list_pending_signatures_for_user(user_pubkey)
            .unwrap_or_default()
    }

    /// Exposes the underlying database.
    pub fn db(&self) -> &LimitOrderDb {
        &self.db
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limit_orders::db::LimitOrderDb;
    use shared_types::limit_order::{
        CreateLimitOrderRequest, ExecutionProvider, LimitOrderMode, LimitOrderType,
    };

    #[test]
    fn record_failure_transitions_to_failed_permanent_at_max_retries() {
        let db = LimitOrderDb::in_memory().unwrap();
        let ob = OrderBook::new(db);
        let user = "UserWallet1111111111111111111111111111111";

        let order = ob
            .create_order(CreateLimitOrderRequest {
                user_pubkey: user.to_string(),
                authorized_signer_pubkey: None,
                execution_mode: LimitOrderMode::LocalSigning,
                execution_provider: ExecutionProvider::PumpSwap,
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

        assert!(order.max_retries >= 2);
        for expected_retry in 1..order.max_retries {
            let updated = ob
                .record_failure(order.order_id, user, format!("err {expected_retry}"))
                .unwrap();
            assert_eq!(updated.status, LimitOrderStatus::FailedRetryable);
            assert_eq!(updated.retry_count, expected_retry);
        }

        let terminal = ob
            .record_failure(order.order_id, user, "final failure".to_string())
            .unwrap();
        assert_eq!(terminal.status, LimitOrderStatus::FailedPermanent);
        assert!(terminal.status.is_terminal());
        assert_eq!(terminal.retry_count, order.max_retries);
    }
}
