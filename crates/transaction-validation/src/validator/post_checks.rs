use solana_sdk::pubkey::Pubkey;

use shared_types::fee::CONFIGURED_PLATFORM_TREASURY;
use shared_types::swap::HumanReadableReviewSummary;

use super::{ValidationContext, ValidationError, ValidationState, WSOL_MINT_STR};

pub(super) fn finalize_and_build_summary(
    ctx: &ValidationContext<'_>,
    st: &ValidationState,
    fee_amount: u64,
    fee_transfer_found: bool,
) -> Result<HumanReadableReviewSummary, ValidationError> {
    let candidate = ctx.candidate;
    let user_wsol_ata = ctx.user_wsol_ata;
    let is_buy = ctx.is_buy;
    let is_jupiter = ctx.is_jupiter;
    let is_pumpswap = ctx.is_pumpswap;
    let is_launchlab = ctx.is_launchlab;
    let cu_limit = st.cu_limit;
    let priority_fee = st.priority_fee;
    let expected_platform_fee = st.expected_platform_fee;
    let fee_transfer_ix_idx = st.fee_transfer_ix_idx;
    let trade_instruction_found = st.trade_instruction_found;
    let trade_ix_idx = st.trade_ix_idx;
    let wsol_unwrap_ix_idx = st.wsol_unwrap_ix_idx;
    let closed_wsol_account = st.closed_wsol_account;
    let pumpswap_sell_user_quote_ata = st.pumpswap_sell_user_quote_ata;
    let wsol_wrap_lamports = st.wsol_wrap_lamports;
    let wsol_wrap_transfer_ix_idx = st.wsol_wrap_transfer_ix_idx;
    let wsol_sync_native_ix_idx = st.wsol_sync_native_ix_idx;
    let launchlab_buy_amount_in = st.launchlab_buy_amount_in;

    if !trade_instruction_found {
        return Err(ValidationError::MissingTradeInstruction);
    }
    if candidate.jito_tip_lamports > 0 {
        if candidate.jito_tip_lamports < 1_000
            || candidate.jito_tip_recipient.is_none()
            || !st.jito_tip_found
            || st.jito_tip_amount != candidate.jito_tip_lamports
        {
            return Err(ValidationError::FeeAmountMismatch {
                expected: candidate.jito_tip_lamports.max(1_000),
                actual: st.jito_tip_amount,
            });
        }
        if let (Some(tip), Some(trade)) = (st.jito_tip_ix_idx, st.trade_ix_idx) {
            if tip <= trade {
                return Err(ValidationError::InstructionOrderingViolation(
                    "Jito tip must follow the swap".into(),
                ));
            }
        }
        if let (Some(tip), Some(fee)) = (st.jito_tip_ix_idx, st.fee_transfer_ix_idx) {
            if tip <= fee {
                return Err(ValidationError::InstructionOrderingViolation(
                    "Jito tip must follow platform fee".into(),
                ));
            }
        }
    } else if candidate.jito_tip_recipient.is_some() || st.jito_tip_found {
        return Err(ValidationError::DangerousInstruction(
            "Unexpected Jito tip in a no-tip candidate".into(),
        ));
    }

    // Independently enforce fee amount: candidate summary fee and instruction transfer must both match expected_platform_fee
    if candidate.summary.platform_fee_atomic != expected_platform_fee {
        return Err(ValidationError::FeeAmountMismatch {
            expected: expected_platform_fee,
            actual: candidate.summary.platform_fee_atomic,
        });
    }

    if fee_amount != expected_platform_fee {
        return Err(ValidationError::FeeAmountMismatch {
            expected: expected_platform_fee,
            actual: fee_amount,
        });
    }

    if !fee_transfer_found && expected_platform_fee > 0 {
        return Err(ValidationError::FeeRecipientMismatch {
            expected: CONFIGURED_PLATFORM_TREASURY,
            actual: Pubkey::default(),
        });
    }

    if fee_transfer_found && expected_platform_fee == 0 {
        return Err(ValidationError::DangerousInstruction(
            "Unexpected fee transfer instruction when candidate platform fee is 0".into(),
        ));
    }

    // For sells: ensure swap sell instruction executes before the platform fee transfer,
    // establishing that fee is deducted directly from trade proceeds.
    if !is_buy {
        if let (Some(t_idx), Some(f_idx)) = (trade_ix_idx, fee_transfer_ix_idx) {
            if f_idx < t_idx {
                return Err(ValidationError::InstructionOrderingViolation(format!(
                    "Sell transaction orders fee transfer (instruction {}) before trade execution (instruction {}). Fee must be deducted from swap proceeds after the sell completes.",
                    f_idx, t_idx
                )));
            }
        }

        // For SOL-quoted PumpSwap/LaunchLab sells: verify that WSOL proceeds are unwrapped to user wallet before fee deduction
        if (is_pumpswap || is_launchlab) && candidate.output_mint == WSOL_MINT_STR {
            let u_idx = wsol_unwrap_ix_idx.ok_or_else(|| {
                ValidationError::InstructionOrderingViolation(
                    "PumpSwap sell outputs wrapped SOL (WSOL). A close_account instruction is required to unwrap WSOL proceeds to native SOL before platform fee transfer.".into()
                )
            })?;
            if let Some(t_idx) = trade_ix_idx {
                if u_idx < t_idx {
                    return Err(ValidationError::InstructionOrderingViolation(format!(
                        "WSOL unwrap (instruction {}) occurs before trade execution (instruction {}). Proceeds must be unwrapped after swap completes.",
                        u_idx, t_idx
                    )));
                }
            }
            if let Some(f_idx) = fee_transfer_ix_idx {
                if f_idx < u_idx {
                    return Err(ValidationError::InstructionOrderingViolation(format!(
                        "Fee transfer (instruction {}) occurs before WSOL proceeds are unwrapped (instruction {}). Platform fee must be deducted from unwrapped proceeds.",
                        f_idx, u_idx
                    )));
                }
            }

            // Confirm that the account closed in unwrap is the exact user_quote_ata from the PumpSwap AMM sell instruction
            if let (Some(closed_acc), Some(amm_quote_ata)) =
                (closed_wsol_account, pumpswap_sell_user_quote_ata)
            {
                if closed_acc != amm_quote_ata {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "Token CloseAccount target {} does not match PumpSwap AMM user quote account {}",
                        closed_acc, amm_quote_ata
                    )));
                }
            }
        }
    } else {
        // For SOL-quoted buys: if WSOL unwrap is present (PumpSwap, LaunchLab, or Jupiter), verify it occurs after trade execution and targets user WSOL ATA
        if (is_pumpswap || is_launchlab || is_jupiter) && candidate.input_mint == WSOL_MINT_STR {
            if is_launchlab {
                let expected_swap_in = candidate
                    .input_amount_atomic
                    .saturating_sub(expected_platform_fee);
                let ll_amount_in = launchlab_buy_amount_in
                    .ok_or_else(|| ValidationError::MissingTradeInstruction)?;
                let wrapped = wsol_wrap_lamports.ok_or_else(|| {
                    ValidationError::UnexpectedSystemTransfer(
                        "LaunchLab buy must wrap exact SOL input into user WSOL ATA".into(),
                    )
                })?;
                if wrapped != ll_amount_in || wrapped != expected_swap_in {
                    return Err(ValidationError::UnexpectedSystemTransfer(format!(
                        "LaunchLab WSOL wrap amount ({}) must equal swap input after platform fee ({}) and instruction amount_in ({})",
                        wrapped, expected_swap_in, ll_amount_in
                    )));
                }
                let transfer_idx = wsol_wrap_transfer_ix_idx.ok_or_else(|| {
                    ValidationError::UnexpectedSystemTransfer(
                        "LaunchLab buy is missing its WSOL funding transfer".into(),
                    )
                })?;
                let sync_idx = wsol_sync_native_ix_idx.ok_or_else(|| {
                    ValidationError::DangerousInstruction(
                        "LaunchLab buy must SyncNative after funding the WSOL ATA".into(),
                    )
                })?;
                let trade_idx = trade_ix_idx.ok_or(ValidationError::MissingTradeInstruction)?;
                if !(transfer_idx < sync_idx && sync_idx < trade_idx) {
                    return Err(ValidationError::InstructionOrderingViolation(
                        "LaunchLab buy must transfer SOL to the WSOL ATA, SyncNative, then execute the swap".into(),
                    ));
                }
            }
            if let Some(u_idx) = wsol_unwrap_ix_idx {
                if let Some(t_idx) = trade_ix_idx {
                    if u_idx < t_idx {
                        return Err(ValidationError::InstructionOrderingViolation(format!(
                            "WSOL unwrap (instruction {}) occurs before trade execution (instruction {}). Leftover WSOL must be unwrapped after swap completes.",
                            u_idx, t_idx
                        )));
                    }
                }
                if let Some(closed_acc) = closed_wsol_account {
                    if closed_acc != user_wsol_ata {
                        return Err(ValidationError::DangerousInstruction(format!(
                            "Token CloseAccount target {} does not match user WSOL ATA {}",
                            closed_acc, user_wsol_ata
                        )));
                    }
                }
            }
        }
    }

    if !is_pumpswap && !is_launchlab && !is_jupiter && wsol_unwrap_ix_idx.is_some() {
        return Err(ValidationError::DangerousInstruction(
            "Token CloseAccount instruction is only permitted for PumpSwap, LaunchLab, and Jupiter WSOL trades".into(),
        ));
    }

    let is_buy = candidate.input_mint == WSOL_MINT_STR;
    let input_display = if is_buy {
        format!("{:.4} SOL", candidate.input_amount_atomic as f64 / 1e9)
    } else {
        format!("{:.2} Tokens", candidate.input_amount_atomic as f64 / 1e6)
    };

    let estimated_output_display = if is_buy {
        format!(
            "{:.2} Tokens",
            candidate.estimated_output_atomic as f64 / 1e6
        )
    } else {
        format!("{:.6} SOL", candidate.estimated_output_atomic as f64 / 1e9)
    };

    let minimum_output_display = if is_buy {
        format!("{:.2} Tokens", candidate.minimum_output_atomic as f64 / 1e6)
    } else {
        format!("{:.6} SOL", candidate.minimum_output_atomic as f64 / 1e9)
    };

    Ok(HumanReadableReviewSummary {
        venue: candidate.venue.clone(),
        side: if is_buy {
            "Buy".to_string()
        } else {
            "Sell".to_string()
        },
        input_display,
        estimated_output_display,
        minimum_output_display,
        slippage_display: format!("{:.1}%", candidate.slippage_bps as f64 / 100.0),
        platform_fee_display: format!("{:.6} SOL", fee_amount as f64 / 1e9),
        venue_fee_display: candidate
            .summary
            .venue_fee_atomic
            .map(|v| format!("{} atomic (quote-reported)", v))
            .unwrap_or_else(|| "Included in quote / not reported".to_string()),
        jito_tip_display: format!(
            "{:.9} SOL ({} lamports)",
            candidate.jito_tip_lamports as f64 / 1e9,
            candidate.jito_tip_lamports
        ),
        platform_fee_recipient_verified: true,
        priority_fee_display: format!("{} CU @ {} Âµ-lamports", cu_limit, priority_fee),
        rent_cost_display: format!(
            "{:.6} SOL",
            candidate.summary.estimated_rent_lamports as f64 / 1e9
        ),
        total_sol_estimated_display: format!(
            "{:.6} SOL",
            candidate.summary.total_sol_required_atomic as f64 / 1e9
        ),
        transaction_size_bytes: candidate.summary.tx_byte_size,
        quote_age_seconds: (candidate.summary.quote_freshness_ms / 1000) as u64,
        authorization_status: "Verified & Simulated (Signing & Broadcast Disabled in Phase 3)"
            .to_string(),
    })
}
