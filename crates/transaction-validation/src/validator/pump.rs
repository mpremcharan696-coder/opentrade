use solana_sdk::instruction::CompiledInstruction;
use solana_sdk::pubkey::Pubkey;

use super::{ValidationContext, ValidationError, ValidationState};

pub(super) fn validate_pump_ix(
    ctx: &ValidationContext<'_>,
    st: &mut ValidationState,
    ix_idx: usize,
    ix: &CompiledInstruction,
    resolve_acc: &dyn Fn(u8) -> Result<Pubkey, ValidationError>,
) -> Result<(), ValidationError> {
            if st.trade_instruction_found {
                return Err(ValidationError::DangerousInstruction(
                    "Duplicate trade instruction detected in transaction ctx.candidate".into(),
                ));
            }
            st.trade_instruction_found = true;
            st.trade_ix_idx = Some(ix_idx);
            let mut has_mint = false;
            for &idx in &ix.accounts {
                if resolve_acc(idx)? == ctx.target_mint {
                    has_mint = true;
                    break;
                }
            }
            if !has_mint {
                return Err(ValidationError::MintMismatch {
                    expected: ctx.target_mint,
                    actual: Pubkey::default(),
                });
            }

            if ix.data.len() < 24 {
                return Err(ValidationError::DangerousInstruction(
                    "Pump.fun instruction data is too short".into(),
                ));
            }

            let disc: [u8; 8] = ix.data[0..8].try_into().unwrap_or_default();
            if disc == protocol_pump::instructions::BUY_DISCRIMINATOR
                || disc == protocol_pump::instructions::BUY_V2_DISCRIMINATOR
            {
                if !ctx.is_buy {
                    return Err(ValidationError::InvalidIntent(
                        "Expected sell trade, but transaction contains Pump.fun buy instruction"
                            .into(),
                    ));
                }
                let tokens_out = u64::from_le_bytes(ix.data[8..16].try_into().unwrap_or_default());
                let max_sol_cost =
                    u64::from_le_bytes(ix.data[16..24].try_into().unwrap_or_default());

                if tokens_out < ctx.candidate.minimum_output_atomic {
                    return Err(ValidationError::OutputTooLow {
                        min_out: ctx.candidate.minimum_output_atomic,
                        actual: tokens_out,
                    });
                }
                if max_sol_cost > ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: max_sol_cost,
                    });
                }
            } else if disc == protocol_pump::instructions::SELL_DISCRIMINATOR
                || disc == protocol_pump::instructions::SELL_V2_DISCRIMINATOR
            {
                if ctx.is_buy {
                    return Err(ValidationError::InvalidIntent(
                        "Expected buy trade, but transaction contains Pump.fun sell instruction"
                            .into(),
                    ));
                }
                let tokens_in = u64::from_le_bytes(ix.data[8..16].try_into().unwrap_or_default());
                let min_sol_out =
                    u64::from_le_bytes(ix.data[16..24].try_into().unwrap_or_default());

                if tokens_in != ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: tokens_in,
                    });
                }

                // Independently calculate allowed platform fee from the trade's gross SOL output bound
                let sell_fee = match shared_types::fee::compute_fee(min_sol_out, ctx.allowed_rate_bps) {
                    Ok(f) => f,
                    Err(shared_types::fee::FeeError::ZeroFee) => 0,
                    Err(e) => {
                        return Err(ValidationError::InvalidIntent(format!(
                            "Platform fee computation failed: {}",
                            e
                        )));
                    }
                };
                st.expected_platform_fee = sell_fee;

                // In a sell, trade proceeds must fund BOTH the promised net minimum output AND the independently calculated platform fee,
                // ensuring the fee transfer can never be supplemented by SOL already in the wallet.
                let required_gross_min_out = ctx.candidate
                    .minimum_output_atomic
                    .checked_add(st.expected_platform_fee)
                    .ok_or_else(|| {
                        ValidationError::InvalidIntent(
                            "Overflow in required gross minimum output calculation".into(),
                        )
                    })?;

                if min_sol_out < required_gross_min_out {
                    return Err(ValidationError::OutputTooLow {
                        min_out: required_gross_min_out,
                        actual: min_sol_out,
                    });
                }
            } else {
                return Err(ValidationError::DangerousInstruction(
                    "Unrecognized Pump.fun instruction discriminator".into(),
                ));
            }
    Ok(())
}
