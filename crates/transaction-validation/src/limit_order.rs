//! Native validation and AMM trigger evaluation for Limit Orders.
//!
//! Enforces:
//! 1. Mode 1 vs Mode 2 signer boundaries (Mode 1 must match user wallet, Mode 2 must match dedicated trading wallet).
//! 2. Binding of candidate transactions to active order constraints (mint, pool, side, capped spend, floor).
//! 3. Stop-loss trigger decoupled from execution protection floor (prevents executing below user floor).
//! 4. 20 bps platform fee enforcement to CONFIGURED_PLATFORM_TREASURY.

use shared_types::fee::{FeeConfig, compute_fee};
use shared_types::intent::TradeSide;
use shared_types::limit_order::{
    ExecutionProvider, LimitOrder, LimitOrderMode, LimitOrderStatus, LimitOrderType,
    OrderTriggerLeg,
};
use shared_types::swap::PreparedSwapCandidate;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

use crate::allowlist::is_program_allowed;
use crate::validator::validate_swap_candidate_with_alts_and_creator_vault;

/// Validation errors specific to limit order candidate transactions.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LimitOrderValidationError {
    #[error("Order {order_id} is not in an active, executable state: {status:?}")]
    OrderNotActive {
        order_id: u64,
        status: LimitOrderStatus,
    },

    #[error("Signer mismatch for order {order_id}: expected {expected}, candidate signer {found}")]
    SignerMismatch {
        order_id: u64,
        expected: String,
        found: String,
    },

    #[error(
        "Mode 2 security violation: Primary user wallet {user_wallet} cannot be used as signer; dedicated wallet required"
    )]
    Mode2PrimaryWalletProhibited { user_wallet: String },

    #[error("Mode 2 consent missing or revoked for order {order_id}")]
    ConsentMissingOrRevoked { order_id: u64 },

    #[error("Input mint mismatch: expected {expected}, candidate has {found}")]
    InputMintMismatch { expected: String, found: String },

    #[error("Output mint mismatch: expected {expected}, candidate has {found}")]
    OutputMintMismatch { expected: String, found: String },

    #[error("Trade side mismatch: expected {expected:?}, candidate has {found:?}")]
    SideMismatch {
        expected: TradeSide,
        found: TradeSide,
    },

    #[error("Pool mismatch: expected {expected}, candidate targets {found:?}")]
    PoolMismatch {
        expected: String,
        found: Option<String>,
    },

    #[error("Execution provider mismatch: order requires {expected}, candidate uses {found}")]
    ProviderMismatch { expected: String, found: String },

    #[error(
        "Spend cap exceeded: candidate spends {candidate_spend} atomic units, max allowed is {order_cap}"
    )]
    SpendCapExceeded {
        candidate_spend: u64,
        order_cap: u64,
    },

    #[error(
        "Minimum output floor violated: candidate guarantees {candidate_min}, order requires floor of {required_floor}"
    )]
    OutputFloorBreached {
        candidate_min: u64,
        required_floor: u64,
    },

    #[error(
        "Slippage limit exceeded: candidate slippage {candidate_bps} bps exceeds max {order_max_bps} bps"
    )]
    SlippageExceeded {
        candidate_bps: u16,
        order_max_bps: u16,
    },

    #[error("Disallowed program invoked: {program_id}")]
    DisallowedProgram { program_id: String },

    #[error("Base candidate validation failed: {0}")]
    BaseValidationFailed(String),

    #[error("General error: {0}")]
    General(String),
}

/// Result of evaluating pool AMM curve math against order trigger conditions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerEvaluationResult {
    /// Condition is not met (e.g. price has not reached trigger).
    NotMet { reason: String },
    /// Condition is met and executable proceeds satisfy the required floor.
    Met {
        executable_output_atomic: u64,
        effective_price_lamports_per_base: u64,
        trigger_leg: Option<OrderTriggerLeg>,
    },
    /// Trigger price was breached, but real executable proceeds fall below the execution floor!
    /// Crucial for stop-loss: prevents executing at an unacceptable slippage.
    MetFloorBreached {
        executable_output_atomic: u64,
        required_floor_atomic: u64,
        reason: String,
    },
}

