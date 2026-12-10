use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use shared_types::limit_order::{
    LimitOrder, LimitOrderStatus,
};
use solana_sdk::pubkey::Pubkey;
use std::time::Instant;
use tracing::{info, warn};

use protocol_pumpswap::pool::PumpSwapPoolState;

use crate::routes::swap::fetch_pumpswap_pool_and_vaults;
use crate::solana_rpc::{
    fetch_blockhash_and_slot, get_current_block_height as rpc_get_current_block_height,
    get_signature_status,
};


use super::{CachedPoolState, LimitOrderKeeper, now_secs};


impl LimitOrderKeeper {
    pub async fn run_startup_recovery(&self) -> Result<usize, String> {
        // 1. Recover expired worker leases back to Open
        let recovered_leases = self
            .order_book
            .db()
            .recover_expired_leases()
            .map_err(|e| format!("Database error recovering expired leases: {}", e))?;

        if recovered_leases > 0 {
            info!(
                "Recovered {} expired order leases on keeper startup",
                recovered_leases
            );
        }

        // 2. Query orders with Unknown submission status to reconcile signatures on-chain
        let reconciled_count = self.reconcile_unknown_orders("startup").await?;
        Ok(recovered_leases + reconciled_count)
    }

    /// Queries orders in `Unknown` status and reconciles their on-chain signature status.
    pub async fn reconcile_unknown_orders(&self, phase: &str) -> Result<usize, String> {
        let unknown_orders = self
            .order_book
            .db()
            .list_unknown_orders()
            .map_err(|e| format!("Database error listing unknown orders: {}", e))?;

        if unknown_orders.is_empty() {
            return Ok(0);
        }

        let mut reconciled_count = 0;
        for order in unknown_orders {
            match self.reconcile_order_signature(&order).await {
                Ok(new_status) => {
                    info!(
                        "Reconciled order #{} from Unknown to {:?} during {}",
                        order.order_id, new_status, phase
                    );
                    reconciled_count += 1;
                }
                Err(e) => {
                    warn!(
                        "Could not reconcile order #{} during {}: {}",
                        order.order_id, phase, e
                    );
                }
            }
        }

        if reconciled_count > 0 {
            self.health.write().reconciled_orders += reconciled_count as u64;
        }
        Ok(reconciled_count)
    }

