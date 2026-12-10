//! Shared types and data structures for Limit Orders and Execution Modes.
//!
//! Supports two distinct execution models:
//! 1. Mode 1: Local Signing — Desktop app signs locally with user key, requiring app online and unlocked.
//! 2. Mode 2: Server-Authorized Signing — Isolated server-side signer with dedicated limited-balance trading wallet.

use crate::intent::TradeSide;
use crate::swap::PreparedSwapCandidate;
use serde::{Deserialize, Serialize};

/// Authorized execution provider / route policy for a limit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ExecutionProvider {
    /// Automatic best-execution routing across Jupiter, direct PumpSwap, and direct LaunchLab.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// Canonical PumpSwap AMM pool bound to `pool_address`.
    #[serde(rename = "pumpswap")]
    PumpSwap,
    /// Jupiter Swap V2 / V6 aggregator route bound to mint pair, side, amounts, and provider policy.
    #[serde(rename = "jupiter")]
    Jupiter,
    /// Raydium LaunchLab bonding curve bound to `["pool", base_mint, quote_mint]`.
    #[serde(rename = "launchlab")]
    LaunchLab,
}

impl ExecutionProvider {
    /// Returns the canonical on-chain program ID (or `"auto"` policy token) authorized for this execution provider.
    pub const fn expected_program_id(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PumpSwap => "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA",
            Self::Jupiter => "JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4",
            Self::LaunchLab => "LanMV9sAd7wArD4vJFi2qDdfnVhFxYSUg6eADduJ3uj",
        }
    }

    /// Returns true if this policy permits executing on `actual` concrete provider.
    pub const fn permits_provider(&self, actual: Self) -> bool {
        match (self, actual) {
            (Self::Auto, Self::PumpSwap | Self::Jupiter | Self::LaunchLab) => true,
            (Self::PumpSwap, Self::PumpSwap) => true,
            (Self::Jupiter, Self::Jupiter) => true,
            (Self::LaunchLab, Self::LaunchLab) => true,
            _ => false,
        }
    }

    /// Resolves the concrete provider from a candidate's `selected_route_source`.
    pub fn from_route_source(route_source: &str) -> Option<Self> {
        let lower = route_source.to_lowercase();
        if matches!(
            lower.as_str(),
            "pumpswap" | "pumpswap_canonical" | "pumpswap_amm"
        ) {
            Some(Self::PumpSwap)
        } else if lower.starts_with("jupiter") {
            Some(Self::Jupiter)
        } else if matches!(lower.as_str(), "launchlab" | "raydium_launchlab") {
            Some(Self::LaunchLab)
        } else {
            None
        }
    }
}

/// Execution mode for a limit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitOrderMode {
    /// Mode 1: Local Signing.
    /// User private key remains on client device. Desktop app must remain online and unlocked.
    LocalSigning,
    /// Mode 2: Server-Authorized Signing.
    /// Unattended execution via an isolated server signer managing a dedicated, limited-balance sub-wallet.
    ServerAuthorized,
}

impl std::fmt::Display for LimitOrderMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalSigning => write!(f, "Local Signing (Desktop Required)"),
            Self::ServerAuthorized => write!(f, "Server-Authorized (Dedicated Wallet)"),
        }
    }
}

/// Type of limit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitOrderType {
    /// Limit Buy: buys tokens when price drops to or below target price.
    LimitBuy,
    /// Limit Sell: sells tokens when price rises to or above target price.
    LimitSell,
    /// Take Profit: position exit when price rises to or above profit target.
    TakeProfit,
    /// Stop Loss: position exit when price falls to or below stop price, bounded by execution floor.
    StopLoss,
    /// Linked OCO: One-Cancels-the-Other Take-Profit and Stop-Loss pair.
    OcoExit,
}

/// The active leg that caused a Take Profit, Stop Loss, or OCO candidate to be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderTriggerLeg {
    TakeProfit,
    StopLoss,
}

impl LimitOrderType {
    /// Derives the trade side from the order type.
    pub fn trade_side(&self) -> TradeSide {
        match self {
            Self::LimitBuy => TradeSide::Buy,
            Self::LimitSell | Self::TakeProfit | Self::StopLoss | Self::OcoExit => TradeSide::Sell,
        }
    }
}