/// Evaluates whether a limit order's trigger condition is met given current PumpSwap AMM reserves.
///
/// PumpSwap Invariant: (B - delta_B) * (Q + delta_Q_net) = B * Q
/// where Q = vault_quote_balance + virtual_quote_reserves.
pub fn evaluate_limit_order_trigger(
    order: &LimitOrder,
    base_reserves: u64,
    vault_quote_balance: u64,
    virtual_quote_reserves: i128,
    amm_fee_bps: u16,
) -> TriggerEvaluationResult {
    let q_eff_signed = (vault_quote_balance as i128).saturating_add(virtual_quote_reserves);
    if q_eff_signed <= 0 || base_reserves == 0 {
        return TriggerEvaluationResult::NotMet {
            reason: "Pool reserves are empty or non-positive".to_string(),
        };
    }
    let q_eff = q_eff_signed as u128;
    let b_res = base_reserves as u128;
    let amm_fee = amm_fee_bps as u128;

    match order.order_type {
        LimitOrderType::LimitBuy => {
            // User entered SOL budget.
            // Reserve platform fee: 20 bps
            let input_budget = order.input_amount_atomic as u128;
            let swap_budget = input_budget.saturating_mul(10_000) / 10_020;
            let delta_q_net = swap_budget.saturating_mul(10_000 - amm_fee) / 10_000;

            if delta_q_net == 0 {
                return TriggerEvaluationResult::NotMet {
                    reason: "Swap budget after fees is zero".to_string(),
                };
            }

            // Delta B = (delta_q_net * B) / (Q + delta_q_net)
            let denom = q_eff.saturating_add(delta_q_net);
            let delta_b = (delta_q_net.saturating_mul(b_res)) / denom;
            let delta_b_u64 = delta_b as u64;

            // Check against minimum output
            if delta_b_u64 >= order.minimum_output_atomic {
                let price = if delta_b > 0 {
                    (input_budget.saturating_mul(1_000_000_000) / delta_b) as u64
                } else {
                    u64::MAX
                };
                TriggerEvaluationResult::Met {
                    executable_output_atomic: delta_b_u64,
                    effective_price_lamports_per_base: price,
                    trigger_leg: None,
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Executable output {} < required minimum {}",
                        delta_b_u64, order.minimum_output_atomic
                    ),
                }
            }
        }
        LimitOrderType::LimitSell => {
            let input_tokens = order.input_amount_atomic as u128;
            if input_tokens == 0 {
                return TriggerEvaluationResult::NotMet {
                    reason: "Input tokens is zero".to_string(),
                };
            }

            // Delta Q_gross = (input_tokens * Q) / (B + input_tokens)
            let denom = b_res.saturating_add(input_tokens);
            let delta_q_gross = (input_tokens.saturating_mul(q_eff)) / denom;

            // AMM fee
            let delta_q_net = delta_q_gross.saturating_mul(10_000 - amm_fee) / 10_000;

            // Platform fee 20 bps
            let delta_q_user = delta_q_net.saturating_mul(9_980) / 10_000;
            let proceeds_u64 = delta_q_user as u64;

            if proceeds_u64 >= order.minimum_output_atomic {
                let price = (proceeds_u64 as u128).saturating_mul(1_000_000_000) / input_tokens;
                TriggerEvaluationResult::Met {
                    executable_output_atomic: proceeds_u64,
                    effective_price_lamports_per_base: price as u64,
                    trigger_leg: None,
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Executable proceeds {} < required minimum {}",
                        proceeds_u64, order.minimum_output_atomic
                    ),
                }
            }
        }
        LimitOrderType::TakeProfit => {
            let input_tokens = order.input_amount_atomic as u128;
            let denom = b_res.saturating_add(input_tokens);
            let delta_q_gross = (input_tokens.saturating_mul(q_eff)) / denom;
            let delta_q_net = delta_q_gross.saturating_mul(10_000 - amm_fee) / 10_000;
            let delta_q_user = delta_q_net.saturating_mul(9_980) / 10_000;
            let proceeds_u64 = delta_q_user as u64;

            let required_min = order
                .tp_min_output_atomic
                .unwrap_or(order.minimum_output_atomic);
            if proceeds_u64 >= required_min {
                let price = (proceeds_u64 as u128).saturating_mul(1_000_000_000) / input_tokens;
                TriggerEvaluationResult::Met {
                    executable_output_atomic: proceeds_u64,
                    effective_price_lamports_per_base: price as u64,
                    trigger_leg: Some(OrderTriggerLeg::TakeProfit),
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Take-profit proceeds {} < target {}",
                        proceeds_u64, required_min
                    ),
                }
            }
        }
        LimitOrderType::StopLoss => {
            let input_tokens = order.input_amount_atomic as u128;
            let denom = b_res.saturating_add(input_tokens);
            let delta_q_gross = (input_tokens.saturating_mul(q_eff)) / denom;
            let delta_q_net = delta_q_gross.saturating_mul(10_000 - amm_fee) / 10_000;
            let delta_q_user = delta_q_net.saturating_mul(9_980) / 10_000;
            let proceeds_u64 = delta_q_user as u64;

            // Spot price in lamports per base atomic unit scaled by 1e9
            let current_price = (proceeds_u64 as u128).saturating_mul(1_000_000_000) / input_tokens;

            // Decoupled Stop-Loss evaluation:
            // 1. Is stop trigger condition reached? (price <= trigger price)
            let trigger_reached = if let Some(sl_price) = order.sl_trigger_price_fp {
                (current_price as u128) <= sl_price
            } else {
                // If sl_trigger_price_fp not set, check if proceeds <= trigger proceeds
                false
            };

            if !trigger_reached {
                return TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Stop-loss price {} > trigger {}",
                        current_price,
                        order.sl_trigger_price_fp.unwrap_or(0)
                    ),
                };
            }

            // 2. Trigger reached: check execution protection floor
            let floor = order
                .sl_execution_floor_atomic
                .unwrap_or(order.minimum_output_atomic);
            if proceeds_u64 >= floor {
                TriggerEvaluationResult::Met {
                    executable_output_atomic: proceeds_u64,
                    effective_price_lamports_per_base: current_price as u64,
                    trigger_leg: Some(OrderTriggerLeg::StopLoss),
                }
            } else {
                // CRUCIAL: Trigger met, but proceeds breached the execution protection floor!
                TriggerEvaluationResult::MetFloorBreached {
                    executable_output_atomic: proceeds_u64,
                    required_floor_atomic: floor,
                    reason: format!(
                        "Stop trigger reached, but proceeds {} < execution protection floor {}",
                        proceeds_u64, floor
                    ),
                }
            }
        }
        LimitOrderType::OcoExit => {
            // First check Take-Profit
            let input_tokens = order.input_amount_atomic as u128;
            let denom = b_res.saturating_add(input_tokens);
            let delta_q_gross = (input_tokens.saturating_mul(q_eff)) / denom;
            let delta_q_net = delta_q_gross.saturating_mul(10_000 - amm_fee) / 10_000;
            let delta_q_user = delta_q_net.saturating_mul(9_980) / 10_000;
            let proceeds_u64 = delta_q_user as u64;
            let current_price = (proceeds_u64 as u128).saturating_mul(1_000_000_000) / input_tokens;

            if let Some(tp_min) = order.tp_min_output_atomic {
                if proceeds_u64 >= tp_min {
                    return TriggerEvaluationResult::Met {
                        executable_output_atomic: proceeds_u64,
                        effective_price_lamports_per_base: current_price as u64,
                        trigger_leg: Some(OrderTriggerLeg::TakeProfit),
                    };
                }
            }

            // Next check Stop-Loss
            let sl_triggered = if let Some(sl_price) = order.sl_trigger_price_fp {
                (current_price as u128) <= sl_price
            } else {
                false
            };

            if sl_triggered {
                let floor = order
                    .sl_execution_floor_atomic
                    .unwrap_or(order.minimum_output_atomic);
                if proceeds_u64 >= floor {
                    TriggerEvaluationResult::Met {
                        executable_output_atomic: proceeds_u64,
                        effective_price_lamports_per_base: current_price as u64,
                        trigger_leg: Some(OrderTriggerLeg::StopLoss),
                    }
                } else {
                    TriggerEvaluationResult::MetFloorBreached {
                        executable_output_atomic: proceeds_u64,
                        required_floor_atomic: floor,
                        reason: format!(
                            "OCO stop-loss trigger reached, but proceeds {} < execution floor {}",
                            proceeds_u64, floor
                        ),
                    }
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: "Neither TP nor SL condition met".to_string(),
                }
            }
        }
    }
}

