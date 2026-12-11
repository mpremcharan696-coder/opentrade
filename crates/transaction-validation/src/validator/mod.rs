//! Independent transaction decoder and validator for the desktop client.
//!
//! Validates:
//! 1. Signer authorization matches expected wallet pubkey.
//! 2. All program IDs are strictly present in the allowlist.
//! 3. Platform fee transfer matches fee config and recipient.
//! 4. Trading parameters (mint, amounts, slippage) match the PreparedSwapCandidate.
//! 5. Compute budget parameters are within safe bounds.
//! 6. Rejects any token approvals, authority delegates, durable nonces, or extra signers.
//! 7. Enforces configured treasury from native constant; never trusts server or UI fee recipient.

mod alt_sim;
mod jupiter;
mod launchlab;
mod post_checks;
mod pump;
mod pumpswap;
mod system_spl;

pub use alt_sim::{fetch_and_validate_address_lookup_tables, validate_and_simulate_swap_candidate};

use base64::Engine;
use solana_sdk::message::VersionedMessage;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::system_program;
use solana_sdk::transaction::VersionedTransaction;
use thiserror::Error;

use shared_types::fee::{CONFIGURED_PLATFORM_TREASURY, FeeConfig};
use shared_types::swap::{HumanReadableReviewSummary, PreparedSwapCandidate};

use crate::allowlist::{COMPUTE_BUDGET_PROGRAM, is_program_allowed};
use protocol_pump::addresses::WRAPPED_SOL_MINT;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::address_lookup_table::program::id as address_lookup_table_program_id;
use spl_associated_token_account::get_associated_token_address_with_program_id;

pub(super) struct ValidationContext<'a> {
    pub(super) candidate: &'a PreparedSwapCandidate,
    pub(super) expected_signer: &'a Pubkey,
    pub(super) target_mint: Pubkey,
    pub(super) user_wsol_ata: Pubkey,
    pub(super) is_buy: bool,
    pub(super) is_jupiter: bool,
    pub(super) is_pumpswap: bool,
    pub(super) is_launchlab: bool,
    pub(super) allowed_rate_bps: u16,
    pub(super) expected_launchlab_creator_fee_vault: Option<Pubkey>,
}

#[derive(Default)]
pub(super) struct ValidationState {
    pub(super) cu_limit: u32,
    pub(super) priority_fee: u64,
    pub(super) expected_platform_fee: u64,
    pub(super) fee_transfer_found: bool,
    pub(super) fee_amount: u64,
    pub(super) fee_transfer_ix_idx: Option<usize>,
    pub(super) jito_tip_found: bool,
    pub(super) jito_tip_amount: u64,
    pub(super) jito_tip_ix_idx: Option<usize>,
    pub(super) trade_instruction_found: bool,
    pub(super) trade_ix_idx: Option<usize>,
    pub(super) wsol_unwrap_ix_idx: Option<usize>,
    pub(super) closed_wsol_account: Option<Pubkey>,
    pub(super) pumpswap_sell_user_quote_ata: Option<Pubkey>,
    pub(super) wsol_wrap_transfer_found: bool,
    pub(super) wsol_wrap_lamports: Option<u64>,
    pub(super) wsol_wrap_transfer_ix_idx: Option<usize>,
    pub(super) wsol_sync_native_ix_idx: Option<usize>,
    pub(super) launchlab_buy_amount_in: Option<u64>,
}

pub(super) fn is_forbidden_writable(key: &Pubkey) -> bool {
    *key == system_program::ID
        || *key == COMPUTE_BUDGET_PROGRAM
        || *key == spl_token::id()
        || *key == protocol_pump::addresses::TOKEN_2022_PROGRAM
        || *key == protocol_pump::addresses::ASSOCIATED_TOKEN_PROGRAM
        || *key == protocol_pump::addresses::PUMP_PROGRAM
        || *key == protocol_pumpswap::addresses::PUMP_AMM_PROGRAM
        || *key == protocol_launchlab::addresses::LAUNCHLAB_PROGRAM
        || *key == crate::allowlist::JUPITER_V6_PROGRAM
        || *key == address_lookup_table_program_id()
        || *key == crate::allowlist::RAYDIUM_AMM_V4_PROGRAM
        || *key == crate::allowlist::RAYDIUM_CLMM_PROGRAM
        || *key == crate::allowlist::RAYDIUM_CPMM_PROGRAM
}