    /// Reconciles an ambiguous transaction submission by verifying on-chain signature status.
    pub async fn reconcile_order_signature(
        &self,
        order: &LimitOrder,
    ) -> Result<LimitOrderStatus, String> {
        let sig = match &order.signature {
            Some(s) => s,
            None => return Ok(order.status),
        };

        let status = get_signature_status(&self.http_client, &self.config.rpc_url, sig).await?;

        if !status.is_null() {
            if let Some(err) = status.get("err") {
                if !err.is_null() {
                    let _ = self.order_book.transition_status_for_user(
                        order.order_id,
                        &order.user_pubkey,
                        &[LimitOrderStatus::Unknown, LimitOrderStatus::Submitted],
                        LimitOrderStatus::FailedRetryable,
                        Some(sig.clone()),
                        Some(format!("Transaction confirmed failed on-chain: {:?}", err)),
                    );
                    return Ok(LimitOrderStatus::FailedRetryable);
                }
            }
            if let Some(conf) = status.get("confirmationStatus").and_then(|s| s.as_str()) {
                if conf == "confirmed" || conf == "finalized" {
                    let _ = self.order_book.transition_status_for_user(
                        order.order_id,
                        &order.user_pubkey,
                        &[LimitOrderStatus::Unknown, LimitOrderStatus::Submitted],
                        LimitOrderStatus::Confirmed,
                        Some(sig.clone()),
                        None,
                    );
                    return Ok(LimitOrderStatus::Confirmed);
                }
            }
            // Non-null, non-final status (e.g. "processed" or missing confirmationStatus):
            // the transaction is already seen on-chain and may still confirm even if
            // the blockhash has since expired. Keep in Unknown and reconcile again.
            tracing::debug!(
                "Order {} transaction {} has non-final on-chain status; keeping in Unknown",
                order.order_id,
                sig
            );
            return Ok(LimitOrderStatus::Unknown);
        }

        // Status was null (transaction not found on cluster yet).
        // CRITICAL CONCURRENCY & SAFETY REQUIREMENT:
        // An order must NEVER be marked Expired while its submitted transaction is still valid!
        // If an order expires while its transaction's blockhash is still valid on-chain,
        // the order would become terminal even though that transaction could still land on-chain.
        // Therefore, we MUST authoritatively verify blockhash expiry BEFORE marking the order Expired
        // or FailedRetryable, and fail closed if validity data or RPC state is unavailable.
        let now = now_secs();

        let last_valid = match order.last_valid_block_height {
            Some(v) => v,
            None => {
                tracing::warn!(
                    "Order {} has no persisted last_valid_block_height; failing closed in Unknown rather than guessing from elapsed time",
                    order.order_id
                );
                return Ok(LimitOrderStatus::Unknown);
            }
        };

        let current_height = self.get_current_block_height().await.map_err(|e| {
            tracing::warn!(
                "Could not verify cluster block height for order {}: {}. Remaining in Unknown to prevent unsafe early expiration.",
                order.order_id, e
            );
            e
        })?;

        if current_height <= last_valid {
            tracing::debug!(
                "Order {} transaction {} is still valid on-chain (cluster height {} <= last_valid {}); leaving in Unknown to prevent premature expiry",
                order.order_id,
                sig,
                current_height,
                last_valid
            );
            return Ok(LimitOrderStatus::Unknown);
        }

        // Authoritative confirmation: cluster block height has passed last_valid_block_height
        // and getSignatureStatuses confirmed the signature has not landed.
        if now >= order.expiry_timestamp {
            let _ = self.order_book.transition_status_for_user(
                order.order_id,
                &order.user_pubkey,
                &[LimitOrderStatus::Unknown, LimitOrderStatus::Submitted],
                LimitOrderStatus::Expired,
                Some(sig.clone()),
                Some(format!(
                    "Order expired (now {} >= expiry {}) and transaction blockhash authoritatively dead (cluster height {} > last_valid {})",
                    now, order.expiry_timestamp, current_height, last_valid
                )),
            );
            Ok(LimitOrderStatus::Expired)
        } else {
            let _ = self.order_book.transition_status_for_user(
                order.order_id,
                &order.user_pubkey,
                &[LimitOrderStatus::Unknown, LimitOrderStatus::Submitted],
                LimitOrderStatus::FailedRetryable,
                Some(sig.clone()),
                Some(format!(
                    "Transaction blockhash authoritatively expired (cluster height {} > last_valid {}). Safely reset for retry.",
                    current_height, last_valid
                )),
            );
            Ok(LimitOrderStatus::FailedRetryable)
        }
    }

    /// Authoritative cluster block height query from RPC.
    pub async fn get_current_block_height(&self) -> Result<u64, String> {
        rpc_get_current_block_height(&self.http_client, &self.config.rpc_url).await
    }

    /// Single execution sweep of the keeper loop.

    pub(super) async fn get_or_fetch_pool_state(&self, pool_address: &str) -> Result<CachedPoolState, String> {
        let now = Instant::now();
        if let Some(cached) = self.pool_cache.read().get(pool_address) {
            if now.duration_since(cached.fetched_at) < self.config.pool_cache_ttl {
                return Ok(cached.clone());
            }
        }

        let state = self.fetch_pool_from_rpc(pool_address).await?;
        self.pool_cache
            .write()
            .insert(pool_address.to_string(), state.clone());
        Ok(state)
    }