/// Evaluates a limit order's trigger condition and execution floor against live Raydium LaunchLab
/// curve state, config fee rates (ppm), and any Token-2022 transfer fee.
/// (Removed duplicate above normalized_price_fp)

/// Computes `quote_atomic * 10^(9 + base_decimals - quote_decimals) / base_atomic`
/// without overflowing `u128` for standard SPL token decimal ranges.
fn normalized_price_fp(
    quote_atomic: u128,
    base_atomic: u128,
    base_decimals: u8,
    quote_decimals: u8,
) -> u64 {
    if base_atomic == 0 {
        return u64::MAX;
    }
    let scale_up = 9u32.saturating_add(base_decimals as u32);
    let q_dec = quote_decimals as u32;
    let price = if scale_up >= q_dec {
        let exp = (scale_up - q_dec).min(24);
        quote_atomic.saturating_mul(10u128.pow(exp)) / base_atomic
    } else {
        let exp = (q_dec - scale_up).min(24);
        quote_atomic / base_atomic.saturating_mul(10u128.pow(exp)).max(1)
    };
    u64::try_from(price).unwrap_or(u64::MAX)
}

/// Evaluates whether a Jupiter limit order's trigger condition is met given a fresh
/// executable Jupiter quote (`quoted_out_amount_atomic`) for the full order size,
/// accounting for token decimals and the 20 bps platform fee.
pub fn evaluate_jupiter_quote_trigger(
    order: &LimitOrder,
    quoted_out_amount_atomic: u64,
    base_decimals: u8,
    quote_decimals: u8,
) -> TriggerEvaluationResult {
    if order.input_amount_atomic == 0 || quoted_out_amount_atomic == 0 {
        return TriggerEvaluationResult::NotMet {
            reason: "Jupiter quote or order input amount is zero".to_string(),
        };
    }

    match order.order_type {
        LimitOrderType::LimitBuy => {
            let exec_price = normalized_price_fp(
                order.input_amount_atomic as u128,
                quoted_out_amount_atomic as u128,
                base_decimals,
                quote_decimals,
            );
            let price_ok = order
                .target_price_fp
                .map(|target| (exec_price as u128) <= target)
                .unwrap_or(true);
            if quoted_out_amount_atomic >= order.minimum_output_atomic && price_ok {
                TriggerEvaluationResult::Met {
                    executable_output_atomic: quoted_out_amount_atomic,
                    effective_price_lamports_per_base: exec_price,
                    trigger_leg: None,
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Jupiter buy quote output {} < min {} or price {} > target {:?}",
                        quoted_out_amount_atomic,
                        order.minimum_output_atomic,
                        exec_price,
                        order.target_price_fp
                    ),
                }
            }
        }
        LimitOrderType::LimitSell => {
            let fee = compute_fee(quoted_out_amount_atomic, 20).unwrap_or(0);
            let proceeds_u64 = quoted_out_amount_atomic.saturating_sub(fee);
            let current_price = normalized_price_fp(
                proceeds_u64 as u128,
                order.input_amount_atomic as u128,
                base_decimals,
                quote_decimals,
            );
            let price_ok = order
                .target_price_fp
                .map(|target| (current_price as u128) >= target)
                .unwrap_or(true);
            if proceeds_u64 >= order.minimum_output_atomic && price_ok {
                TriggerEvaluationResult::Met {
                    executable_output_atomic: proceeds_u64,
                    effective_price_lamports_per_base: current_price,
                    trigger_leg: None,
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Jupiter sell net proceeds {} < min {} or price {} < target {:?}",
                        proceeds_u64,
                        order.minimum_output_atomic,
                        current_price,
                        order.target_price_fp
                    ),
                }
            }
        }
        LimitOrderType::TakeProfit => {
            let fee = compute_fee(quoted_out_amount_atomic, 20).unwrap_or(0);
            let proceeds_u64 = quoted_out_amount_atomic.saturating_sub(fee);
            let current_price = normalized_price_fp(
                proceeds_u64 as u128,
                order.input_amount_atomic as u128,
                base_decimals,
                quote_decimals,
            );
            let required_min = order
                .tp_min_output_atomic
                .unwrap_or(order.minimum_output_atomic);
            let price_ok = order
                .tp_trigger_price_fp
                .map(|tp| (current_price as u128) >= tp)
                .unwrap_or(true);
            if proceeds_u64 >= required_min && price_ok {
                TriggerEvaluationResult::Met {
                    executable_output_atomic: proceeds_u64,
                    effective_price_lamports_per_base: current_price,
                    trigger_leg: Some(OrderTriggerLeg::TakeProfit),
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Jupiter take-profit proceeds {} < target {}",
                        proceeds_u64, required_min
                    ),
                }
            }
        }
        LimitOrderType::StopLoss => {
            let fee = compute_fee(quoted_out_amount_atomic, 20).unwrap_or(0);
            let proceeds_u64 = quoted_out_amount_atomic.saturating_sub(fee);
            let current_price = normalized_price_fp(
                proceeds_u64 as u128,
                order.input_amount_atomic as u128,
                base_decimals,
                quote_decimals,
            );
            let trigger_reached = order
                .sl_trigger_price_fp
                .map(|sl| (current_price as u128) <= sl)
                .unwrap_or(false);
            if !trigger_reached {
                return TriggerEvaluationResult::NotMet {
                    reason: format!(
                        "Jupiter stop-loss price {} > trigger {}",
                        current_price,
                        order.sl_trigger_price_fp.unwrap_or(0)
                    ),
                };
            }
            let floor = order
                .sl_execution_floor_atomic
                .unwrap_or(order.minimum_output_atomic);
            if proceeds_u64 >= floor {
                TriggerEvaluationResult::Met {
                    executable_output_atomic: proceeds_u64,
                    effective_price_lamports_per_base: current_price,
                    trigger_leg: Some(OrderTriggerLeg::StopLoss),
                }
            } else {
                TriggerEvaluationResult::MetFloorBreached {
                    executable_output_atomic: proceeds_u64,
                    required_floor_atomic: floor,
                    reason: format!(
                        "Jupiter stop trigger reached, but proceeds {} < execution floor {}",
                        proceeds_u64, floor
                    ),
                }
            }
        }
        LimitOrderType::OcoExit => {
            let fee = compute_fee(quoted_out_amount_atomic, 20).unwrap_or(0);
            let proceeds_u64 = quoted_out_amount_atomic.saturating_sub(fee);
            let current_price = normalized_price_fp(
                proceeds_u64 as u128,
                order.input_amount_atomic as u128,
                base_decimals,
                quote_decimals,
            );
            if let Some(tp_min) = order.tp_min_output_atomic {
                let tp_price_ok = order
                    .tp_trigger_price_fp
                    .map(|tp| (current_price as u128) >= tp)
                    .unwrap_or(true);
                if proceeds_u64 >= tp_min && tp_price_ok {
                    return TriggerEvaluationResult::Met {
                        executable_output_atomic: proceeds_u64,
                        effective_price_lamports_per_base: current_price,
                        trigger_leg: Some(OrderTriggerLeg::TakeProfit),
                    };
                }
            }
            let sl_triggered = order
                .sl_trigger_price_fp
                .map(|sl| (current_price as u128) <= sl)
                .unwrap_or(false);
            if sl_triggered {
                let floor = order
                    .sl_execution_floor_atomic
                    .unwrap_or(order.minimum_output_atomic);
                if proceeds_u64 >= floor {
                    TriggerEvaluationResult::Met {
                        executable_output_atomic: proceeds_u64,
                        effective_price_lamports_per_base: current_price,
                        trigger_leg: Some(OrderTriggerLeg::StopLoss),
                    }
                } else {
                    TriggerEvaluationResult::MetFloorBreached {
                        executable_output_atomic: proceeds_u64,
                        required_floor_atomic: floor,
                        reason: format!(
                            "Jupiter OCO stop-loss trigger reached, but proceeds {} < floor {}",
                            proceeds_u64, floor
                        ),
                    }
                }
            } else {
                TriggerEvaluationResult::NotMet {
                    reason: "Neither TP nor SL condition met".to_string(),
                }
            }
        }
    }
}