pub const WSOL_MINT_STR: &str = "So11111111111111111111111111111111111111112";

/// Jupiter V6 instruction discriminators
pub const JUPITER_ROUTE_DISCRIMINATOR: [u8; 8] = [0xe5, 0x17, 0xcb, 0x97, 0x7a, 0xe3, 0xad, 0x2a];
pub const JUPITER_SHARED_ACCOUNTS_ROUTE_DISCRIMINATOR: [u8; 8] =
    [0xc1, 0x20, 0x9b, 0x33, 0x41, 0xd6, 0x9c, 0x81];
pub const JUPITER_ROUTE_WITH_TOKEN_LEDGER_DISCRIMINATOR: [u8; 8] =
    [0x96, 0x56, 0x47, 0x74, 0xa7, 0x5d, 0x0e, 0x68];
pub const JUPITER_SHARED_ACCOUNTS_ROUTE_WITH_TOKEN_LEDGER_DISCRIMINATOR: [u8; 8] =
    [0xe6, 0x79, 0x8f, 0x50, 0x77, 0x9f, 0x6a, 0xaa];
pub const JUPITER_ROUTE_V2_DISCRIMINATOR: [u8; 8] =
    [0xbb, 0x64, 0xfa, 0xcc, 0x31, 0xc4, 0xaf, 0x14];
pub const JUPITER_ROUTE_V2_WITH_TOKEN_LEDGER_DISCRIMINATOR: [u8; 8] =
    [0x50, 0xc2, 0x9a, 0x86, 0x3d, 0x1f, 0x9b, 0xf6];
pub const JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR: [u8; 8] =
    [0xd1, 0x98, 0x53, 0x93, 0x7c, 0xfe, 0xd8, 0xe9];
pub const JUPITER_SHARED_ACCOUNTS_ROUTE_V2_WITH_TOKEN_LEDGER_DISCRIMINATOR: [u8; 8] =
    [0x4b, 0x57, 0x67, 0x12, 0x1d, 0xd2, 0xe7, 0x79];

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    #[error("Base64 decoding failed: {0}")]
    Base64Decode(String),
    #[error("Failed to deserialize transaction: {0}")]
    TransactionDeserialize(String),
    #[error("Signer mismatch: expected {expected}, got {actual}")]
    SignerMismatch { expected: Pubkey, actual: Pubkey },
    #[error("Unexpected extra signer in transaction: {0}")]
    UnexpectedSigner(Pubkey),
    #[error("Forbidden or unknown program ID in transaction: {0}")]
    ForbiddenProgram(Pubkey),
    #[error("Target mint mismatch: expected {expected}, got {actual}")]
    MintMismatch { expected: Pubkey, actual: Pubkey },
    #[error("Intent spend amount exceeded: max {max_spend}, actual {actual}")]
    SpendAmountExceeded { max_spend: u64, actual: u64 },
    #[error("Intent minimum output unsatisfied: min {min_out}, actual {actual}")]
    OutputTooLow { min_out: u64, actual: u64 },
    #[error("Fee recipient mismatch: expected {expected}, got {actual}")]
    FeeRecipientMismatch { expected: Pubkey, actual: Pubkey },
    #[error("Fee amount mismatch: expected at least {expected}, got {actual}")]
    FeeAmountMismatch { expected: u64, actual: u64 },
    #[error("No valid trading instruction found in transaction")]
    MissingTradeInstruction,
    #[error("Transaction contains unresolved Address Lookup Tables: {0}")]
    UnknownLookupTable(String),
    #[error("Invalid Address Lookup Table: {0}")]
    InvalidLookupTable(String),
    #[error("Dangerous instruction detected: {0}")]
    DangerousInstruction(String),
    #[error("Unexpected system transfer: {0}")]
    UnexpectedSystemTransfer(String),
    #[error("Quote is expired: {0}")]
    ExpiredQuote(String),
    #[error("RPC simulation error: {0}")]
    SimulationError(String),
    #[error("Intent validation error: {0}")]
    InvalidIntent(String),
    #[error("Privilege escalation: account {0} cannot be writable")]
    UnauthorizedWritableAccount(Pubkey),
    #[error("Writable account mismatch: {0}")]
    WritableAccountMismatch(String),
    #[error("Instruction ordering violation: {0}")]
    InstructionOrderingViolation(String),
    #[error(
        "Blockhash mismatch: candidate declares {expected}, but transaction message contains {actual}"
    )]
    BlockhashMismatch { expected: String, actual: String },
}