    /// Authoritative RPC query for PumpSwap pool and vault accounts.
    /// Never returns fabricated reserves. Fails closed if pool or vaults are missing or invalid.
    pub(super) async fn fetch_pool_from_rpc(&self, pool_address: &str) -> Result<CachedPoolState, String> {
        let pool_pk = pool_address
            .parse::<Pubkey>()
            .map_err(|e| format!("Invalid pool address pubkey: {}", e))?;

        // 1. Fetch pool account info via getAccountInfo
        let pool_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getAccountInfo",
            "params": [
                pool_address,
                { "encoding": "base64", "commitment": "confirmed" }
            ]
        });

        let res = self
            .http_client
            .post(&self.config.rpc_url)
            .json(&pool_req)
            .send()
            .await
            .map_err(|e| format!("RPC transport error for pool {}: {}", pool_address, e))?;

        let json: Value = res
            .json()
            .await
            .map_err(|e| format!("RPC JSON parse error for pool {}: {}", pool_address, e))?;

        let val_opt = json.get("result").and_then(|r| r.get("value"));
        if val_opt.is_none() || val_opt.unwrap().is_null() {
            return Err(format!(
                "Canonical PumpSwap pool ({}) does not exist on-chain.",
                pool_address
            ));
        }

        let val = val_opt.unwrap();
        let owner = val["owner"].as_str().unwrap_or_default();
        if owner != protocol_pumpswap::addresses::PUMP_AMM_PROGRAM.to_string() {
            return Err(format!(
                "PumpSwap pool ({}) has unexpected owner: expected {}, got {}",
                pool_address,
                protocol_pumpswap::addresses::PUMP_AMM_PROGRAM,
                owner
            ));
        }

        let data_b64 = val["data"][0]
            .as_str()
            .ok_or_else(|| "Missing base64 data for pool account".to_string())?;

        let pool_bytes = STANDARD
            .decode(data_b64)
            .map_err(|e| format!("Base64 decode error for pool: {}", e))?;

        let pool_state = PumpSwapPoolState::try_from_slice(pool_pk, &pool_bytes)
            .map_err(|e| format!("Failed to decode PumpSwap pool state: {:?}", e))?;

        // 2. Fetch current slot and authoritative vault balances via fetch_pumpswap_pool_and_vaults
        let (_, current_slot, _) = fetch_blockhash_and_slot(&self.config.rpc_url).await?;

        let (_, base_reserve, quote_reserve, _base_prog, _quote_prog, fee_bps, sync_slot) =
            fetch_pumpswap_pool_and_vaults(
                &self.config.rpc_url,
                &pool_state.base_mint,
                &pool_state.quote_mint,
                Some(&pool_pk),
                current_slot,
            )
            .await?;

        Ok(CachedPoolState {
            pool_address: pool_address.to_string(),
            base_reserve,
            vault_quote: quote_reserve,
            virtual_quote: pool_state.virtual_quote_reserves,
            amm_fee_bps: fee_bps as u16,
            last_slot: sync_slot,
            fetched_at: Instant::now(),
        })
    }

    /// Broadcasts a signed transaction to the cluster via RPC sendTransaction.
    pub(super) async fn broadcast_transaction(&self, tx_b64: &str) -> Result<String, String> {
        crate::solana_rpc::send_signed_transaction(&self.http_client, &self.config.rpc_url, tx_b64)
            .await
            .map_err(|(_, msg, _)| msg)
    }

    /// Fetches SPL or Token-2022 mint decimals from RPC (with in-memory caching).
    pub(super) async fn fetch_mint_decimals(&self, mint_str: &str) -> Result<u8, String> {
        if mint_str == "So11111111111111111111111111111111111111112" {
            return Ok(9);
        }
        if let Some(&dec) = self.mint_decimals_cache.read().get(mint_str) {
            return Ok(dec);
        }

        let mint = mint_str
            .parse::<Pubkey>()
            .map_err(|e| format!("Invalid mint pubkey {}: {}", mint_str, e))?;
        let decimals =
            crate::solana_rpc::get_mint_decimals(&self.http_client, &self.config.rpc_url, &mint)
                .await?;
        self.mint_decimals_cache
            .write()
            .insert(mint_str.to_string(), decimals);
        Ok(decimals)
    }

}