/// Lifecycle status for a limit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitOrderStatus {
    /// Order is active and waiting for market trigger conditions.
    Open,
    /// Trigger condition detected on pool; fresh quote being evaluated.
    TriggerDetected,
    /// Mode 1 only: Candidate transaction ready, awaiting local signing by desktop app.
    AwaitingLocalSignature,
    /// Transaction has been signed and broadcast to the Solana cluster.
    Submitted,
    /// Transaction has been confirmed on-chain. Order filled.
    Confirmed,
    /// Execution failed (e.g. slippage breach, blockhash expiry, temporary RPC error).
    /// Order remains open for future retries.
    FailedRetryable,
    /// Execution permanently failed after exhausting `max_retries`.
    FailedPermanent,
    /// Order was explicitly cancelled by the user.
    Cancelled,
    /// Order reached its expiry timestamp before executing.
    Expired,
    /// Submission outcome is ambiguous (network drop, unconfirmed signature preserved).
    Unknown,
}

impl LimitOrderStatus {
    /// Returns true if the order is in a final, immutable state.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Confirmed | Self::Cancelled | Self::Expired | Self::FailedPermanent
        )
    }

    /// Returns true if the order can be cancelled by the user.
    pub fn can_cancel(&self) -> bool {
        matches!(
            self,
            Self::Open
                | Self::TriggerDetected
                | Self::AwaitingLocalSignature
                | Self::FailedRetryable
        )
    }

    /// Returns true if the order is eligible for trigger monitoring.
    pub fn is_active_for_monitoring(&self) -> bool {
        matches!(self, Self::Open | Self::FailedRetryable)
    }
}

/// Explicit user consent record authorizing Mode 2 server-side signing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerAuthorizedConsent {
    /// Primary user identity granting consent.
    pub user_pubkey: String,
    /// The dedicated, limited-balance trading wallet authorized for signing.
    /// NEVER the user's primary wallet.
    pub dedicated_wallet_pubkey: String,
    /// Specific order ID bound to this consent.
    pub allowed_order_id: u64,
    /// Strict cap on input asset spend (lamports for buy, base units for sell).
    pub max_input_spend_atomic: u64,
    /// Guaranteed minimum output tokens or SOL lamports accepted.
    pub min_output_atomic: u64,
    /// Specific pool pubkey authorized for execution.
    pub allowed_pool: String,
    /// Specific program pubkey authorized for execution (e.g. PumpSwap AMM or Jupiter V6).
    pub allowed_program: String,
    /// Authorized execution provider (PumpSwap or Jupiter).
    #[serde(default)]
    pub allowed_provider: ExecutionProvider,
    /// Trade side: Buy or Sell.
    pub side: TradeSide,
    /// Unix timestamp when authorization expires.
    pub expiry_timestamp: i64,
    /// Cryptographic or explicit consent signature/token from the user.
    pub consent_token: String,
    /// Whether this authority has been revoked via emergency stop.
    pub revoked: bool,
    /// Timestamp when consent was recorded.
    pub created_at: i64,
}