/// Independently validate an unsigned swap candidate according to strict Phase 3 rules.
///
/// Security bounds:
/// 1. Primary signer is expected local wallet; no other signers allowed.
/// 2. All program IDs are strictly on the native allowlist.
/// 3. Platform fee recipient matches hardcoded native constant CONFIGURED_PLATFORM_TREASURY.
/// 4. Rejects durable nonces, token approvals, authority delegation, and unexpected transfers.
/// 5. Rejects unresolved address lookup tables.
/// 6. Rejects expired quotes (> 60s).
pub fn validate_swap_candidate(
    candidate: &PreparedSwapCandidate,
    expected_signer: &Pubkey,
    fee_config: &FeeConfig,
) -> Result<HumanReadableReviewSummary, ValidationError> {
    let alts = candidate
        .parsed_address_lookup_tables()
        .map_err(ValidationError::InvalidLookupTable)?;
    validate_swap_candidate_with_alts(candidate, expected_signer, fee_config, &alts)
}

/// Fully validates a swap transaction candidate with explicitly provided Address Lookup Table accounts.
pub fn validate_swap_candidate_with_alts(
    candidate: &PreparedSwapCandidate,
    expected_signer: &Pubkey,
    fee_config: &FeeConfig,
    alts: &[AddressLookupTableAccount],
) -> Result<HumanReadableReviewSummary, ValidationError> {
    validate_swap_candidate_with_alts_and_creator_vault(
        candidate,
        expected_signer,
        fee_config,
        alts,
        None,
    )
}