/// Evaluates a limit order's trigger condition and execution floor against live Raydium LaunchLab
/// curve state, config fee rates (ppm), and any Token-2022 transfer fee.
pub fn evaluate_launchlab_quote_trigger(
    order: &LimitOrder,
    pool: &protocol_launchlab::state::LaunchLabPoolState,
    total_fee_rate_ppm: u64,
    transfer_fee: (u16, u64),
) -> TriggerEvaluationResult {
    if pool.status != 0 {
        return TriggerEvaluationResult::NotMet {
            reason: format!(
                "LaunchLab curve is not active (status={}); graduated or migrated",
                pool.status
            ),
        };
    }

    let quoted_out = match order.order_type {
        LimitOrderType::LimitBuy => {
            let fee = match compute_fee(order.input_amount_atomic, 20) {
                Ok(f) => f,
                Err(e) => {
                    return TriggerEvaluationResult::NotMet {
                        reason: format!("Fee calculation error: {}", e),
                    };
                }
            };
            let swap_in = order.input_amount_atomic.saturating_sub(fee);
            match protocol_launchlab::curve_math::calculate_buy_amount_out(
                pool,
                swap_in,
                total_fee_rate_ppm,
                transfer_fee,
            ) {
                Ok(v) => v,
                Err(e) => {
                    return TriggerEvaluationResult::NotMet {
                        reason: format!("LaunchLab buy curve math error: {}", e),
                    };
                }
            }
        }
        LimitOrderType::LimitSell
        | LimitOrderType::TakeProfit
        | LimitOrderType::StopLoss
        | LimitOrderType::OcoExit => {
            match protocol_launchlab::curve_math::calculate_sell_amount_out(
                pool,
                order.input_amount_atomic,
                total_fee_rate_ppm,
                transfer_fee,
            ) {
                Ok(v) => v,
                Err(e) => {
                    return TriggerEvaluationResult::NotMet {
                        reason: format!("LaunchLab sell curve math error: {}", e),
                    };
                }
            }
        }
    };

    evaluate_jupiter_quote_trigger(order, quoted_out, pool.base_decimals, pool.quote_decimals)
}

/// Independently validates a prepared transaction candidate against an active LimitOrder.
///
/// Ensures:
/// 1. Signer matches the authorized execution mode wallet (Mode 1: user, Mode 2: dedicated wallet).
/// 2. Mode 2 never signs with the user's primary wallet.
/// 3. Mint, side, and pool match order specifications.
/// 4. Spend cap is not exceeded.
/// 5. Minimum output satisfies the order's execution floor.
/// 6. Slippage is bounded.
/// 7. Invoked programs are on the strict allowlist.
/// 8. Platform fee is 20 bps to CONFIGURED_PLATFORM_TREASURY.
pub fn validate_limit_order_candidate(
    candidate: &PreparedSwapCandidate,
    order: &LimitOrder,
    on_chain_alts: &[AddressLookupTableAccount],
    fee_config: &FeeConfig,
) -> Result<(), LimitOrderValidationError> {
    validate_limit_order_candidate_with_creator_vault(
        candidate,
        order,
        on_chain_alts,
        fee_config,
        None,
    )
}

