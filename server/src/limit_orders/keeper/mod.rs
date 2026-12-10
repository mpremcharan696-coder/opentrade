//! Autonomous Background Keeper Engine for PumpSwap Limit Orders.
//!
//! Enforces:
//! 1. Grouped pool monitoring: batches reads across active orders by pool address.
//! 2. Autonomous trigger evaluation using verified PumpSwap AMM math and venue fees.
//! 3. Atomic CAS order claiming preventing concurrent duplicate execution.
//! 4. Mode 1 desktop presence check: orders pause if client is offline or sleeping.
//! 5. Mode 2 autonomous execution: fresh blockhash, simulation, signing, broadcast, and confirmation tracking.
//! 6. Ambiguous submission reconciliation: never retries until on-chain verification confirms blockhash expired and transaction did not land.
//! 7. Automatic order expiry handling.
//! 8. Supervised Tokio background task with graceful shutdown, health reporting, and startup reconciliation.

mod auto;
mod dispatch;
mod jupiter;
mod launchlab;
mod pumpswap;
mod reconcile;

use base64::Engine;
use parking_lot::RwLock;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use shared_types::limit_order::{
    ExecutionProvider, LimitOrder, LimitOrderStatus,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};


use crate::jupiter::JupiterClient;

use super::mode1_service::Mode1Service;
use super::order_book::OrderBook;
use super::vault::Mode2VaultSigner;

/// Pool state cache entry to prevent redundant RPC calls within the same tick.
#[derive(Clone)]
pub struct CachedPoolState {
    pub pool_address: String,
    pub base_reserve: u64,
    pub vault_quote: u64,
    pub virtual_quote: i128,
    pub amm_fee_bps: u16,
    pub last_slot: u64,
    pub fetched_at: Instant,
}

/// Keeper configuration.
#[derive(Clone)]
pub struct KeeperConfig {
    pub tick_interval: Duration,
    pub pool_cache_ttl: Duration,
    pub max_concurrent_workers: usize,
    pub cluster: String,
    pub rpc_url: String,
    pub worker_id: String,
}

impl Default for KeeperConfig {
    fn default() -> Self {
        Self {
            tick_interval: Duration::from_millis(1500),
            pool_cache_ttl: Duration::from_millis(1000),
            max_concurrent_workers: 4,
            cluster: "mainnet-beta".to_string(),
            rpc_url: "https://api.mainnet-beta.solana.com".to_string(),
            worker_id: format!("keeper-worker-{}", std::process::id()),
        }
    }
}

/// Health metrics and operational state of the supervised keeper background task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeeperHealth {
    pub is_running: bool,
    pub last_sweep_at: Option<u64>,
    pub consecutive_errors: u64,
    pub total_sweeps: u64,
    pub reconciled_orders: u64,
    pub active_workers: usize,
}

/// Production autonomous limit order keeper.
pub struct LimitOrderKeeper {
    order_book: Arc<OrderBook>,
    mode1_service: Arc<Mode1Service>,
    vault_signer: Arc<Mode2VaultSigner>,
    config: KeeperConfig,
    pool_cache: RwLock<HashMap<String, CachedPoolState>>,
    mint_decimals_cache: RwLock<HashMap<String, u8>>,
    jupiter_client: JupiterClient,
    http_client: Client,
    semaphore: Arc<Semaphore>,
    health: Arc<RwLock<KeeperHealth>>,
}

impl LimitOrderKeeper {
    /// Creates a new LimitOrderKeeper. The keeper is NOT started automatically;
    /// it remains stopped until explicitly invoked via `start_supervised`.
    pub fn new(
        order_book: Arc<OrderBook>,
        mode1_service: Arc<Mode1Service>,
        vault_signer: Arc<Mode2VaultSigner>,
        config: KeeperConfig,
    ) -> Self {
        let max_workers = config.max_concurrent_workers;
        Self {
            order_book,
            mode1_service,
            vault_signer,
            config,
            pool_cache: RwLock::new(HashMap::new()),
            mint_decimals_cache: RwLock::new(HashMap::new()),
            jupiter_client: JupiterClient::from_env(),
            http_client: Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            semaphore: Arc::new(Semaphore::new(max_workers)),
            health: Arc::new(RwLock::new(KeeperHealth {
                is_running: false,
                last_sweep_at: None,
                consecutive_errors: 0,
                total_sweeps: 0,
                reconciled_orders: 0,
                active_workers: 0,
            })),
        }
    }

    /// Overrides the Jupiter API client (useful for deterministic mock testing).
    pub fn with_jupiter_client(mut self, jupiter_client: JupiterClient) -> Self {
        self.jupiter_client = jupiter_client;
        self
    }

    /// Returns current health snapshot.
    pub fn health(&self) -> KeeperHealth {
        self.health.read().clone()
    }

