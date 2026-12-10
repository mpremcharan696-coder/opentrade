//! Transactional SQLite Persistence for Limit Orders, Security State, and Audit Logs.
//!
//! Enforces:
//! 1. Single-writer SQLite with WAL mode (`PRAGMA journal_mode = WAL`).
//! 2. ACID transactions across orders, monotonic sequence counters, nonces, and consents.
//! 3. Replay prevention with unique nonce persistence.
//! 4. Atomic CAS order claiming with worker lease timeouts.
//! 5. Startup recovery for expired claims.

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use shared_types::intent::TradeSide;
use shared_types::limit_order::{
    CreateLimitOrderRequest, ExecutionProvider, LimitOrder, LimitOrderAuditAction,
    LimitOrderAuditEntry, LimitOrderMode, LimitOrderStatus, LimitOrderType, OrderSignatureRequest,
    ServerAuthorizedConsent,
};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Order {0} not found")]
    OrderNotFound(u64),
    #[error("Invalid state transition for order {order_id}: current state {current:?}")]
    InvalidStateTransition {
        order_id: u64,
        current: LimitOrderStatus,
    },
    #[error("Replay attack detected: nonce {0} already used")]
    ReplayDetected(String),
    #[error("Database constraint violation: {0}")]
    ConstraintViolation(String),
}