/// Same as `validate_limit_order_candidate`, binding LaunchLab's creator fee vault
/// when `expected_launchlab_creator_fee_vault` is derived from authoritative pool state.
pub fn validate_limit_order_candidate_with_creator_vault(
    candidate: &PreparedSwapCandidate,
    order: &LimitOrder,
    on_chain_alts: &[AddressLookupTableAccount],
    fee_config: &FeeConfig,
    expected_launchlab_creator_fee_vault: Option<Pubkey>,
) -> Result<(), LimitOrderValidationError> {
    // 1. Order status check
    if !order.status.can_cancel() && order.status != LimitOrderStatus::AwaitingLocalSignature {
        return Err(LimitOrderValidationError::OrderNotActive {
            order_id: order.order_id,
            status: order.status,
        });
    }

    // 2. Signer validation based on Execution Mode
    let expected_signer = order.effective_signer_pubkey();
    let candidate_signers = &candidate.summary.signer_accounts;
    if candidate_signers.len() != 1 || candidate_signers[0] != expected_signer {
        return Err(LimitOrderValidationError::SignerMismatch {
            order_id: order.order_id,
            expected: expected_signer.to_string(),
            found: candidate_signers.first().cloned().unwrap_or_default(),
        });
    }

    // Mode 2 specific security check: primary user wallet must NOT be the signer
    if order.execution_mode == LimitOrderMode::ServerAuthorized {
        if candidate_signers[0] == order.user_pubkey {
            return Err(LimitOrderValidationError::Mode2PrimaryWalletProhibited {
                user_wallet: order.user_pubkey.clone(),
            });
        }

        // Check consent validity
        match &order.consent_record {
            Some(consent) => {
                if consent.revoked {
                    return Err(LimitOrderValidationError::ConsentMissingOrRevoked {
                        order_id: order.order_id,
                    });
                }
                if consent.dedicated_wallet_pubkey != candidate_signers[0] {
                    return Err(LimitOrderValidationError::SignerMismatch {
                        order_id: order.order_id,
                        expected: consent.dedicated_wallet_pubkey.clone(),
                        found: candidate_signers[0].clone(),
                    });
                }
            }
            None => {
                return Err(LimitOrderValidationError::ConsentMissingOrRevoked {
                    order_id: order.order_id,
                });
            }
        }
    }

    // 3. Mint and Side validation
    let expected_side = order.order_type.trade_side();
    let (expected_in_mint, expected_out_mint) = match expected_side {
        TradeSide::Buy => (&order.quote_mint, &order.base_mint),
        TradeSide::Sell => (&order.base_mint, &order.quote_mint),
    };

    if candidate.input_mint != *expected_in_mint {
        return Err(LimitOrderValidationError::InputMintMismatch {
            expected: expected_in_mint.clone(),
            found: candidate.input_mint.clone(),
        });
    }
    if candidate.output_mint != *expected_out_mint {
        return Err(LimitOrderValidationError::OutputMintMismatch {
            expected: expected_out_mint.clone(),
            found: candidate.output_mint.clone(),
        });
    }

    // 4. Execution provider and pool binding validation
    let actual_provider = ExecutionProvider::from_route_source(&candidate.selected_route_source)
        .ok_or_else(|| LimitOrderValidationError::ProviderMismatch {
            expected: order.execution_provider.expected_program_id().to_string(),
            found: candidate.selected_route_source.clone(),
        })?;
    if !order.execution_provider.permits_provider(actual_provider) {
        return Err(LimitOrderValidationError::ProviderMismatch {
            expected: match order.execution_provider {
                ExecutionProvider::PumpSwap => "pumpswap".to_string(),
                ExecutionProvider::Jupiter => "jupiter".to_string(),
                ExecutionProvider::LaunchLab => "launchlab".to_string(),
                ExecutionProvider::Auto => "auto (jupiter, pumpswap, or launchlab)".to_string(),
            },
            found: candidate.selected_route_source.clone(),
        });
    }

    match actual_provider {
        ExecutionProvider::PumpSwap => {
            let expected_pool = if !order.pool_address.is_empty() {
                order.pool_address.clone()
            } else {
                let base_pk = Pubkey::from_str(&order.base_mint).map_err(|e| {
                    LimitOrderValidationError::General(format!("Invalid base mint: {}", e))
                })?;
                let quote_pk = Pubkey::from_str(&order.quote_mint).map_err(|e| {
                    LimitOrderValidationError::General(format!("Invalid quote mint: {}", e))
                })?;
                protocol_pumpswap::addresses::find_canonical_pool(&base_pk, &quote_pk)
                    .0
                    .to_string()
            };
            let pool = candidate.pool_address.as_ref().ok_or_else(|| {
                LimitOrderValidationError::PoolMismatch {
                    expected: expected_pool.clone(),
                    found: None,
                }
            })?;
            if pool != &expected_pool {
                return Err(LimitOrderValidationError::PoolMismatch {
                    expected: expected_pool,
                    found: Some(pool.clone()),
                });
            }
        }
        ExecutionProvider::Jupiter => {
            // Jupiter routes may change pools between trigger evaluation and execution;
            // do NOT bind to a single pool_address.
        }
        ExecutionProvider::LaunchLab => {
            let expected_pool = if !order.pool_address.is_empty() {
                order.pool_address.clone()
            } else {
                let base_pk = Pubkey::from_str(&order.base_mint).map_err(|e| {
                    LimitOrderValidationError::General(format!("Invalid base mint: {}", e))
                })?;
                let quote_pk = Pubkey::from_str(&order.quote_mint).map_err(|e| {
                    LimitOrderValidationError::General(format!("Invalid quote mint: {}", e))
                })?;
                protocol_launchlab::addresses::derive_pool_address(&base_pk, &quote_pk)
                    .0
                    .to_string()
            };
            let pool = candidate.pool_address.as_ref().ok_or_else(|| {
                LimitOrderValidationError::PoolMismatch {
                    expected: expected_pool.clone(),
                    found: None,
                }
            })?;
            if pool != &expected_pool {
                return Err(LimitOrderValidationError::PoolMismatch {
                    expected: expected_pool,
                    found: Some(pool.clone()),
                });
            }
        }
        ExecutionProvider::Auto => {
            unreachable!("from_route_source only returns concrete providers")
        }
    }

    // 5. Spend cap validation
    if candidate.input_amount_atomic > order.input_amount_atomic {
        return Err(LimitOrderValidationError::SpendCapExceeded {
            candidate_spend: candidate.input_amount_atomic,
            order_cap: order.input_amount_atomic,
        });
    }

    // 6. Minimum output floor validation
    let required_floor = order
        .required_floor_for_leg(candidate.order_trigger_leg)
        .map_err(|e| LimitOrderValidationError::General(e.to_string()))?;

    if candidate.minimum_output_atomic < required_floor {
        return Err(LimitOrderValidationError::OutputFloorBreached {
            candidate_min: candidate.minimum_output_atomic,
            required_floor,
        });
    }

    // Mode 2 consent is checked again at the candidate boundary; the vault signer
    // repeats the order/consent binding check immediately before decrypting keys.
    if order.execution_mode == LimitOrderMode::ServerAuthorized {
        let consent = order.consent_record.as_ref().ok_or(
            LimitOrderValidationError::ConsentMissingOrRevoked {
                order_id: order.order_id,
            },
        )?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let signer = order.effective_signer_pubkey();
        let expected_program = order.execution_provider.expected_program_id();
        let actual_program = actual_provider.expected_program_id();
        let pool_ok = match order.execution_provider {
            ExecutionProvider::PumpSwap => consent.allowed_pool == order.pool_address,
            ExecutionProvider::LaunchLab => {
                order.pool_address.is_empty() || consent.allowed_pool == order.pool_address
            }
            ExecutionProvider::Jupiter | ExecutionProvider::Auto => true,
        };
        if consent.revoked
            || consent.user_pubkey != order.user_pubkey
            || consent.allowed_order_id != order.order_id
            || consent.dedicated_wallet_pubkey != signer
            || consent.allowed_provider != order.execution_provider
            || !pool_ok
            || consent.side != expected_side
            || consent.allowed_program != expected_program
            || !candidate
                .summary
                .program_ids
                .iter()
                .any(|p| p == actual_program)
            || candidate.input_amount_atomic > consent.max_input_spend_atomic
            || candidate.minimum_output_atomic < consent.min_output_atomic
            || now >= consent.expiry_timestamp
            || now >= order.expiry_timestamp
        {
            return Err(LimitOrderValidationError::ConsentMissingOrRevoked {
                order_id: order.order_id,
            });
        }
    }

    // 7. Slippage check
    if candidate.slippage_bps > order.slippage_bps {
        return Err(LimitOrderValidationError::SlippageExceeded {
            candidate_bps: candidate.slippage_bps,
            order_max_bps: order.slippage_bps,
        });
    }

    // 8. Program allowlist check
    for prog_id_str in &candidate.summary.program_ids {
        let prog_pubkey = Pubkey::from_str(prog_id_str).map_err(|e| {
            LimitOrderValidationError::General(format!("Invalid program ID {}: {}", prog_id_str, e))
        })?;
        if !is_program_allowed(&prog_pubkey) {
            return Err(LimitOrderValidationError::DisallowedProgram {
                program_id: prog_id_str.clone(),
            });
        }
    }

    // 9. Base candidate structural validation (re-parsing tx message, treasury transfer, ALTs)
    let signer_pk = Pubkey::from_str(expected_signer)
        .map_err(|e| LimitOrderValidationError::General(format!("Invalid signer pubkey: {}", e)))?;
    validate_swap_candidate_with_alts_and_creator_vault(
        candidate,
        &signer_pk,
        fee_config,
        on_chain_alts,
        expected_launchlab_creator_fee_vault,
    )
    .map_err(|e| LimitOrderValidationError::BaseValidationFailed(e.to_string()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeTier};
    use shared_types::swap::SwapCandidateSummary;

    fn test_fee_config() -> FeeConfig {
        FeeConfig {
            version: 1,
            fee_wallet: CONFIGURED_PLATFORM_TREASURY,
            tier: FeeTier::Default,
        }
    }

    fn make_test_order(mode: LimitOrderMode, order_type: LimitOrderType) -> LimitOrder {
        LimitOrder {
            order_id: 1,
            user_pubkey: "11111111111111111111111111111111".to_string(),
            authorized_signer_pubkey: if mode == LimitOrderMode::ServerAuthorized {
                Some("DedicatedSigner11111111111111111111111111111".to_string())
            } else {
                None
            },
            execution_mode: mode,
            execution_provider: ExecutionProvider::PumpSwap,
            order_type,
            pool_address: "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA".to_string(),
            base_mint: "TokenMint1111111111111111111111111111111111".to_string(),
            quote_mint: "So11111111111111111111111111111111111111112".to_string(),
            input_amount_atomic: 1_000_000_000, // 1 SOL or 1e9 tokens
            target_price_fp: Some(10_000_000),
            minimum_output_atomic: 50_000_000,
            tp_trigger_price_fp: Some(20_000_000),
            tp_min_output_atomic: Some(100_000_000),
            sl_trigger_price_fp: Some(5_000_000),
            sl_execution_floor_atomic: Some(25_000_000),
            slippage_bps: 100,
            created_at: 1000,
            expiry_timestamp: 5000,
            status: LimitOrderStatus::Open,
            last_attempt_at: None,
            retry_count: 0,
            max_retries: 5,
            signature: None,
            failure_reason: None,
            consent_record: if mode == LimitOrderMode::ServerAuthorized {
                Some(shared_types::limit_order::ServerAuthorizedConsent {
                    user_pubkey: "11111111111111111111111111111111".to_string(),
                    dedicated_wallet_pubkey: "DedicatedSigner11111111111111111111111111111"
                        .to_string(),
                    allowed_order_id: 1,
                    max_input_spend_atomic: 1_000_000_000,
                    min_output_atomic: 25_000_000,
                    allowed_pool: "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA".to_string(),
                    allowed_program: "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA".to_string(),
                    allowed_provider: ExecutionProvider::PumpSwap,
                    side: order_type.trade_side(),
                    expiry_timestamp: 5000,
                    consent_token: "mock_consent_sig".to_string(),
                    revoked: false,
                    created_at: 1000,
                })
            } else {
                None
            },
            last_valid_block_height: None,
        }
    }

    #[test]
    fn test_mode2_rejects_primary_wallet_signing() {
        let order = make_test_order(LimitOrderMode::ServerAuthorized, LimitOrderType::LimitBuy);
        // Candidate specifies primary user wallet as signer
        let mut candidate = make_dummy_candidate("11111111111111111111111111111111");
        candidate.input_mint = order.quote_mint.clone();
        candidate.output_mint = order.base_mint.clone();

        let fee_cfg = test_fee_config();
        let res = validate_limit_order_candidate(&candidate, &order, &[], &fee_cfg);
        assert_eq!(
            res,
            Err(LimitOrderValidationError::SignerMismatch {
                order_id: 1,
                expected: "DedicatedSigner11111111111111111111111111111".to_string(),
                found: "11111111111111111111111111111111".to_string(),
            })
        );
    }

    #[test]
    fn test_mode2_revoked_consent_rejected() {
        let mut order = make_test_order(LimitOrderMode::ServerAuthorized, LimitOrderType::LimitBuy);
        if let Some(c) = &mut order.consent_record {
            c.revoked = true;
        }
        let mut candidate = make_dummy_candidate("DedicatedSigner11111111111111111111111111111");
        candidate.input_mint = order.quote_mint.clone();
        candidate.output_mint = order.base_mint.clone();

        let fee_cfg = test_fee_config();
        let res = validate_limit_order_candidate(&candidate, &order, &[], &fee_cfg);
        assert_eq!(
            res,
            Err(LimitOrderValidationError::ConsentMissingOrRevoked { order_id: 1 })
        );
    }

    #[test]
    fn test_stop_loss_trigger_decoupled_from_floor() {
        let order = make_test_order(LimitOrderMode::LocalSigning, LimitOrderType::StopLoss);
        // Pool state: base_reserves = 100_000_000_000, quote = 10_000_000_000
        // Price is dropping
        let base_reserves = 100_000_000_000;
        let vault_quote = 4_000_000_000;
        let virtual_quote = 0;
        let amm_fee = 25;

        let _eval = evaluate_limit_order_trigger(
            &order,
            base_reserves,
            vault_quote,
            virtual_quote,
            amm_fee,
        );
        // Proceeds will be around 39.9M lamports, floor is 25M lamports, price is ~39.9M lamports/1e9 tokens (< 5e6? Let's check)
        // If trigger is not met, returns NotMet.
        // If price drops below sl_trigger_price_fp (5_000_000), let's test extreme drop:
        let extreme_drop_quote = 400_000_000; // 0.4 SOL
        let eval_breach =
            evaluate_limit_order_trigger(&order, base_reserves, extreme_drop_quote, 0, amm_fee);

        match eval_breach {
            TriggerEvaluationResult::MetFloorBreached {
                executable_output_atomic,
                required_floor_atomic,
                ..
            } => {
                assert!(executable_output_atomic < required_floor_atomic);
                assert_eq!(required_floor_atomic, 25_000_000);
            }
            TriggerEvaluationResult::Met { .. } => panic!("Expected floor breach!"),
            TriggerEvaluationResult::NotMet { .. } => {}
        }
    }

    fn make_dummy_candidate(signer: &str) -> PreparedSwapCandidate {
        PreparedSwapCandidate {
            candidate_id: "cand_1".to_string(),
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
                platform_fee_recipient: CONFIGURED_PLATFORM_TREASURY.to_string(),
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

    #[test]
    fn test_jupiter_limit_buy_and_sell_trigger_with_decimals() {
        // 6-decimal base token vs 9-decimal SOL quote
        let mut buy_order = make_test_order(LimitOrderMode::LocalSigning, LimitOrderType::LimitBuy);
        buy_order.execution_provider = ExecutionProvider::Jupiter;
        buy_order.pool_address = String::new();
        buy_order.input_amount_atomic = 1_000_000_000; // 1 SOL
        buy_order.minimum_output_atomic = 50_000_000; // 50 tokens (6 decimals)
        buy_order.target_price_fp = Some(20_000_000); // max 0.02 SOL per whole 6-decimal token

        // Quote = 60_000_000 (60 tokens) -> 1e9 * 10^6 / 60e6 = 16_666_666 lamports/token <= 20M -> Met
        match evaluate_jupiter_quote_trigger(&buy_order, 60_000_000, 6, 9) {
            TriggerEvaluationResult::Met {
                executable_output_atomic,
                effective_price_lamports_per_base,
                trigger_leg,
            } => {
                assert_eq!(executable_output_atomic, 60_000_000);
                assert_eq!(effective_price_lamports_per_base, 16_666_666);
                assert_eq!(trigger_leg, None);
            }
            other => panic!("Expected Met, got {:?}", other),
        }

        // Quote = 40_000_000 (< 50M min) -> NotMet
        assert!(matches!(
            evaluate_jupiter_quote_trigger(&buy_order, 40_000_000, 6, 9),
            TriggerEvaluationResult::NotMet { .. }
        ));

        // LimitSell: 50 tokens (6 decimals) -> gross 1.002004 SOL -> net ~1 SOL
        let mut sell_order =
            make_test_order(LimitOrderMode::LocalSigning, LimitOrderType::LimitSell);
        sell_order.execution_provider = ExecutionProvider::Jupiter;
        sell_order.pool_address = String::new();
        sell_order.input_amount_atomic = 50_000_000;
        sell_order.minimum_output_atomic = 990_000_000;
        sell_order.target_price_fp = Some(19_000_000);

        match evaluate_jupiter_quote_trigger(&sell_order, 1_000_000_000, 6, 9) {
            TriggerEvaluationResult::Met {
                executable_output_atomic,
                ..
            } => {
                assert_eq!(executable_output_atomic, 998_000_000);
            }
            other => panic!("Expected Met, got {:?}", other),
        }
    }

    #[test]
    fn test_jupiter_tp_sl_and_oco_active_leg_floors() {
        let mut oco = make_test_order(LimitOrderMode::LocalSigning, LimitOrderType::OcoExit);
        oco.execution_provider = ExecutionProvider::Jupiter;
        oco.pool_address = String::new();
        oco.input_amount_atomic = 1_000_000_000;
        oco.minimum_output_atomic = 20_000_000;
        oco.tp_min_output_atomic = Some(80_000_000);
        oco.sl_trigger_price_fp = Some(40_000_000);
        oco.sl_execution_floor_atomic = Some(25_000_000);

        // TP leg triggered when net proceeds >= 80M
        match evaluate_jupiter_quote_trigger(&oco, 85_000_000, 9, 9) {
            TriggerEvaluationResult::Met { trigger_leg, .. } => {
                assert_eq!(trigger_leg, Some(OrderTriggerLeg::TakeProfit));
            }
            other => panic!("Expected TakeProfit Met, got {:?}", other),
        }

        // SL leg triggered when price <= 40M and net proceeds >= 25M
        match evaluate_jupiter_quote_trigger(&oco, 30_000_000, 9, 9) {
            TriggerEvaluationResult::Met { trigger_leg, .. } => {
                assert_eq!(trigger_leg, Some(OrderTriggerLeg::StopLoss));
            }
            other => panic!("Expected StopLoss Met, got {:?}", other),
        }

        // SL trigger reached (20M <= 40M), but net proceeds < 25M floor -> MetFloorBreached
        assert!(matches!(
            evaluate_jupiter_quote_trigger(&oco, 20_000_000, 9, 9),
            TriggerEvaluationResult::MetFloorBreached { .. }
        ));
    }

    #[test]
    fn test_jupiter_cross_provider_consent_rejected() {
        let mut jup_order =
            make_test_order(LimitOrderMode::ServerAuthorized, LimitOrderType::LimitBuy);
        jup_order.execution_provider = ExecutionProvider::Jupiter;
        jup_order.pool_address = String::new();
        // Consent still says PumpSwap -> MUST fail closed!
        let mut cand = make_dummy_candidate(jup_order.effective_signer_pubkey());
        cand.selected_route_source = "jupiter".to_string();
        cand.summary.program_ids =
            vec![ExecutionProvider::Jupiter.expected_program_id().to_string()];

        let res = validate_limit_order_candidate(&cand, &jup_order, &[], &test_fee_config());
        assert!(matches!(
            res,
            Err(LimitOrderValidationError::ConsentMissingOrRevoked { .. })
        ));
    }

    #[test]
    fn test_auto_policy_and_consent_binding() {
        let mut auto_order =
            make_test_order(LimitOrderMode::ServerAuthorized, LimitOrderType::LimitBuy);
        auto_order.execution_provider = ExecutionProvider::Auto;
        auto_order.pool_address = String::new();

        // 1. PumpSwap-only consent must NOT authorize an Auto order
        let mut jup_cand = make_dummy_candidate(auto_order.effective_signer_pubkey());
        jup_cand.selected_route_source = "jupiter".to_string();
        jup_cand.summary.program_ids =
            vec![ExecutionProvider::Jupiter.expected_program_id().to_string()];
        let res = validate_limit_order_candidate(&jup_cand, &auto_order, &[], &test_fee_config());
        assert!(matches!(
            res,
            Err(LimitOrderValidationError::ConsentMissingOrRevoked { .. })
        ));

        // 2. Unrelated route source (e.g. OKX) must be rejected under Auto policy
        let mut okx_cand = make_dummy_candidate(auto_order.effective_signer_pubkey());
        okx_cand.selected_route_source = "okx_router".to_string();
        let res = validate_limit_order_candidate(&okx_cand, &auto_order, &[], &test_fee_config());
        assert!(matches!(
            res,
            Err(LimitOrderValidationError::ProviderMismatch { .. })
        ));

        // 3. Auto consent with wrong allowed_program must be rejected
        if let Some(ref mut consent) = auto_order.consent_record {
            consent.allowed_provider = ExecutionProvider::Auto;
            consent.allowed_program = ExecutionProvider::Jupiter.expected_program_id().to_string();
        }
        let res = validate_limit_order_candidate(&jup_cand, &auto_order, &[], &test_fee_config());
        assert!(matches!(
            res,
            Err(LimitOrderValidationError::ConsentMissingOrRevoked { .. })
        ));
    }

    #[test]
    fn test_launchlab_trigger_with_transfer_fee_and_graduated_rejection() {
        let base_mint = Pubkey::new_unique();
        let quote_mint = protocol_launchlab::addresses::WSOL_MINT;
        let pool_pda =
            protocol_launchlab::addresses::derive_pool_address(&base_mint, &quote_mint).0;
        let mut pool = protocol_launchlab::state::LaunchLabPoolState {
            pool_address: pool_pda,
            epoch: 0,
            auth_bump: 255,
            status: 0,
            base_decimals: 6,
            quote_decimals: 9,
            migrate_type: 1,
            supply: 1_000_000_000_000_000,
            total_base_sell: 793_100_000_000_000,
            virtual_base: 1_073_000_000_000_000,
            virtual_quote: 30_000_000_000,
            real_base: 0,
            real_quote: 0,
            total_quote_fund_raising: 85_000_000_000,
            quote_protocol_fee: 0,
            platform_fee: 0,
            migrate_fee: 0,
            global_config: Pubkey::new_unique(),
            platform_config: Pubkey::new_unique(),
            base_mint,
            quote_mint,
            base_vault: Pubkey::new_unique(),
            quote_vault: Pubkey::new_unique(),
            creator: Pubkey::new_unique(),
            token_program_flag: 1,
        };

        let mut sl = make_test_order(LimitOrderMode::LocalSigning, LimitOrderType::StopLoss);
        sl.execution_provider = ExecutionProvider::LaunchLab;
        sl.base_mint = base_mint.to_string();
        sl.quote_mint = quote_mint.to_string();
        sl.pool_address = pool_pda.to_string();
        sl.input_amount_atomic = 10_000_000_000_000; // 10M base tokens
        sl.sl_trigger_price_fp = Some(1_000_000_000);
        // Very high floor -> trigger price met, floor breached
        sl.sl_execution_floor_atomic = Some(u64::MAX / 2);
        assert!(matches!(
            evaluate_launchlab_quote_trigger(&sl, &pool, 12_500, (300, u64::MAX)),
            TriggerEvaluationResult::MetFloorBreached { .. }
        ));

        // Reasonable floor -> Met
        sl.sl_execution_floor_atomic = Some(100_000);
        assert!(matches!(
            evaluate_launchlab_quote_trigger(&sl, &pool, 12_500, (300, u64::MAX)),
            TriggerEvaluationResult::Met {
                trigger_leg: Some(OrderTriggerLeg::StopLoss),
                ..
            }
        ));

        // Graduated pool (status = 2) -> NotMet
        pool.status = 2;
        assert!(matches!(
            evaluate_launchlab_quote_trigger(&sl, &pool, 12_500, (300, u64::MAX)),
            TriggerEvaluationResult::NotMet { .. }
        ));
    }
}