    /// Starts the keeper as a supervised Tokio background task with graceful shutdown.
    /// Recovers expired leases and reconciles unknown orders at startup before entering the sweep loop.
    pub fn start_supervised(
        self: Arc<Self>,
        cancel_token: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.health.write().is_running = true;
            info!("LimitOrderKeeper background task starting supervised execution...");

            // Run startup recovery: reclaim expired leases and reconcile ambiguous order submissions
            if let Err(e) = self.run_startup_recovery().await {
                warn!("Keeper startup recovery encountered errors: {}", e);
            }

            while !cancel_token.is_cancelled() {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        info!("LimitOrderKeeper cancellation token triggered. Shutting down gracefully...");
                        break;
                    }
                    _ = tokio::time::sleep(self.config.tick_interval) => {
                        let res = self.run_sweep().await;
                        let mut h = self.health.write();
                        h.last_sweep_at = Some(now_secs() as u64);
                        h.total_sweeps += 1;
                        if let Err(e) = res {
                            h.consecutive_errors += 1;
                            warn!("LimitOrderKeeper sweep error: {}", e);
                        } else {
                            h.consecutive_errors = 0;
                        }
                    }
                }
            }

            self.health.write().is_running = false;
            info!("LimitOrderKeeper supervised task stopped cleanly.");
        })
    }

    /// Recovers expired claims and reconciles orders left in an Unknown state on startup.

    pub async fn run_sweep(&self) -> Result<(), String> {
        let now_sec = now_secs();

        // 1. Recover expired worker leases back to Open
        let _ = self.order_book.db().recover_expired_leases();

        // 1b. Reconcile any runtime Unknown orders on-chain so they do not stay stuck until restart
        if let Err(e) = self.reconcile_unknown_orders("sweep").await {
            warn!("Unknown order reconciliation during sweep failed: {}", e);
        }

        // 2. Fetch all active orders
        let active_orders = self.order_book.list_active_orders();
        if active_orders.is_empty() {
            return Ok(());
        }

        // 3. Process expirations and partition remaining orders by execution provider
        let mut pool_groups: HashMap<String, Vec<LimitOrder>> = HashMap::new();
        let mut jupiter_orders: Vec<LimitOrder> = Vec::new();
        let mut launchlab_orders: Vec<LimitOrder> = Vec::new();
        let mut auto_orders: Vec<LimitOrder> = Vec::new();

        for order in active_orders {
            if now_sec >= order.expiry_timestamp {
                let _ = self.order_book.transition_status_for_user(
                    order.order_id,
                    &order.user_pubkey,
                    &[
                        LimitOrderStatus::Open,
                        LimitOrderStatus::FailedRetryable,
                        LimitOrderStatus::TriggerDetected,
                        LimitOrderStatus::AwaitingLocalSignature,
                    ],
                    LimitOrderStatus::Expired,
                    None,
                    Some("Order reached expiration timestamp".to_string()),
                );
                continue;
            }

            // A Mode 1 trigger is a pending approval request, not a fresh market order.
            // Keep it pending while valid, but still expire it above when its order deadline passes.
            if order.status == LimitOrderStatus::AwaitingLocalSignature {
                continue;
            }

            match order.execution_provider {
                ExecutionProvider::Auto => {
                    auto_orders.push(order);
                }
                ExecutionProvider::PumpSwap => {
                    pool_groups
                        .entry(order.pool_address.clone())
                        .or_default()
                        .push(order);
                }
                ExecutionProvider::Jupiter => {
                    jupiter_orders.push(order);
                }
                ExecutionProvider::LaunchLab => {
                    launchlab_orders.push(order);
                }
            }
        }

        // 4. Evaluate each PumpSwap pool group
        for (pool_address, orders) in pool_groups {
            let pool_state = match self.get_or_fetch_pool_state(&pool_address).await {
                Ok(s) => s,
                Err(e) => {
                    warn!("Failed to fetch pool state for {}: {}", pool_address, e);
                    continue;
                }
            };

            for order in orders {
                self.evaluate_order_and_dispatch(order, &pool_state).await;
            }
        }

        // 5. Evaluate Jupiter-only orders using fresh executable Jupiter quotes
        for order in jupiter_orders {
            self.evaluate_jupiter_order_and_dispatch(order).await;
        }

        // 6. Evaluate LaunchLab-only orders using fresh on-chain LaunchLab curve state
        for order in launchlab_orders {
            self.evaluate_launchlab_order_and_dispatch(order).await;
        }

        // 7. Evaluate Auto-routed orders across Jupiter, direct PumpSwap, and direct LaunchLab
        for order in auto_orders {
            self.evaluate_auto_order_and_dispatch(order).await;
        }

        Ok(())
    }

}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