/// Transactional SQLite store for limit orders and security credentials.
#[derive(Clone)]
pub struct LimitOrderDb {
    conn: Arc<Mutex<Connection>>,
    db_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DedicatedWalletRecord {
    pub wallet_pubkey: String,
    pub owner_pubkey: String,
    pub encrypted_key_material: Vec<u8>,
    pub encrypted_dek: Vec<u8>,
    pub nonce: Vec<u8>,
    pub key_version: u32,
    pub revoked: bool,
    pub created_at: i64,
}

impl LimitOrderDb {
    /// Opens or creates the SQLite database at `db_path` and runs schema migrations.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path_buf = db_path.as_ref().to_path_buf();
        let path_str = path_buf.to_string_lossy().to_string();
        let conn = Connection::open(&path_buf)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: Some(path_str),
        };
        db.init_schema()?;
        db.recover_expired_leases()?;
        Ok(db)
    }

    /// Creates an in-memory SQLite database (for unit tests).
    pub fn in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: None,
        };
        db.init_schema()?;
        Ok(db)
    }

    /// Verifies database connectivity and readiness.
    pub fn check_readiness(&self) -> Result<(), DbError> {
        let conn = self.conn.lock();
        conn.query_row("SELECT 1", [], |_| Ok(()))?;
        Ok(())
    }

    /// Queries the active SQLite journal mode (`PRAGMA journal_mode;`).
    pub fn get_journal_mode(&self) -> Result<String, DbError> {
        let conn = self.conn.lock();
        let mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
        Ok(mode)
    }

    /// Returns the database path, if file-backed.
    pub fn db_path(&self) -> Option<&str> {
        self.db_path.as_deref()
    }

    fn init_schema(&self) -> Result<(), DbError> {
        let conn = self.conn.lock();
        conn.execute_batch(
            r#"
            -- Nonce deduplication table for Ed25519 request authentication
            CREATE TABLE IF NOT EXISTS seen_nonces (
                nonce TEXT PRIMARY KEY,
                user_pubkey TEXT NOT NULL,
                action TEXT NOT NULL,
                timestamp_ms INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_seen_nonces_timestamp ON seen_nonces (timestamp_ms);

            -- Per-user monotonic order sequence tracking
            CREATE TABLE IF NOT EXISTS user_sequences (
                user_pubkey TEXT PRIMARY KEY,
                next_order_id INTEGER NOT NULL
            );

            -- Primary limit orders table
            CREATE TABLE IF NOT EXISTS limit_orders (
                order_id INTEGER NOT NULL,
                user_pubkey TEXT NOT NULL,
                authorized_signer_pubkey TEXT,
                execution_mode TEXT NOT NULL,
                order_type TEXT NOT NULL,
                pool_address TEXT NOT NULL,
                base_mint TEXT NOT NULL,
                quote_mint TEXT NOT NULL,
                input_amount_atomic INTEGER NOT NULL,
                target_price_fp TEXT,
                minimum_output_atomic INTEGER NOT NULL,
                tp_trigger_price_fp TEXT,
                tp_min_output_atomic INTEGER,
                sl_trigger_price_fp TEXT,
                sl_execution_floor_atomic INTEGER,
                slippage_bps INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                expiry_timestamp INTEGER NOT NULL,
                status TEXT NOT NULL,
                last_attempt_at INTEGER,
                retry_count INTEGER NOT NULL DEFAULT 0,
                max_retries INTEGER NOT NULL DEFAULT 5,
                signature TEXT,
                failure_reason TEXT,
                last_valid_block_height INTEGER,
                execution_provider TEXT NOT NULL DEFAULT '"pumpswap"',
                claim_worker_id TEXT,
                claim_expires_at INTEGER,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (user_pubkey, order_id)
            );
            CREATE INDEX IF NOT EXISTS idx_orders_status ON limit_orders (status);
            CREATE INDEX IF NOT EXISTS idx_orders_pool ON limit_orders (pool_address, status);

            -- Mode 2 User consent records
            CREATE TABLE IF NOT EXISTS server_consents (
                order_id INTEGER NOT NULL,
                user_pubkey TEXT NOT NULL,
                dedicated_wallet_pubkey TEXT NOT NULL,
                max_input_spend_atomic INTEGER NOT NULL,
                min_output_atomic INTEGER NOT NULL,
                allowed_pool TEXT NOT NULL,
                allowed_program TEXT NOT NULL,
                allowed_provider TEXT NOT NULL DEFAULT '"pumpswap"',
                side TEXT NOT NULL,
                expiry_timestamp INTEGER NOT NULL,
                consent_token TEXT NOT NULL,
                revoked INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (user_pubkey, order_id)
            );

            -- Dedicated sub-wallets stored with envelope encryption
            CREATE TABLE IF NOT EXISTS dedicated_wallets (
                wallet_pubkey TEXT PRIMARY KEY,
                owner_pubkey TEXT NOT NULL,
                encrypted_key_material BLOB NOT NULL,
                encrypted_dek BLOB NOT NULL,
                nonce BLOB NOT NULL,
                key_version INTEGER NOT NULL DEFAULT 1,
                revoked INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_dedicated_owner ON dedicated_wallets (owner_pubkey);

            -- Append-only audit log
            CREATE TABLE IF NOT EXISTS audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_ms INTEGER NOT NULL,
                wallet_pubkey TEXT NOT NULL,
                order_id INTEGER NOT NULL,
                candidate_id TEXT,
                action TEXT NOT NULL,
                reason TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_audit_wallet ON audit_log (wallet_pubkey);

            -- Pending Mode 1 signatures table
            CREATE TABLE IF NOT EXISTS pending_signatures (
                order_id INTEGER NOT NULL,
                user_pubkey TEXT NOT NULL,
                sig_request_json TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (user_pubkey, order_id)
            );
            "#,
        )?;

        // Ensure backward-compatible schema migration for existing databases
        let _ = conn.execute(
            "ALTER TABLE limit_orders ADD COLUMN last_valid_block_height INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE limit_orders ADD COLUMN execution_provider TEXT NOT NULL DEFAULT '\"pumpswap\"'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE server_consents ADD COLUMN allowed_provider TEXT NOT NULL DEFAULT '\"pumpswap\"'",
            [],
        );

        Ok(())
    }

    /// Records a nonce. Returns `Ok(true)` if newly recorded, or `Ok(false)` if already seen.
    pub fn record_nonce_if_not_seen(
        &self,
        nonce: &str,
        user_pubkey: &str,
        action: &str,
        timestamp_ms: u64,
    ) -> Result<bool, DbError> {
        let conn = self.conn.lock();
        let now = now_secs();
        let res = conn.execute(
            "INSERT OR IGNORE INTO seen_nonces (nonce, user_pubkey, action, timestamp_ms, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![nonce, user_pubkey, action, timestamp_ms as i64, now],
        )?;
        Ok(res > 0)
    }

    /// Prunes nonces older than `cutoff_timestamp_ms`.
    pub fn prune_expired_nonces(&self, cutoff_timestamp_ms: u64) -> Result<usize, DbError> {
        let conn = self.conn.lock();
        let pruned = conn.execute(
            "DELETE FROM seen_nonces WHERE timestamp_ms < ?1",
            params![cutoff_timestamp_ms as i64],
        )?;
        Ok(pruned)
    }

    /// Creates and persists a new limit order within an ACID transaction.
    pub fn create_order(&self, req: CreateLimitOrderRequest) -> Result<LimitOrder, DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        // Monotonic per-user order ID tracking
        let next_id: u64 = {
            let current: Option<u64> = tx
                .query_row(
                    "SELECT next_order_id FROM user_sequences WHERE user_pubkey = ?1",
                    params![&req.user_pubkey],
                    |r| r.get(0),
                )
                .optional()?;

            let next = match current {
                Some(curr) => curr.checked_add(1).ok_or_else(|| {
                    DbError::ConstraintViolation("User order sequence overflow".to_string())
                })?,
                None => 1,
            };

            tx.execute(
                "INSERT INTO user_sequences (user_pubkey, next_order_id) VALUES (?1, ?2)
                 ON CONFLICT(user_pubkey) DO UPDATE SET next_order_id = ?2",
                params![&req.user_pubkey, next],
            )?;
            next
        };

        if req.execution_mode == LimitOrderMode::ServerAuthorized {
            let consent = req.consent.as_ref().ok_or_else(|| {
                DbError::ConstraintViolation(
                    "Mode 2 order is missing its consent record".to_string(),
                )
            })?;
            if consent.allowed_order_id != 0 && consent.allowed_order_id != next_id {
                return Err(DbError::ConstraintViolation(
                    "Mode 2 consent is bound to a different order ID".to_string(),
                ));
            }
            let wallet_pubkey = req.authorized_signer_pubkey.as_deref().ok_or_else(|| {
                DbError::ConstraintViolation(
                    "Mode 2 order is missing its dedicated wallet".to_string(),
                )
            })?;
            let wallet: Option<(String, i32)> = tx
                .query_row(
                    "SELECT owner_pubkey, revoked FROM dedicated_wallets WHERE wallet_pubkey = ?1",
                    params![wallet_pubkey],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match wallet {
                Some((owner, revoked)) if owner == req.user_pubkey && revoked == 0 => {}
                _ => {
                    return Err(DbError::ConstraintViolation(
                        "Mode 2 signer is not an active dedicated wallet owned by this user"
                            .to_string(),
                    ));
                }
            }
        }

        let now = now_secs();
        let expiry = now + req.expiry_seconds;
        if req.execution_mode == LimitOrderMode::ServerAuthorized {
            let consent = req.consent.as_ref().ok_or_else(|| {
                DbError::ConstraintViolation(
                    "Mode 2 order is missing its consent record".to_string(),
                )
            })?;
            if consent.expiry_timestamp < expiry {
                return Err(DbError::ConstraintViolation(
                    "Mode 2 consent expires before the order".to_string(),
                ));
            }
        }
        let initial_status = LimitOrderStatus::Open;

        tx.execute(
            r#"
            INSERT INTO limit_orders (
                order_id, user_pubkey, authorized_signer_pubkey, execution_mode, order_type,
                pool_address, base_mint, quote_mint, input_amount_atomic, target_price_fp,
                minimum_output_atomic, tp_trigger_price_fp, tp_min_output_atomic,
                sl_trigger_price_fp, sl_execution_floor_atomic, slippage_bps, created_at,
                expiry_timestamp, status, last_attempt_at, retry_count, max_retries,
                signature, failure_reason, execution_provider, claim_worker_id, claim_expires_at, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, NULL, 0, 5, NULL, NULL, ?20, NULL, NULL, ?17
            )
            "#,
            params![
                next_id,
                &req.user_pubkey,
                req.authorized_signer_pubkey.as_deref(),
                serde_json::to_string(&req.execution_mode)?,
                serde_json::to_string(&req.order_type)?,
                &req.pool_address,
                &req.base_mint,
                &req.quote_mint,
                req.input_amount_atomic as i64,
                req.target_price_fp.map(|v| v.to_string()),
                req.minimum_output_atomic as i64,
                req.tp_trigger_price_fp.map(|v| v.to_string()),
                req.tp_min_output_atomic.map(|v| v as i64),
                req.sl_trigger_price_fp.map(|v| v.to_string()),
                req.sl_execution_floor_atomic.map(|v| v as i64),
                req.slippage_bps as i32,
                now,
                expiry,
                serde_json::to_string(&initial_status)?,
                serde_json::to_string(&req.execution_provider)?,
            ],
        )?;

        // If Mode 2 consent record was provided, insert it
        if let Some(consent) = &req.consent {
            tx.execute(
                r#"
                INSERT INTO server_consents (
                    order_id, user_pubkey, dedicated_wallet_pubkey, max_input_spend_atomic,
                    min_output_atomic, allowed_pool, allowed_program, allowed_provider, side, expiry_timestamp,
                    consent_token, revoked, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                "#,
                params![
                    next_id,
                    &req.user_pubkey,
                    &consent.dedicated_wallet_pubkey,
                    consent.max_input_spend_atomic as i64,
                    consent.min_output_atomic as i64,
                    &consent.allowed_pool,
                    &consent.allowed_program,
                    serde_json::to_string(&consent.allowed_provider)?,
                    serde_json::to_string(&consent.side)?,
                    consent.expiry_timestamp,
                    &consent.consent_token,
                    if consent.revoked { 1 } else { 0 },
                    now,
                ],
            )?;
        }

        tx.commit()?;

        let mut order = LimitOrder {
            order_id: next_id,
            user_pubkey: req.user_pubkey,
            authorized_signer_pubkey: req.authorized_signer_pubkey,
            execution_mode: req.execution_mode,
            execution_provider: req.execution_provider,
            order_type: req.order_type,
            pool_address: req.pool_address,
            base_mint: req.base_mint,
            quote_mint: req.quote_mint,
            input_amount_atomic: req.input_amount_atomic,
            target_price_fp: req.target_price_fp,
            minimum_output_atomic: req.minimum_output_atomic,
            tp_trigger_price_fp: req.tp_trigger_price_fp,
            tp_min_output_atomic: req.tp_min_output_atomic,
            sl_trigger_price_fp: req.sl_trigger_price_fp,
            sl_execution_floor_atomic: req.sl_execution_floor_atomic,
            slippage_bps: req.slippage_bps,
            created_at: now,
            expiry_timestamp: expiry,
            status: initial_status,
            last_attempt_at: None,
            retry_count: 0,
            max_retries: 5,
            signature: None,
            failure_reason: None,
            consent_record: req.consent,
            last_valid_block_height: None,
        };
        if let Some(ref mut c) = order.consent_record {
            c.allowed_order_id = next_id;
        }

        Ok(order)
    }

    /// Fetches an order by its unique order_id.
    pub fn get_order_for_user(
        &self,
        order_id: u64,
        user_pubkey: &str,
    ) -> Result<Option<LimitOrder>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT 
                order_id, user_pubkey, authorized_signer_pubkey, execution_mode, order_type,
                pool_address, base_mint, quote_mint, input_amount_atomic, target_price_fp,
                minimum_output_atomic, tp_trigger_price_fp, tp_min_output_atomic,
                sl_trigger_price_fp, sl_execution_floor_atomic, slippage_bps, created_at,
                expiry_timestamp, status, last_attempt_at, retry_count, max_retries,
                signature, failure_reason, last_valid_block_height, execution_provider
            FROM limit_orders 
            WHERE order_id = ?1 AND user_pubkey = ?2
            "#,
        )?;

        let row = stmt
            .query_row(params![order_id, user_pubkey], |r| parse_order_row(r))
            .optional()?;
        let mut order = match row {
            Some(o) => o,
            None => return Ok(None),
        };

        // Attach consent record if present
        order.consent_record = self.get_consent_internal(&conn, order_id, user_pubkey)?;
        Ok(Some(order))
    }

    /// Compatibility lookup for legacy callers. It fails closed if per-user IDs collide.
    pub fn get_order(&self, order_id: u64) -> Result<Option<LimitOrder>, DbError> {
        let owner = {
            let conn = self.conn.lock();
            let mut stmt = conn.prepare(
                "SELECT user_pubkey FROM limit_orders WHERE order_id = ?1 ORDER BY user_pubkey LIMIT 2",
            )?;
            let mut rows = stmt.query(params![order_id])?;
            let first = match rows.next()? {
                Some(row) => row.get::<_, String>(0)?,
                None => return Ok(None),
            };
            if rows.next()?.is_some() {
                return Err(DbError::ConstraintViolation(format!(
                    "Order ID {} is ambiguous without its owner pubkey",
                    order_id
                )));
            }
            first
        };
        self.get_order_for_user(order_id, &owner)
    }

    /// Lists all orders for a given user.
    pub fn list_orders_for_user(&self, user_pubkey: &str) -> Result<Vec<LimitOrder>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT 
                order_id, user_pubkey, authorized_signer_pubkey, execution_mode, order_type,
                pool_address, base_mint, quote_mint, input_amount_atomic, target_price_fp,
                minimum_output_atomic, tp_trigger_price_fp, tp_min_output_atomic,
                sl_trigger_price_fp, sl_execution_floor_atomic, slippage_bps, created_at,
                expiry_timestamp, status, last_attempt_at, retry_count, max_retries,
                signature, failure_reason, last_valid_block_height, execution_provider
            FROM limit_orders 
            WHERE user_pubkey = ?1
            ORDER BY order_id DESC
            "#,
        )?;

        let orders_iter = stmt.query_map(params![user_pubkey], |r| parse_order_row(r))?;
        let mut orders = Vec::new();
        for o in orders_iter {
            let mut order = o?;
            order.consent_record = self.get_consent_internal(&conn, order.order_id, user_pubkey)?;
            orders.push(order);
        }
        Ok(orders)
    }

    /// Lists orders requiring monitoring, including local-signature requests that must expire
    /// even when the user's desktop is offline.
    pub fn list_active_orders(&self) -> Result<Vec<LimitOrder>, DbError> {
        let conn = self.conn.lock();
        let open_status = serde_json::to_string(&LimitOrderStatus::Open)?;
        let retry_status = serde_json::to_string(&LimitOrderStatus::FailedRetryable)?;
        let awaiting_status = serde_json::to_string(&LimitOrderStatus::AwaitingLocalSignature)?;

        let mut stmt = conn.prepare(
            r#"
            SELECT 
                order_id, user_pubkey, authorized_signer_pubkey, execution_mode, order_type,
                pool_address, base_mint, quote_mint, input_amount_atomic, target_price_fp,
                minimum_output_atomic, tp_trigger_price_fp, tp_min_output_atomic,
                sl_trigger_price_fp, sl_execution_floor_atomic, slippage_bps, created_at,
                expiry_timestamp, status, last_attempt_at, retry_count, max_retries,
                signature, failure_reason, last_valid_block_height, execution_provider
            FROM limit_orders 
            WHERE status IN (?1, ?2, ?3)
            ORDER BY order_id ASC
            "#,
        )?;

        let orders_iter = stmt
            .query_map(params![open_status, retry_status, awaiting_status], |r| {
                parse_order_row(r)
            })?;
        let mut orders = Vec::new();
        for o in orders_iter {
            let mut order = o?;
            order.consent_record =
                self.get_consent_internal(&conn, order.order_id, &order.user_pubkey)?;
            orders.push(order);
        }
        Ok(orders)
    }

    /// Cancels an order. Deterministic race resolution: only succeeds if order can be cancelled.
    pub fn cancel_order(&self, order_id: u64, user_pubkey: &str) -> Result<LimitOrder, DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        let mut order = match self.get_order_in_tx(&tx, order_id, user_pubkey)? {
            Some(o) => o,
            None => return Err(DbError::OrderNotFound(order_id)),
        };

        if !order.status.can_cancel() {
            return Err(DbError::InvalidStateTransition {
                order_id,
                current: order.status,
            });
        }

        let cancelled_status = LimitOrderStatus::Cancelled;
        let now = now_secs();

        tx.execute(
            "UPDATE limit_orders SET status = ?1, updated_at = ?2 WHERE order_id = ?3 AND user_pubkey = ?4",
            params![serde_json::to_string(&cancelled_status)?, now, order_id, user_pubkey],
        )?;

        // Clear any pending signature
        tx.execute(
            "DELETE FROM pending_signatures WHERE order_id = ?1 AND user_pubkey = ?2",
            params![order_id, user_pubkey],
        )?;

        tx.commit()?;

        order.status = cancelled_status;
        Ok(order)
    }

    /// Atomically claims an order for execution by a keeper worker using CAS.
    /// Returns `true` if the claim was acquired, `false` if already claimed or not open.
    pub fn claim_order_for_user(
        &self,
        order_id: u64,
        user_pubkey: &str,
        worker_id: &str,
        lease_duration_secs: u64,
    ) -> Result<bool, DbError> {
        let conn = self.conn.lock();
        let now = now_secs();
        let claim_expires_at = now + lease_duration_secs as i64;
        let open_str = serde_json::to_string(&LimitOrderStatus::Open)?;
        let retry_str = serde_json::to_string(&LimitOrderStatus::FailedRetryable)?;
        let trigger_str = serde_json::to_string(&LimitOrderStatus::TriggerDetected)?;

        let rows = conn.execute(
            r#"
            UPDATE limit_orders 
            SET status = ?1,
                claim_worker_id = ?2,
                claim_expires_at = ?3,
                updated_at = ?4
            WHERE order_id = ?5 AND user_pubkey = ?6
              AND (
                  status IN (?7, ?8)
                  OR (status = ?9 AND claim_expires_at IS NOT NULL AND claim_expires_at <= ?4)
              )
            "#,
            params![
                trigger_str,
                worker_id,
                claim_expires_at,
                now,
                order_id,
                user_pubkey,
                open_str,
                retry_str,
                trigger_str,
            ],
        )?;

        Ok(rows > 0)
    }

    /// Legacy claim API that refuses to act on an order ID shared by multiple users.
    pub fn claim_order_for_execution(
        &self,
        order_id: u64,
        worker_id: &str,
        lease_duration_secs: u64,
    ) -> Result<bool, DbError> {
        let order = self
            .get_order(order_id)?
            .ok_or(DbError::OrderNotFound(order_id))?;
        self.claim_order_for_user(order_id, &order.user_pubkey, worker_id, lease_duration_secs)
    }

    /// Releases an expired or abandoned worker claim back to Open state.
    pub fn release_order_claim_for_user(
        &self,
        order_id: u64,
        user_pubkey: &str,
    ) -> Result<(), DbError> {
        let conn = self.conn.lock();
        let now = now_secs();
        let open_str = serde_json::to_string(&LimitOrderStatus::Open)?;
        let trigger_str = serde_json::to_string(&LimitOrderStatus::TriggerDetected)?;

        conn.execute(
            "UPDATE limit_orders SET status = ?1, claim_worker_id = NULL, claim_expires_at = NULL, updated_at = ?2 WHERE order_id = ?3 AND user_pubkey = ?4 AND status = ?5",
            params![open_str, now, order_id, user_pubkey, trigger_str],
        )?;
        Ok(())
    }

    /// Recovers expired claims on startup or periodic keeper sweep.
    pub fn recover_expired_leases(&self) -> Result<usize, DbError> {
        let conn = self.conn.lock();
        let now = now_secs();
        let open_str = serde_json::to_string(&LimitOrderStatus::Open)?;
        let trigger_str = serde_json::to_string(&LimitOrderStatus::TriggerDetected)?;

        let recovered = conn.execute(
            "UPDATE limit_orders SET status = ?1, claim_worker_id = NULL, claim_expires_at = NULL, updated_at = ?2 
             WHERE status = ?3 AND claim_expires_at IS NOT NULL AND claim_expires_at <= ?2",
            params![open_str, now, trigger_str],
        )?;
        Ok(recovered)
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
    ) -> Result<LimitOrder, DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        let mut order = match self.get_order_in_tx(&tx, order_id, user_pubkey)? {
            Some(o) => o,
            None => return Err(DbError::OrderNotFound(order_id)),
        };

        if !allowed_precursors.contains(&order.status) {
            return Err(DbError::InvalidStateTransition {
                order_id,
                current: order.status,
            });
        }

        let now = now_secs();
        let mut retry_count = order.retry_count;
        if matches!(
            new_status,
            LimitOrderStatus::FailedRetryable | LimitOrderStatus::FailedPermanent
        ) {
            retry_count += 1;
        }

        let lvb_i64 = last_valid_block_height.map(|v| v as i64);

        tx.execute(
            r#"
            UPDATE limit_orders 
            SET status = ?1,
                signature = COALESCE(?2, signature),
                failure_reason = ?3,
                retry_count = ?4,
                last_attempt_at = ?5,
                last_valid_block_height = COALESCE(?6, last_valid_block_height),
                claim_worker_id = NULL,
                claim_expires_at = NULL,
                updated_at = ?5
            WHERE order_id = ?7 AND user_pubkey = ?8
            "#,
            params![
                serde_json::to_string(&new_status)?,
                signature.as_deref(),
                failure_reason.as_deref(),
                retry_count as i32,
                now,
                lvb_i64,
                order_id,
                user_pubkey,
            ],
        )?;

        // If order filled or cancelled or expired, remove any pending signature
        if new_status.is_terminal() {
            tx.execute(
                "DELETE FROM pending_signatures WHERE order_id = ?1 AND user_pubkey = ?2",
                params![order_id, user_pubkey],
            )?;
        }

        tx.commit()?;

        order.status = new_status;
        if signature.is_some() {
            order.signature = signature;
        }
        if last_valid_block_height.is_some() {
            order.last_valid_block_height = last_valid_block_height;
        }
        order.failure_reason = failure_reason;
        order.retry_count = retry_count;
        order.last_attempt_at = Some(now);

        Ok(order)
    }

    /// Legacy transition API. Ambiguous IDs are rejected instead of mutating multiple users.
    pub fn transition_status_with_validity(
        &self,
        order_id: u64,
        allowed_precursors: &[LimitOrderStatus],
        new_status: LimitOrderStatus,
        signature: Option<String>,
        failure_reason: Option<String>,
        last_valid_block_height: Option<u64>,
    ) -> Result<LimitOrder, DbError> {
        let order = self
            .get_order(order_id)?
            .ok_or(DbError::OrderNotFound(order_id))?;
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
    ) -> Result<LimitOrder, DbError> {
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
    ) -> Result<LimitOrder, DbError> {
        self.transition_status_with_validity(
            order_id,
            allowed_precursors,
            new_status,
            signature,
            failure_reason,
            None,
        )
    }

    /// Stores a pending Mode 1 signature request.
    pub fn set_pending_signature(
        &self,
        order_id: u64,
        user_pubkey: &str,
        sig_request: &OrderSignatureRequest,
    ) -> Result<(), DbError> {
        let conn = self.conn.lock();
        let json = serde_json::to_string(sig_request)?;
        let now = now_secs();
        conn.execute(
            "INSERT INTO pending_signatures (order_id, user_pubkey, sig_request_json, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_pubkey, order_id) DO UPDATE SET sig_request_json = ?3, created_at = ?4",
            params![order_id, user_pubkey, json, now],
        )?;
        Ok(())
    }

    /// Clears a pending Mode 1 signature request.
    pub fn clear_pending_signature(&self, order_id: u64, user_pubkey: &str) -> Result<(), DbError> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM pending_signatures WHERE order_id = ?1 AND user_pubkey = ?2",
            params![order_id, user_pubkey],
        )?;
        Ok(())
    }

    /// Lists pending signature requests for a user.
    pub fn list_pending_signatures_for_user(
        &self,
        user_pubkey: &str,
    ) -> Result<Vec<OrderSignatureRequest>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT sig_request_json FROM pending_signatures WHERE user_pubkey = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![user_pubkey], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let json_str = r?;
            if let Ok(req) = serde_json::from_str::<OrderSignatureRequest>(&json_str) {
                out.push(req);
            }
        }
        Ok(out)
    }

    /// Appends an entry to the Mode 2 audit log.
    pub fn record_audit_entry(&self, entry: &LimitOrderAuditEntry) -> Result<(), DbError> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO audit_log (timestamp_ms, wallet_pubkey, order_id, candidate_id, action, reason) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                entry.timestamp_ms as i64,
                &entry.wallet_pubkey,
                entry.order_id,
                entry.candidate_id.as_deref(),
                serde_json::to_string(&entry.action)?,
                &entry.reason,
            ],
        )?;
        Ok(())
    }

    /// Retrieves audit log entries for a wallet.
    pub fn get_audit_log_for_wallet(
        &self,
        wallet_pubkey: &str,
    ) -> Result<Vec<LimitOrderAuditEntry>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT timestamp_ms, wallet_pubkey, order_id, candidate_id, action, reason FROM audit_log WHERE wallet_pubkey = ?1 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![wallet_pubkey], |r| {
            let ts: i64 = r.get(0)?;
            let wpk: String = r.get(1)?;
            let oid: u64 = r.get(2)?;
            let cid: Option<String> = r.get(3)?;
            let act_str: String = r.get(4)?;
            let rsn: String = r.get(5)?;
            let act: LimitOrderAuditAction =
                serde_json::from_str(&act_str).unwrap_or(LimitOrderAuditAction::SignatureRejected);

            Ok(LimitOrderAuditEntry {
                timestamp_ms: ts as u128,
                wallet_pubkey: wpk,
                order_id: oid,
                candidate_id: cid,
                action: act,
                reason: rsn,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Stores an encrypted dedicated sub-wallet keypair record.
    pub fn save_dedicated_wallet(
        &self,
        wallet_pubkey: &str,
        owner_pubkey: &str,
        encrypted_key_material: &[u8],
        encrypted_dek: &[u8],
        nonce: &[u8],
        key_version: u32,
    ) -> Result<(), DbError> {
        let conn = self.conn.lock();
        let now = now_secs();
        conn.execute(
            r#"
            INSERT INTO dedicated_wallets (
                wallet_pubkey, owner_pubkey, encrypted_key_material, encrypted_dek, nonce, key_version, revoked, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)
            ON CONFLICT(wallet_pubkey) DO UPDATE SET
                encrypted_key_material = ?3,
                encrypted_dek = ?4,
                nonce = ?5,
                key_version = ?6
            "#,
            params![
                wallet_pubkey,
                owner_pubkey,
                encrypted_key_material,
                encrypted_dek,
                nonce,
                key_version,
                now,
            ],
        )?;
        Ok(())
    }

    /// Retrieves dedicated sub-wallet records for an owner.
    pub fn get_dedicated_wallets_for_owner(
        &self,
        owner_pubkey: &str,
    ) -> Result<Vec<DedicatedWalletRecord>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT wallet_pubkey, owner_pubkey, encrypted_key_material, encrypted_dek, nonce, key_version, revoked, created_at FROM dedicated_wallets WHERE owner_pubkey = ?1",
        )?;
        let rows = stmt.query_map(params![owner_pubkey], |r| {
            Ok(DedicatedWalletRecord {
                wallet_pubkey: r.get(0)?,
                owner_pubkey: r.get(1)?,
                encrypted_key_material: r.get(2)?,
                encrypted_dek: r.get(3)?,
                nonce: r.get(4)?,
                key_version: r.get(5)?,
                revoked: r.get::<_, i32>(6)? != 0,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Retrieves a single dedicated sub-wallet record by its wallet address.
    pub fn get_dedicated_wallet(
        &self,
        wallet_pubkey: &str,
    ) -> Result<Option<DedicatedWalletRecord>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT wallet_pubkey, owner_pubkey, encrypted_key_material, encrypted_dek, nonce, key_version, revoked, created_at FROM dedicated_wallets WHERE wallet_pubkey = ?1",
        )?;
        let mut rows = stmt.query_map(params![wallet_pubkey], |r| {
            Ok(DedicatedWalletRecord {
                wallet_pubkey: r.get(0)?,
                owner_pubkey: r.get(1)?,
                encrypted_key_material: r.get(2)?,
                encrypted_dek: r.get(3)?,
                nonce: r.get(4)?,
                key_version: r.get(5)?,
                revoked: r.get::<_, i32>(6)? != 0,
                created_at: r.get(7)?,
            })
        })?;
        if let Some(row) = rows.next() {
            Ok(Some(row?))
        } else {
            Ok(None)
        }
    }

    /// Lists all orders in Unknown state for startup reconciliation.
    pub fn list_unknown_orders(&self) -> Result<Vec<LimitOrder>, DbError> {
        let conn = self.conn.lock();
        let unknown_str = serde_json::to_string(&LimitOrderStatus::Unknown)?;
        let mut stmt = conn.prepare(
            r#"
            SELECT 
                order_id, user_pubkey, authorized_signer_pubkey, execution_mode, order_type,
                pool_address, base_mint, quote_mint, input_amount_atomic, target_price_fp,
                minimum_output_atomic, tp_trigger_price_fp, tp_min_output_atomic,
                sl_trigger_price_fp, sl_execution_floor_atomic, slippage_bps, created_at,
                expiry_timestamp, status, last_attempt_at, retry_count, max_retries,
                signature, failure_reason, last_valid_block_height, execution_provider
            FROM limit_orders 
            WHERE status = ?1
            ORDER BY created_at ASC
            "#,
        )?;
        let rows = stmt.query_map(params![unknown_str], |r| parse_order_row(r))?;
        let mut out = Vec::new();
        for r in rows {
            let mut order = r?;
            order.consent_record =
                self.get_consent_internal(&conn, order.order_id, &order.user_pubkey)?;
            out.push(order);
        }
        Ok(out)
    }

    /// Revokes a dedicated sub-wallet.
    pub fn revoke_dedicated_wallet(&self, wallet_pubkey: &str) -> Result<bool, DbError> {
        let conn = self.conn.lock();
        let rows = conn.execute(
            "UPDATE dedicated_wallets SET revoked = 1 WHERE wallet_pubkey = ?1",
            params![wallet_pubkey],
        )?;
        Ok(rows > 0)
    }

    /// Revokes a dedicated wallet and its associated order consents only for its verified owner.
    pub fn revoke_dedicated_wallet_for_owner(
        &self,
        wallet_pubkey: &str,
        owner_pubkey: &str,
    ) -> Result<bool, DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE dedicated_wallets SET revoked = 1 WHERE wallet_pubkey = ?1 AND owner_pubkey = ?2",
            params![wallet_pubkey, owner_pubkey],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE server_consents SET revoked = 1 WHERE dedicated_wallet_pubkey = ?1 AND user_pubkey = ?2",
            params![wallet_pubkey, owner_pubkey],
        )?;
        tx.commit()?;
        Ok(true)
    }

    // Helper functions
    fn get_consent_internal(
        &self,
        conn: &Connection,
        order_id: u64,
        user_pubkey: &str,
    ) -> Result<Option<ServerAuthorizedConsent>, DbError> {
        let mut stmt = conn.prepare(
            r#"
            SELECT 
                user_pubkey, dedicated_wallet_pubkey, max_input_spend_atomic,
                min_output_atomic, allowed_pool, allowed_program, side, expiry_timestamp,
                consent_token, revoked, created_at, allowed_provider
            FROM server_consents 
            WHERE order_id = ?1 AND user_pubkey = ?2
            "#,
        )?;

        let consent = stmt
            .query_row(params![order_id, user_pubkey], |r| {
                let side_str: String = r.get(6)?;
                let side: TradeSide = serde_json::from_str(&side_str).unwrap_or(TradeSide::Buy);
                let revoked_int: i32 = r.get(9)?;
                let provider_str: String = r.get(11)?;
                let allowed_provider: ExecutionProvider = serde_json::from_str(&provider_str)
                    .map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            11,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;

                Ok(ServerAuthorizedConsent {
                    user_pubkey: r.get(0)?,
                    dedicated_wallet_pubkey: r.get(1)?,
                    allowed_order_id: order_id,
                    max_input_spend_atomic: r.get::<_, i64>(2)? as u64,
                    min_output_atomic: r.get::<_, i64>(3)? as u64,
                    allowed_pool: r.get(4)?,
                    allowed_program: r.get(5)?,
                    allowed_provider,
                    side,
                    expiry_timestamp: r.get(7)?,
                    consent_token: r.get(8)?,
                    revoked: revoked_int != 0,
                    created_at: r.get(10)?,
                })
            })
            .optional()?;

        Ok(consent)
    }

    fn get_order_in_tx(
        &self,
        tx: &Transaction,
        order_id: u64,
        user_pubkey: &str,
    ) -> Result<Option<LimitOrder>, DbError> {
        let mut stmt = tx.prepare(
            r#"
            SELECT 
                order_id, user_pubkey, authorized_signer_pubkey, execution_mode, order_type,
                pool_address, base_mint, quote_mint, input_amount_atomic, target_price_fp,
                minimum_output_atomic, tp_trigger_price_fp, tp_min_output_atomic,
                sl_trigger_price_fp, sl_execution_floor_atomic, slippage_bps, created_at,
                expiry_timestamp, status, last_attempt_at, retry_count, max_retries,
                signature, failure_reason, last_valid_block_height, execution_provider
            FROM limit_orders 
            WHERE order_id = ?1 AND user_pubkey = ?2
            "#,
        )?;

        let row = stmt
            .query_row(params![order_id, user_pubkey], |r| parse_order_row(r))
            .optional()?;
        Ok(row)
    }
}

fn parse_order_row(r: &rusqlite::Row) -> Result<LimitOrder, rusqlite::Error> {
    let mode_str: String = r.get(3)?;
    let type_str: String = r.get(4)?;
    let status_str: String = r.get(18)?;
    let provider_str: String = r.get(25)?;

    let execution_mode: LimitOrderMode = serde_json::from_str(&mode_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let execution_provider: ExecutionProvider =
        serde_json::from_str(&provider_str).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(25, rusqlite::types::Type::Text, Box::new(e))
        })?;
    let order_type: LimitOrderType = serde_json::from_str(&type_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let status: LimitOrderStatus = serde_json::from_str(&status_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(18, rusqlite::types::Type::Text, Box::new(e))
    })?;

    let target_price_str: Option<String> = r.get(9)?;
    let target_price_fp = target_price_str.and_then(|s| s.parse::<u128>().ok());

    let tp_price_str: Option<String> = r.get(11)?;
    let tp_trigger_price_fp = tp_price_str.and_then(|s| s.parse::<u128>().ok());

    let sl_price_str: Option<String> = r.get(13)?;
    let sl_trigger_price_fp = sl_price_str.and_then(|s| s.parse::<u128>().ok());

    Ok(LimitOrder {
        order_id: r.get(0)?,
        user_pubkey: r.get(1)?,
        authorized_signer_pubkey: r.get(2)?,
        execution_mode,
        execution_provider,
        order_type,
        pool_address: r.get(5)?,
        base_mint: r.get(6)?,
        quote_mint: r.get(7)?,
        input_amount_atomic: r.get::<_, i64>(8)? as u64,
        target_price_fp,
        minimum_output_atomic: r.get::<_, i64>(10)? as u64,
        tp_trigger_price_fp,
        tp_min_output_atomic: r.get::<_, Option<i64>>(12)?.map(|v| v as u64),
        sl_trigger_price_fp,
        sl_execution_floor_atomic: r.get::<_, Option<i64>>(14)?.map(|v| v as u64),
        slippage_bps: r.get::<_, i32>(15)? as u16,
        created_at: r.get(16)?,
        expiry_timestamp: r.get(17)?,
        status,
        last_attempt_at: r.get(19)?,
        retry_count: r.get::<_, i32>(20)? as u32,
        max_retries: r.get::<_, i32>(21)? as u32,
        signature: r.get(22)?,
        failure_reason: r.get(23)?,
        consent_record: None,
        last_valid_block_height: r.get::<_, Option<i64>>(24)?.map(|v| v as u64),
    })
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