/// Complete representation of an active or historical limit order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitOrder {
    /// Monotonically increasing unique order ID for the user.
    pub order_id: u64,
    /// User's primary identity / owner pubkey.
    pub user_pubkey: String,
    /// Dedicated signing wallet pubkey for Mode 2 (None for Mode 1).
    #[serde(default)]
    pub authorized_signer_pubkey: Option<String>,
    /// Selected execution mode: LocalSigning or ServerAuthorized.
    pub execution_mode: LimitOrderMode,
    /// Authorized execution provider / route policy (PumpSwap or Jupiter).
    #[serde(default)]
    pub execution_provider: ExecutionProvider,
    /// Type of limit order: Buy, Sell, TakeProfit, StopLoss, OcoExit.
    pub order_type: LimitOrderType,
    /// PumpSwap pool address.
    pub pool_address: String,
    /// Base token mint address.
    pub base_mint: String,
    /// Quote token mint address (typically WSOL).
    pub quote_mint: String,
    /// Input amount deposited / capped for the order (lamports for buy, token units for sell).
    pub input_amount_atomic: u64,
    /// For Limit Buy/Sell: target price in fixed-point lamports per base atomic unit.
    #[serde(default)]
    pub target_price_fp: Option<u128>,
    /// Strictly enforced minimum output proceeds.
    pub minimum_output_atomic: u64,
    /// For TP or OCO: Take-profit trigger price.
    #[serde(default)]
    pub tp_trigger_price_fp: Option<u128>,
    /// For TP or OCO: Minimum output accepted upon TP fill.
    #[serde(default)]
    pub tp_min_output_atomic: Option<u64>,
    /// For SL or OCO: Stop-loss trigger condition (independent of execution floor).
    #[serde(default)]
    pub sl_trigger_price_fp: Option<u128>,
    /// For SL or OCO: Execution protection floor. Trade reverts if real proceeds fall below this floor.
    #[serde(default)]
    pub sl_execution_floor_atomic: Option<u64>,
    /// Slippage tolerance in basis points.
    pub slippage_bps: u16,
    /// Creation timestamp (Unix seconds).
    pub created_at: i64,
    /// Expiration timestamp (Unix seconds).
    pub expiry_timestamp: i64,
    /// Current lifecycle status.
    pub status: LimitOrderStatus,
    /// Timestamp of most recent execution attempt (Unix seconds).
    #[serde(default)]
    pub last_attempt_at: Option<i64>,
    /// Number of failed execution attempts so far.
    #[serde(default)]
    pub retry_count: u32,
    /// Maximum permitted retries before marking FailedRetryable / pausing.
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    /// On-chain transaction signature if submitted or confirmed.
    #[serde(default)]
    pub signature: Option<String>,
    /// Reason string if last attempt or order failed.
    #[serde(default)]
    pub failure_reason: Option<String>,
    /// Mode 2 consent record if applicable.
    #[serde(default)]
    pub consent_record: Option<ServerAuthorizedConsent>,
    /// Authoritative cluster block height bound past which recent blockhash is expired.
    #[serde(default)]
    pub last_valid_block_height: Option<u64>,
}

fn default_max_retries() -> u32 {
    5
}

impl LimitOrder {
    /// Returns true if this order requires the desktop app to be online and unlocked to execute.
    pub fn requires_desktop_online(&self) -> bool {
        self.execution_mode == LimitOrderMode::LocalSigning
    }

    /// Returns the effective authorized signer pubkey.
    pub fn effective_signer_pubkey(&self) -> &str {
        match self.execution_mode {
            LimitOrderMode::LocalSigning => &self.user_pubkey,
            LimitOrderMode::ServerAuthorized => self
                .authorized_signer_pubkey
                .as_deref()
                .unwrap_or(&self.user_pubkey),
        }
    }

    /// Returns all minimum-output floors applicable to this order (both TP and SL for OcoExit).
    pub fn required_floors(&self) -> Vec<u64> {
        compute_required_floors(
            self.order_type,
            self.minimum_output_atomic,
            self.tp_min_output_atomic,
            self.sl_execution_floor_atomic,
        )
    }

    /// Resolves the required minimum-output floor for a specific execution leg, enforcing
    /// that TP/SL/OCO orders carry a matching `OrderTriggerLeg` and non-TP/SL orders do not.
    pub fn required_floor_for_leg(
        &self,
        leg: Option<OrderTriggerLeg>,
    ) -> Result<u64, &'static str> {
        match self.order_type {
            LimitOrderType::TakeProfit => {
                if leg != Some(OrderTriggerLeg::TakeProfit) {
                    return Err("Take-profit candidate is missing its selected trigger leg");
                }
                Ok(self
                    .tp_min_output_atomic
                    .unwrap_or(self.minimum_output_atomic))
            }
            LimitOrderType::StopLoss => {
                if leg != Some(OrderTriggerLeg::StopLoss) {
                    return Err("Stop-loss candidate is missing its selected trigger leg");
                }
                Ok(self
                    .sl_execution_floor_atomic
                    .unwrap_or(self.minimum_output_atomic))
            }
            LimitOrderType::OcoExit => match leg {
                Some(OrderTriggerLeg::TakeProfit) => Ok(self
                    .tp_min_output_atomic
                    .unwrap_or(self.minimum_output_atomic)),
                Some(OrderTriggerLeg::StopLoss) => Ok(self
                    .sl_execution_floor_atomic
                    .unwrap_or(self.minimum_output_atomic)),
                None => Err("OCO candidate must identify the active take-profit or stop-loss leg"),
            },
            _ => {
                if leg.is_some() {
                    return Err("Unexpected trigger leg on a non-TP/SL order");
                }
                Ok(self.minimum_output_atomic)
            }
        }
    }
}