/// Validates a candidate and, for LaunchLab, binds its creator fee vault to pool state
/// independently fetched and decoded from the trusted RPC by the caller. `None` fails closed.
pub fn validate_swap_candidate_with_alts_and_creator_vault(
    candidate: &PreparedSwapCandidate,
    expected_signer: &Pubkey,
    fee_config: &FeeConfig,
    alts: &[AddressLookupTableAccount],
    expected_launchlab_creator_fee_vault: Option<Pubkey>,
) -> Result<HumanReadableReviewSummary, ValidationError> {
    // Reject unsupported routes (OKX router)
    if candidate.selected_route_source == "okx_router" || candidate.selected_route_source == "okx" {
        return Err(ValidationError::InvalidIntent(
            "OKX DEX Router candidates are unsupported in Phase 3. Live candidate preparation and validation are restricted to Pump.fun, PumpSwap, and Jupiter/Raydium routes.".into(),
        ));
    }

    // Enforce configured treasury policy against candidate summary and client config: never trust UI or server fee recipient
    if candidate.summary.platform_fee_recipient != CONFIGURED_PLATFORM_TREASURY.to_string() {
        return Err(ValidationError::FeeRecipientMismatch {
            expected: CONFIGURED_PLATFORM_TREASURY,
            actual: candidate
                .summary
                .platform_fee_recipient
                .parse()
                .unwrap_or_default(),
        });
    }

    if fee_config.fee_wallet != CONFIGURED_PLATFORM_TREASURY {
        return Err(ValidationError::FeeRecipientMismatch {
            expected: CONFIGURED_PLATFORM_TREASURY,
            actual: fee_config.fee_wallet,
        });
    }

    // Independently enforce fee tier rate in basis points against FeeConfig
    let allowed_rate_bps = fee_config.tier.rate_bps();
    if candidate.summary.platform_fee_bps != allowed_rate_bps {
        return Err(ValidationError::FeeAmountMismatch {
            expected: allowed_rate_bps as u64,
            actual: candidate.summary.platform_fee_bps as u64,
        });
    }

    // 1. Check quote freshness
    if candidate.summary.quote_freshness_ms > 60_000 {
        return Err(ValidationError::ExpiredQuote(format!(
            "Quote freshness is {}ms (exceeds 60s threshold)",
            candidate.summary.quote_freshness_ms
        )));
    }

    // 2. Decode serialized transaction bytes
    let tx_bytes = base64::engine::general_purpose::STANDARD
        .decode(&candidate.unsigned_tx_base64)
        .map_err(|e| ValidationError::Base64Decode(e.to_string()))?;

    let tx: VersionedTransaction = bincode::deserialize(&tx_bytes)
        .map_err(|e| ValidationError::TransactionDeserialize(e.to_string()))?;

    let message = &tx.message;

    // Verify candidate.recent_blockhash matches the blockhash in the transaction message
    let message_blockhash = message.recent_blockhash().to_string();
    if candidate.recent_blockhash != message_blockhash {
        return Err(ValidationError::BlockhashMismatch {
            expected: candidate.recent_blockhash.clone(),
            actual: message_blockhash,
        });
    }

    // 3. Resolve Address Lookup Tables (ALTs)
    let is_jupiter = candidate.selected_route_source.starts_with("jupiter")
        || candidate.selected_route_source.starts_with("raydium");
    let is_pumpswap = candidate.selected_route_source == "pumpswap"
        || candidate.selected_route_source == "pumpswap_canonical"
        || candidate.selected_route_source == "pumpswap_amm";
    let is_launchlab = candidate.selected_route_source == "launchlab"
        || candidate.selected_route_source == "raydium_launchlab";
    let mut loaded_writable: Vec<Pubkey> = Vec::new();
    let mut loaded_readonly: Vec<Pubkey> = Vec::new();

    if let VersionedMessage::V0(v0_msg) = message {
        if !v0_msg.address_table_lookups.is_empty() && !is_jupiter {
            return Err(ValidationError::UnknownLookupTable(format!(
                "Transaction uses {} address lookup tables which cannot be independently verified",
                v0_msg.address_table_lookups.len()
            )));
        }

        for lookup in &v0_msg.address_table_lookups {
            let table = alts
                .iter()
                .find(|a| a.key == lookup.account_key)
                .ok_or_else(|| {
                    ValidationError::UnknownLookupTable(format!(
                        "Address lookup table {} not found or not provided for transaction validation",
                        lookup.account_key
                    ))
                })?;

            for &idx in &lookup.writable_indexes {
                let pk = table.addresses.get(idx as usize).ok_or_else(|| {
                    ValidationError::InvalidLookupTable(format!(
                        "Lookup table index {} out of bounds for table {} (len {})",
                        idx,
                        lookup.account_key,
                        table.addresses.len()
                    ))
                })?;
                loaded_writable.push(*pk);
            }

            for &idx in &lookup.readonly_indexes {
                let pk = table.addresses.get(idx as usize).ok_or_else(|| {
                    ValidationError::InvalidLookupTable(format!(
                        "Lookup table index {} out of bounds for table {} (len {})",
                        idx,
                        lookup.account_key,
                        table.addresses.len()
                    ))
                })?;
                loaded_readonly.push(*pk);
            }
        }
    }

    let static_keys = message.static_account_keys();
    if static_keys.is_empty() {
        return Err(ValidationError::SignerMismatch {
            expected: *expected_signer,
            actual: Pubkey::default(),
        });
    }

    // Full account list accessible to compiled instructions:
    // [static_keys, loaded_writable, loaded_readonly]
    let mut all_account_keys =
        Vec::with_capacity(static_keys.len() + loaded_writable.len() + loaded_readonly.len());
    all_account_keys.extend_from_slice(static_keys);
    all_account_keys.extend_from_slice(&loaded_writable);
    all_account_keys.extend_from_slice(&loaded_readonly);

    // 4. Verify primary fee payer and ensure NO other signers exist
    let fee_payer = static_keys[0];
    if fee_payer != *expected_signer {
        return Err(ValidationError::SignerMismatch {
            expected: *expected_signer,
            actual: fee_payer,
        });
    }

    for (idx, key) in static_keys.iter().enumerate() {
        if message.is_signer(idx) && key != expected_signer {
            return Err(ValidationError::UnexpectedSigner(*key));
        }
    }
    if candidate.jito_tip_lamports > 0 {
        let tip_key = candidate
            .jito_tip_recipient
            .as_deref()
            .ok_or_else(|| ValidationError::InvalidIntent("Missing Jito tip recipient".into()))?
            .parse::<Pubkey>()
            .map_err(|e| {
                ValidationError::InvalidIntent(format!("Invalid Jito tip recipient: {e}"))
            })?;
        let ix = static_keys
            .iter()
            .position(|key| *key == tip_key)
            .ok_or_else(|| {
                ValidationError::InvalidIntent(
                    "Jito tip account must be static, not ALT-loaded".into(),
                )
            })?;
        if !message.is_maybe_writable(ix, None) {
            return Err(ValidationError::UnauthorizedWritableAccount(tip_key));
        }
    }

    let is_buy = candidate.input_mint == WSOL_MINT_STR;
    let target_mint = if is_buy {
        candidate.output_mint.parse::<Pubkey>().map_err(|e| {
            ValidationError::InvalidIntent(format!("Invalid candidate output_mint: {}", e))
        })?
    } else {
        candidate.input_mint.parse::<Pubkey>().map_err(|e| {
            ValidationError::InvalidIntent(format!("Invalid candidate input_mint: {}", e))
        })?
    };

    let user_wsol_ata = get_associated_token_address_with_program_id(
        expected_signer,
        &WRAPPED_SOL_MINT,
        &spl_token::id(),
    );

    // Independently calculate allowed platform fee
    let expected_platform_fee = if is_buy {
        match shared_types::fee::compute_fee(candidate.input_amount_atomic, allowed_rate_bps) {
            Ok(f) => f,
            Err(shared_types::fee::FeeError::ZeroFee) => 0,
            Err(e) => {
                return Err(ValidationError::InvalidIntent(format!(
                    "Platform fee computation failed: {}",
                    e
                )));
            }
        }
    } else {
        0u64
    };

    // 5. Enforce writable account rules (privilege escalation prevention and candidate summary consistency)
    let is_forbidden_writable = |key: &Pubkey| -> bool {
        *key == system_program::ID
            || *key == COMPUTE_BUDGET_PROGRAM
            || *key == spl_token::id()
            || *key == protocol_pump::addresses::TOKEN_2022_PROGRAM
            || *key == protocol_pump::addresses::ASSOCIATED_TOKEN_PROGRAM
            || *key == protocol_pump::addresses::PUMP_PROGRAM
            || *key == protocol_pumpswap::addresses::PUMP_AMM_PROGRAM
            || *key == protocol_launchlab::addresses::LAUNCHLAB_PROGRAM
            || *key == crate::allowlist::JUPITER_V6_PROGRAM
            || *key == address_lookup_table_program_id()
            || *key == crate::allowlist::RAYDIUM_AMM_V4_PROGRAM
            || *key == crate::allowlist::RAYDIUM_CLMM_PROGRAM
            || *key == crate::allowlist::RAYDIUM_CPMM_PROGRAM
    };

    let mut actual_writable_keys = Vec::new();
    for (idx, key) in static_keys.iter().enumerate() {
        if message.is_maybe_writable(idx, None) {
            if is_forbidden_writable(key) || *key == target_mint {
                return Err(ValidationError::UnauthorizedWritableAccount(*key));
            }
            if !actual_writable_keys.contains(&key.to_string()) {
                actual_writable_keys.push(key.to_string());
            }
        }
    }
    for key in &loaded_writable {
        if is_forbidden_writable(key) || *key == target_mint {
            return Err(ValidationError::UnauthorizedWritableAccount(*key));
        }
        if !actual_writable_keys.contains(&key.to_string()) {
            actual_writable_keys.push(key.to_string());
        }
    }

    // Verify that every writable account in the message was declared in candidate.summary.writable_accounts
    for writable in &actual_writable_keys {
        if !candidate.summary.writable_accounts.contains(writable) {
            return Err(ValidationError::WritableAccountMismatch(format!(
                "Account {} is writable in transaction message but not declared in candidate summary",
                writable
            )));
        }
    }
    // Verify that every account declared writable in candidate.summary is actually writable
    for declared in &candidate.summary.writable_accounts {
        if !actual_writable_keys.contains(declared) {
            return Err(ValidationError::WritableAccountMismatch(format!(
                "Account {} declared writable in candidate summary but is not writable in transaction message",
                declared
            )));
        }
    }

    // 6. Inspect compiled instructions
    let instructions = match message {
        VersionedMessage::Legacy(m) => &m.instructions,
        VersionedMessage::V0(m) => &m.instructions,
    };

    let resolve_acc = |acc_idx: u8| -> Result<Pubkey, ValidationError> {
        all_account_keys
            .get(acc_idx as usize)
            .copied()
            .ok_or_else(|| {
                ValidationError::DangerousInstruction(format!(
                    "Instruction references account index {} which is out of bounds (total accounts: {})",
                    acc_idx,
                    all_account_keys.len()
                ))
            })
    };

    let ctx = ValidationContext {
        candidate,
        expected_signer,
        target_mint,
        user_wsol_ata,
        is_buy,
        is_jupiter,
        is_pumpswap,
        is_launchlab,
        allowed_rate_bps,
        expected_launchlab_creator_fee_vault,
    };
    let mut st = ValidationState {
        cu_limit: 200_000,
        priority_fee: 0,
        expected_platform_fee,
        ..Default::default()
    };

    for (ix_idx, ix) in instructions.iter().enumerate() {
        let program_id = resolve_acc(ix.program_id_index)?;
        if !is_program_allowed(&program_id) {
            return Err(ValidationError::ForbiddenProgram(program_id));
        }
        system_spl::validate_system_spl_ix(&ctx, &mut st, ix_idx, ix, program_id, &resolve_acc)?;

        if program_id == protocol_pump::addresses::PUMP_PROGRAM {
            pump::validate_pump_ix(&ctx, &mut st, ix_idx, ix, &resolve_acc)?;
        } else if program_id == protocol_pumpswap::addresses::PUMP_AMM_PROGRAM {
            pumpswap::validate_pumpswap_ix(&ctx, &mut st, ix_idx, ix, &resolve_acc)?;
        } else if program_id == protocol_launchlab::addresses::LAUNCHLAB_PROGRAM {
            launchlab::validate_launchlab_ix(&ctx, &mut st, ix_idx, ix, &resolve_acc)?;
        } else if program_id == crate::allowlist::JUPITER_V6_PROGRAM {
            jupiter::validate_jupiter_ix(&ctx, &mut st, ix_idx, ix, &resolve_acc)?;
        }
    }

    post_checks::finalize_and_build_summary(&ctx, &st, st.fee_amount, st.fee_transfer_found)
}
