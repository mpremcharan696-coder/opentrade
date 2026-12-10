use protocol_pump::addresses::WRAPPED_SOL_MINT;
use solana_sdk::instruction::CompiledInstruction;
use solana_sdk::pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;

use super::{ValidationContext, ValidationError, ValidationState};

pub(super) fn validate_pumpswap_ix(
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
                    "PumpSwap AMM instruction data is too short".into(),
                ));
            }

            let disc: [u8; 8] = ix.data[0..8].try_into().unwrap_or_default();
            if disc == protocol_pumpswap::instructions::PUMPSWAP_BUY_DISCRIMINATOR {
                if !ctx.is_buy {
                    return Err(ValidationError::InvalidIntent(
                        "Expected sell trade, but transaction contains PumpSwap buy instruction"
                            .into(),
                    ));
                }

                if ix.accounts.len() < 13 {
                    return Err(ValidationError::DangerousInstruction(
                        "PumpSwap buy instruction has insufficient accounts (minimum 13 required)"
                            .into(),
                    ));
                }

                let amm_pool = resolve_acc(ix.accounts[0])?;
                if let Some(ref expected_pool_str) = ctx.candidate.pool_address {
                    if let Ok(expected_pool) = expected_pool_str.parse::<Pubkey>() {
                        if amm_pool != expected_pool {
                            return Err(ValidationError::DangerousInstruction(format!(
                                "PumpSwap buy pool account {} does not match expected ctx.candidate pool {}",
                                amm_pool, expected_pool
                            )));
                        }
                    }
                }

                let amm_user = resolve_acc(ix.accounts[1])?;
                if amm_user != *ctx.expected_signer {
                    return Err(ValidationError::SignerMismatch {
                        expected: *ctx.expected_signer,
                        actual: amm_user,
                    });
                }

                let amm_base_mint = resolve_acc(ix.accounts[3])?;
                if amm_base_mint != ctx.target_mint {
                    return Err(ValidationError::MintMismatch {
                        expected: ctx.target_mint,
                        actual: amm_base_mint,
                    });
                }

                let amm_quote_mint = resolve_acc(ix.accounts[4])?;
                if amm_quote_mint != WRAPPED_SOL_MINT {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "PumpSwap buy quote mint {} does not match expected WSOL mint {}",
                        amm_quote_mint, WRAPPED_SOL_MINT
                    )));
                }

                let amm_user_base_ata = resolve_acc(ix.accounts[5])?;
                let amm_user_quote_ata = resolve_acc(ix.accounts[6])?;
                let amm_base_program = resolve_acc(ix.accounts[11])?;
                let amm_quote_program = resolve_acc(ix.accounts[12])?;

                if amm_base_program != spl_token::id()
                    && amm_base_program != protocol_pump::addresses::TOKEN_2022_PROGRAM
                {
                    return Err(ValidationError::ForbiddenProgram(amm_base_program));
                }
                if amm_quote_program != spl_token::id()
                    && amm_quote_program != protocol_pump::addresses::TOKEN_2022_PROGRAM
                {
                    return Err(ValidationError::ForbiddenProgram(amm_quote_program));
                }

                let expected_base_ata = get_associated_token_address_with_program_id(
                    ctx.expected_signer,
                    &ctx.target_mint,
                    &amm_base_program,
                );
                if amm_user_base_ata != expected_base_ata {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "PumpSwap buy user base destination token account {} does not match expected user ATA {}",
                        amm_user_base_ata, expected_base_ata
                    )));
                }

                let expected_quote_ata = get_associated_token_address_with_program_id(
                    ctx.expected_signer,
                    &WRAPPED_SOL_MINT,
                    &amm_quote_program,
                );
                if amm_user_quote_ata != expected_quote_ata {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "PumpSwap buy user quote account {} does not match expected WSOL ATA {}",
                        amm_user_quote_ata, expected_quote_ata
                    )));
                }

                let base_amount_out =
                    u64::from_le_bytes(ix.data[8..16].try_into().unwrap_or_default());
                let max_quote_in =
                    u64::from_le_bytes(ix.data[16..24].try_into().unwrap_or_default());

                if base_amount_out < ctx.candidate.minimum_output_atomic {
                    return Err(ValidationError::OutputTooLow {
                        min_out: ctx.candidate.minimum_output_atomic,
                        actual: base_amount_out,
                    });
                }
                if max_quote_in > ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: max_quote_in,
                    });
                }
            } else if disc == protocol_pumpswap::instructions::PUMPSWAP_SELL_DISCRIMINATOR {
                if ctx.is_buy {
                    return Err(ValidationError::InvalidIntent(
                        "Expected buy trade, but transaction contains PumpSwap sell instruction"
                            .into(),
                    ));
                }

                if ix.accounts.len() < 13 {
                    return Err(ValidationError::DangerousInstruction(
                        "PumpSwap sell instruction has insufficient accounts (minimum 13 required)"
                            .into(),
                    ));
                }

                let amm_pool = resolve_acc(ix.accounts[0])?;
                if let Some(ref expected_pool_str) = ctx.candidate.pool_address {
                    if let Ok(expected_pool) = expected_pool_str.parse::<Pubkey>() {
                        if amm_pool != expected_pool {
                            return Err(ValidationError::DangerousInstruction(format!(
                                "PumpSwap sell pool account {} does not match expected ctx.candidate pool {}",
                                amm_pool, expected_pool
                            )));
                        }
                    }
                }

                let amm_user = resolve_acc(ix.accounts[1])?;
                if amm_user != *ctx.expected_signer {
                    return Err(ValidationError::SignerMismatch {
                        expected: *ctx.expected_signer,
                        actual: amm_user,
                    });
                }

                let amm_base_mint = resolve_acc(ix.accounts[3])?;
                if amm_base_mint != ctx.target_mint {
                    return Err(ValidationError::MintMismatch {
                        expected: ctx.target_mint,
                        actual: amm_base_mint,
                    });
                }

                let amm_quote_mint = resolve_acc(ix.accounts[4])?;
                let amm_user_base_ata = resolve_acc(ix.accounts[5])?;
                let amm_user_quote_ata = resolve_acc(ix.accounts[6])?;
                let amm_base_program = resolve_acc(ix.accounts[11])?;
                let amm_quote_program = resolve_acc(ix.accounts[12])?;

                if amm_base_program != spl_token::id()
                    && amm_base_program != protocol_pump::addresses::TOKEN_2022_PROGRAM
                {
                    return Err(ValidationError::ForbiddenProgram(amm_base_program));
                }
                if amm_quote_program != spl_token::id()
                    && amm_quote_program != protocol_pump::addresses::TOKEN_2022_PROGRAM
                {
                    return Err(ValidationError::ForbiddenProgram(amm_quote_program));
                }

                let expected_base_ata = get_associated_token_address_with_program_id(
                    ctx.expected_signer,
                    &ctx.target_mint,
                    &amm_base_program,
                );
                if amm_user_base_ata != expected_base_ata {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "PumpSwap sell user base token account {} does not match expected user ATA {}",
                        amm_user_base_ata, expected_base_ata
                    )));
                }

                if amm_quote_mint == WRAPPED_SOL_MINT {
                    let expected_quote_ata = get_associated_token_address_with_program_id(
                        ctx.expected_signer,
                        &WRAPPED_SOL_MINT,
                        &amm_quote_program,
                    );
                    if amm_user_quote_ata != expected_quote_ata {
                        return Err(ValidationError::DangerousInstruction(format!(
                            "PumpSwap sell user quote account {} does not match expected WSOL ATA {}",
                            amm_user_quote_ata, expected_quote_ata
                        )));
                    }
                }
                st.pumpswap_sell_user_quote_ata = Some(amm_user_quote_ata);

                let tokens_in = u64::from_le_bytes(ix.data[8..16].try_into().unwrap_or_default());
                let min_quote_out =
                    u64::from_le_bytes(ix.data[16..24].try_into().unwrap_or_default());

                if tokens_in != ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: tokens_in,
                    });
                }

                // Independently calculate allowed platform fee from the trade's gross quote output bound
                let sell_fee = match shared_types::fee::compute_fee(min_quote_out, ctx.allowed_rate_bps)
                {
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

                if min_quote_out < required_gross_min_out {
                    return Err(ValidationError::OutputTooLow {
                        min_out: required_gross_min_out,
                        actual: min_quote_out,
                    });
                }
            } else {
                return Err(ValidationError::DangerousInstruction(
                    "Unrecognized PumpSwap AMM instruction discriminator".into(),
                ));
            }
    Ok(())
}