fn compute_required_floors(
    order_type: LimitOrderType,
    minimum_output_atomic: u64,
    tp_min_output_atomic: Option<u64>,
    sl_execution_floor_atomic: Option<u64>,
) -> Vec<u64> {
    match order_type {
        LimitOrderType::TakeProfit => vec![tp_min_output_atomic.unwrap_or(minimum_output_atomic)],
        LimitOrderType::StopLoss => {
            vec![sl_execution_floor_atomic.unwrap_or(minimum_output_atomic)]
        }
        LimitOrderType::OcoExit => vec![
            tp_min_output_atomic.unwrap_or(minimum_output_atomic),
            sl_execution_floor_atomic.unwrap_or(minimum_output_atomic),
        ],
        _ => vec![minimum_output_atomic],
    }
}

/// Signature request dispatched when an order trigger is met.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderSignatureRequest {
    /// Order ID being executed.
    pub order_id: u64,
    /// Execution mode.
    pub execution_mode: LimitOrderMode,
    /// Freshly prepared candidate transaction.
    pub candidate: PreparedSwapCandidate,
    /// Trigger reason and description.
    pub trigger_reason: String,
    /// Slot at which quote and trigger were evaluated.
    pub quote_freshness_slot: u64,
    /// Expiration timestamp for this specific candidate.
    pub candidate_expires_at: i64,
}

/// Audit action recorded when accessing server signing keys in Mode 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitOrderAuditAction {
    SignatureApproved,
    SignatureRejected,
    AuthorityRevoked,
    RateLimitExceeded,
    SimulationFailed,
}

/// Immutable audit record for Mode 2 signing operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitOrderAuditEntry {
    /// Unix timestamp in milliseconds.
    pub timestamp_ms: u128,
    /// Dedicated signing wallet pubkey.
    pub wallet_pubkey: String,
    /// Order ID being signed.
    pub order_id: u64,
    /// Candidate ID if available.
    pub candidate_id: Option<String>,
    /// Audit action.
    pub action: LimitOrderAuditAction,
    /// Detailed reason or outcome message.
    pub reason: String,
}

/// Request to create a new limit order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateLimitOrderRequest {
    pub user_pubkey: String,
    #[serde(default)]
    pub authorized_signer_pubkey: Option<String>,
    pub execution_mode: LimitOrderMode,
    #[serde(default)]
    pub execution_provider: ExecutionProvider,
    pub order_type: LimitOrderType,
    #[serde(default)]
    pub pool_address: String,
    pub base_mint: String,
    pub quote_mint: String,
    pub input_amount_atomic: u64,
    #[serde(default)]
    pub target_price_fp: Option<u128>,
    pub minimum_output_atomic: u64,
    #[serde(default)]
    pub tp_trigger_price_fp: Option<u128>,
    #[serde(default)]
    pub tp_min_output_atomic: Option<u64>,
    #[serde(default)]
    pub sl_trigger_price_fp: Option<u128>,
    #[serde(default)]
    pub sl_execution_floor_atomic: Option<u64>,
    pub slippage_bps: u16,
    pub expiry_seconds: i64,
    #[serde(default)]
    pub consent: Option<ServerAuthorizedConsent>,
}

impl CreateLimitOrderRequest {
    /// Returns all minimum-output floors applicable to this order request.
    pub fn required_floors(&self) -> Vec<u64> {
        compute_required_floors(
            self.order_type,
            self.minimum_output_atomic,
            self.tp_min_output_atomic,
            self.sl_execution_floor_atomic,
        )
    }
}
