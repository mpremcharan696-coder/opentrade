//! Server state holding fee policy, strategy config, database, and limit order engine.

use crate::limit_orders::{
    KeeperConfig, KeyVaultProvider, LimitOrderDb, LimitOrderKeeper, LocalKmsKeyVaultProvider,
    Mode1Service, Mode2VaultSigner, OrderBook,
};
use shared_types::fee::{FeeConfig, FeeTier};
use solana_sdk::pubkey::Pubkey;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppStateError {
    #[error("Durable SQLite storage unavailable: {0}")]
    StorageUnavailable(String),
    #[error("KMS master encryption key unavailable: {0}")]
    MasterKeyMissing(String),
}

#[derive(Clone)]
pub struct AppState {
    pub inner: Arc<AppStateInner>,
}

pub struct AppStateInner {
    pub fee_config: FeeConfig,
    pub rpc_url: String,
    pub db: LimitOrderDb,
    pub order_book: Arc<OrderBook>,
    pub mode1_service: Arc<Mode1Service>,
    pub mode2_vault: Arc<Mode2VaultSigner>,
    pub keeper: Arc<LimitOrderKeeper>,
}

impl AppState {
    /// Initializes application state with durable storage and persistent KMS encryption key.
    /// Fails startup if SQLite database cannot open or migrate, or if master KMS key is missing.
    /// Does NOT silently fall back to an ephemeral in-memory database.
    pub fn new(fee_wallet: Pubkey, rpc_url: String) -> Result<Self, AppStateError> {
        let db_path = std::env::var("LIMIT_ORDER_DB_PATH")
            .unwrap_or_else(|_| "data/limit_orders.db".to_string());

        if let Some(parent) = std::path::Path::new(&db_path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AppStateError::StorageUnavailable(format!(
                        "Failed to create database directory {:?}: {}",
                        parent, e
                    ))
                })?;
            }
        }

        let db = LimitOrderDb::open(&db_path).map_err(|e| {
            AppStateError::StorageUnavailable(format!(
                "Failed to open durable SQLite database at {}: {}",
                db_path, e
            ))
        })?;

        let vault_provider = LocalKmsKeyVaultProvider::load_from_env_or_file()
            .map_err(|e| AppStateError::MasterKeyMissing(e.to_string()))?;

        Ok(Self::with_db_and_vault(
            fee_wallet,
            rpc_url,
            db,
            Arc::new(vault_provider),
        ))
    }

    /// Creates an in-memory application state for isolated testing only.
    pub fn in_memory_for_tests(fee_wallet: Pubkey, rpc_url: String) -> Self {
        let db = LimitOrderDb::in_memory().expect("in-memory db open failed");
        let vault_provider = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
        Self::with_db_and_vault(fee_wallet, rpc_url, db, vault_provider)
    }

    /// Legacy in-memory helper for unit tests.
    pub fn in_memory(fee_wallet: Pubkey, rpc_url: String) -> Self {
        Self::in_memory_for_tests(fee_wallet, rpc_url)
    }

    /// Constructs AppState with custom db and vault provider.
    pub fn with_db_and_vault(
        fee_wallet: Pubkey,
        rpc_url: String,
        db: LimitOrderDb,
        vault_provider: Arc<dyn KeyVaultProvider>,
    ) -> Self {
        let order_book = Arc::new(OrderBook::new(db.clone()));
        let mode1_service = Arc::new(Mode1Service::new(order_book.clone()));
        let mode2_vault = Arc::new(Mode2VaultSigner::new(
            db.clone(),
            vault_provider,
            "mainnet-beta",
        ));

        let keeper_config = KeeperConfig {
            rpc_url: rpc_url.clone(),
            ..Default::default()
        };
        let keeper = Arc::new(LimitOrderKeeper::new(
            order_book.clone(),
            mode1_service.clone(),
            mode2_vault.clone(),
            keeper_config,
        ));

        Self {
            inner: Arc::new(AppStateInner {
                fee_config: FeeConfig {
                    version: 1,
                    fee_wallet,
                    tier: FeeTier::Default,
                },
                rpc_url,
                db,
                order_book,
                mode1_service,
                mode2_vault,
                keeper,
            }),
        }
    }
}
