use protocol_pump::addresses::WRAPPED_SOL_MINT;
use solana_sdk::instruction::CompiledInstruction;
use solana_sdk::pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;

use super::{
    JUPITER_ROUTE_DISCRIMINATOR, JUPITER_ROUTE_V2_DISCRIMINATOR,
    JUPITER_ROUTE_V2_WITH_TOKEN_LEDGER_DISCRIMINATOR,
    JUPITER_ROUTE_WITH_TOKEN_LEDGER_DISCRIMINATOR,
    JUPITER_SHARED_ACCOUNTS_ROUTE_DISCRIMINATOR,
    JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR,
    JUPITER_SHARED_ACCOUNTS_ROUTE_V2_WITH_TOKEN_LEDGER_DISCRIMINATOR,
    JUPITER_SHARED_ACCOUNTS_ROUTE_WITH_TOKEN_LEDGER_DISCRIMINATOR,
    ValidationContext, ValidationError, ValidationState,
};

pub(super) fn validate_jupiter_ix(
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

            if ix.data.len() < 26 {
                return Err(ValidationError::DangerousInstruction(
                    "Jupiter instruction data is too short to encode route arguments".into(),
                ));
            }

            let disc: [u8; 8] = ix.data[0..8].try_into().unwrap_or_default();
            let is_shared_accounts_v1 = disc == JUPITER_SHARED_ACCOUNTS_ROUTE_DISCRIMINATOR
                || disc == JUPITER_SHARED_ACCOUNTS_ROUTE_WITH_TOKEN_LEDGER_DISCRIMINATOR;
            let is_direct_route_v1 = disc == JUPITER_ROUTE_DISCRIMINATOR
                || disc == JUPITER_ROUTE_WITH_TOKEN_LEDGER_DISCRIMINATOR;
            let is_shared_accounts_v2 = disc == JUPITER_SHARED_ACCOUNTS_ROUTE_V2_DISCRIMINATOR
                || disc == JUPITER_SHARED_ACCOUNTS_ROUTE_V2_WITH_TOKEN_LEDGER_DISCRIMINATOR;
            let is_direct_route_v2 = disc == JUPITER_ROUTE_V2_DISCRIMINATOR
                || disc == JUPITER_ROUTE_V2_WITH_TOKEN_LEDGER_DISCRIMINATOR;

            if !is_shared_accounts_v1
                && !is_direct_route_v1
                && !is_shared_accounts_v2
                && !is_direct_route_v2
            {
                return Err(ValidationError::DangerousInstruction(
                    "Unrecognized Jupiter instruction discriminator".into(),
                ));
            }

            let (
                token_prog,
                authority,
                user_source,
                user_dest,
                in_amount,
                quoted_out_amount,
                ix_slippage_bps,
            ) = if is_shared_accounts_v2 {
                if ix.accounts.len() < 6 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter shared accounts route v2 instruction has insufficient accounts (minimum 6 required)".into(),
                    ));
                }
                if ix.data.len() < 27 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter shared accounts route v2 instruction data is too short".into(),
                    ));
                }
                let token_prog = if ix.accounts.len() > 8 {
                    resolve_acc(ix.accounts[8])?
                } else {
                    spl_token::id()
                };
                let authority = resolve_acc(ix.accounts[1])?;
                let user_source = resolve_acc(ix.accounts[2])?;
                let user_dest = resolve_acc(ix.accounts[5])?;
                let in_amount = u64::from_le_bytes(ix.data[9..17].try_into().unwrap_or_default());
                let quoted_out_amount =
                    u64::from_le_bytes(ix.data[17..25].try_into().unwrap_or_default());
                let ix_slippage_bps =
                    u16::from_le_bytes(ix.data[25..27].try_into().unwrap_or_default());
                (
                    token_prog,
                    authority,
                    user_source,
                    user_dest,
                    in_amount,
                    quoted_out_amount,
                    ix_slippage_bps,
                )
            } else if is_direct_route_v2 {
                if ix.accounts.len() < 3 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter route v2 instruction has insufficient accounts (minimum 3 required)".into(),
                    ));
                }
                if ix.data.len() < 26 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter route v2 instruction data is too short".into(),
                    ));
                }
                let token_prog = if ix.accounts.len() > 5 {
                    resolve_acc(ix.accounts[5])?
                } else {
                    spl_token::id()
                };
                let authority = resolve_acc(ix.accounts[0])?;
                let user_source = resolve_acc(ix.accounts[1])?;
                let user_dest = resolve_acc(ix.accounts[2])?;
                let in_amount = u64::from_le_bytes(ix.data[8..16].try_into().unwrap_or_default());
                let quoted_out_amount =
                    u64::from_le_bytes(ix.data[16..24].try_into().unwrap_or_default());
                let ix_slippage_bps =
                    u16::from_le_bytes(ix.data[24..26].try_into().unwrap_or_default());
                (
                    token_prog,
                    authority,
                    user_source,
                    user_dest,
                    in_amount,
                    quoted_out_amount,
                    ix_slippage_bps,
                )
            } else if is_shared_accounts_v1 {
                if ix.accounts.len() < 7 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter shared accounts route instruction has insufficient accounts (minimum 7 required)".into(),
                    ));
                }
                let len = ix.data.len();
                if len < 27 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter instruction data is too short to encode route arguments".into(),
                    ));
                }
                let in_amount =
                    u64::from_le_bytes(ix.data[len - 19..len - 11].try_into().unwrap_or_default());
                let quoted_out_amount =
                    u64::from_le_bytes(ix.data[len - 11..len - 3].try_into().unwrap_or_default());
                let ix_slippage_bps =
                    u16::from_le_bytes(ix.data[len - 3..len - 1].try_into().unwrap_or_default());
                (
                    resolve_acc(ix.accounts[0])?,
                    resolve_acc(ix.accounts[2])?,
                    resolve_acc(ix.accounts[3])?,
                    resolve_acc(ix.accounts[6])?,
                    in_amount,
                    quoted_out_amount,
                    ix_slippage_bps,
                )
            } else {
                if ix.accounts.len() < 4 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter route instruction has insufficient accounts (minimum 4 required)"
                            .into(),
                    ));
                }
                let len = ix.data.len();
                if len < 27 {
                    return Err(ValidationError::DangerousInstruction(
                        "Jupiter instruction data is too short to encode route arguments".into(),
                    ));
                }
                let in_amount =
                    u64::from_le_bytes(ix.data[len - 19..len - 11].try_into().unwrap_or_default());
                let quoted_out_amount =
                    u64::from_le_bytes(ix.data[len - 11..len - 3].try_into().unwrap_or_default());
                let ix_slippage_bps =
                    u16::from_le_bytes(ix.data[len - 3..len - 1].try_into().unwrap_or_default());
                (
                    resolve_acc(ix.accounts[0])?,
                    resolve_acc(ix.accounts[1])?,
                    resolve_acc(ix.accounts[2])?,
                    resolve_acc(ix.accounts[3])?,
                    in_amount,
                    quoted_out_amount,
                    ix_slippage_bps,
                )
            };

            if token_prog != spl_token::id()
                && token_prog != protocol_pump::addresses::TOKEN_2022_PROGRAM
            {
                return Err(ValidationError::ForbiddenProgram(token_prog));
            }

            if authority != *ctx.expected_signer {
                return Err(ValidationError::SignerMismatch {
                    expected: *ctx.expected_signer,
                    actual: authority,
                });
            }

            let expected_user_wsol_ata = get_associated_token_address_with_program_id(
                ctx.expected_signer,
                &WRAPPED_SOL_MINT,
                &spl_token::id(),
            );

            let expected_user_target_ata_spl = get_associated_token_address_with_program_id(
                ctx.expected_signer,
                &ctx.target_mint,
                &spl_token::id(),
            );
            let expected_user_target_ata_t22 = get_associated_token_address_with_program_id(
                ctx.expected_signer,
                &ctx.target_mint,
                &protocol_pump::addresses::TOKEN_2022_PROGRAM,
            );

            if ctx.is_buy {
                if user_source != expected_user_wsol_ata {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "Jupiter buy instruction user source token account {} does not match user WSOL ATA {}",
                        user_source, expected_user_wsol_ata
                    )));
                }
                if user_dest != expected_user_target_ata_spl
                    && user_dest != expected_user_target_ata_t22
                {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "Jupiter buy instruction user destination token account {} does not match user token ATA {}",
                        user_dest, expected_user_target_ata_spl
                    )));
                }
            } else {
                if user_source != expected_user_target_ata_spl
                    && user_source != expected_user_target_ata_t22
                {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "Jupiter sell instruction user source token account {} does not match user token ATA {}",
                        user_source, expected_user_target_ata_spl
                    )));
                }
                if user_dest != expected_user_wsol_ata {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "Jupiter sell instruction user destination token account {} does not match user WSOL ATA {}",
                        user_dest, expected_user_wsol_ata
                    )));
                }
            }

            if ix_slippage_bps > ctx.candidate.slippage_bps {
                return Err(ValidationError::InvalidIntent(format!(
                    "Jupiter instruction slippage tolerance {} bps exceeds ctx.candidate slippage {} bps",
                    ix_slippage_bps, ctx.candidate.slippage_bps
                )));
            }

            let enforced_min_out = if ix_slippage_bps >= 10_000 {
                0u64
            } else {
                ((quoted_out_amount as u128 * (10_000u128 - ix_slippage_bps as u128)) / 10_000u128)
                    as u64
            };

            if ctx.is_buy {
                if in_amount > ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: in_amount,
                    });
                }
                let expected_swap_in = ctx.candidate
                    .input_amount_atomic
                    .saturating_sub(st.expected_platform_fee);
                if in_amount != expected_swap_in {
                    return Err(ValidationError::InvalidIntent(format!(
                        "Jupiter buy instruction in_amount {} does not match net swap input {} (gross {} - fee {})",
                        in_amount,
                        expected_swap_in,
                        ctx.candidate.input_amount_atomic,
                        st.expected_platform_fee
                    )));
                }
                if enforced_min_out.saturating_add(1) < ctx.candidate.minimum_output_atomic {
                    return Err(ValidationError::OutputTooLow {
                        min_out: ctx.candidate.minimum_output_atomic,
                        actual: enforced_min_out,
                    });
                }
            } else {
                if in_amount != ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: in_amount,
                    });
                }

                let sell_fee =
                    match shared_types::fee::compute_fee(enforced_min_out, ctx.allowed_rate_bps) {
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

                let required_gross_min_out = ctx.candidate
                    .minimum_output_atomic
                    .checked_add(st.expected_platform_fee)
                    .ok_or_else(|| {
                        ValidationError::InvalidIntent(
                            "Overflow in required gross minimum output calculation".into(),
                        )
                    })?;

                if enforced_min_out.saturating_add(1) < required_gross_min_out {
                    return Err(ValidationError::OutputTooLow {
                        min_out: required_gross_min_out,
                        actual: enforced_min_out,
                    });
                }
            }
    Ok(())
}
