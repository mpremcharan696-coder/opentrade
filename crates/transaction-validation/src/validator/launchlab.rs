use protocol_pump::addresses::WRAPPED_SOL_MINT;
use shared_types::fee::CONFIGURED_PLATFORM_TREASURY;
use solana_sdk::instruction::CompiledInstruction;
use solana_sdk::pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;

use super::{is_forbidden_writable, ValidationContext, ValidationError, ValidationState};

pub(super) fn validate_launchlab_ix(
    ctx: &ValidationContext<'_>,
    st: &mut ValidationState,
    ix_idx: usize,
    ix: &CompiledInstruction,
    resolve_acc: &dyn Fn(u8) -> Result<Pubkey, ValidationError>,
) -> Result<(), ValidationError> {
            if !ctx.is_launchlab {
                return Err(ValidationError::InvalidIntent(format!(
                    "Candidate route source '{}' does not match LaunchLab instruction",
                    ctx.candidate.selected_route_source
                )));
            }
            if st.trade_instruction_found {
                return Err(ValidationError::DangerousInstruction(
                    "Duplicate trade instruction detected in transaction ctx.candidate".into(),
                ));
            }
            st.trade_instruction_found = true;
            st.trade_ix_idx = Some(ix_idx);

            if ix.data.len() < 32 {
                return Err(ValidationError::DangerousInstruction(
                    "LaunchLab swap instruction data too short (expected 32 bytes)".into(),
                ));
            }
            if ix.accounts.len() < 18 {
                return Err(ValidationError::DangerousInstruction(
                    "LaunchLab swap instruction requires at least 18 accounts".into(),
                ));
            }

            let disc: [u8; 8] = ix.data[0..8].try_into().unwrap_or_default();
            let is_ll_buy =
                disc == protocol_launchlab::instructions::LAUNCHLAB_BUY_EXACT_IN_DISCRIMINATOR;
            let is_ll_sell =
                disc == protocol_launchlab::instructions::LAUNCHLAB_SELL_EXACT_IN_DISCRIMINATOR;
            if !is_ll_buy && !is_ll_sell {
                return Err(ValidationError::DangerousInstruction(
                    "Unrecognized LaunchLab instruction discriminator".into(),
                ));
            }
            if is_ll_buy != ctx.is_buy {
                return Err(ValidationError::InvalidIntent(
                    "LaunchLab instruction side does not match ctx.candidate trade side".into(),
                ));
            }

            let payer = resolve_acc(ix.accounts[0])?;
            if payer != *ctx.expected_signer {
                return Err(ValidationError::SignerMismatch {
                    expected: *ctx.expected_signer,
                    actual: payer,
                });
            }
            let authority = resolve_acc(ix.accounts[1])?;
            if authority != protocol_launchlab::addresses::derive_authority_pda().0 {
                return Err(ValidationError::DangerousInstruction(
                    "LaunchLab authority PDA mismatch".into(),
                ));
            }
            let platform_config = resolve_acc(ix.accounts[3])?;
            let pool_state = resolve_acc(ix.accounts[4])?;
            if let Some(ref expected_pool_str) = ctx.candidate.pool_address {
                let expected_pool = expected_pool_str.parse::<Pubkey>().map_err(|_| {
                    ValidationError::InvalidIntent("Invalid ctx.candidate pool_address".into())
                })?;
                if pool_state != expected_pool {
                    return Err(ValidationError::DangerousInstruction(format!(
                        "LaunchLab pool_state {} does not match expected pool {}",
                        pool_state, expected_pool
                    )));
                }
            }

            let user_base_token = resolve_acc(ix.accounts[5])?;
            let user_quote_token = resolve_acc(ix.accounts[6])?;
            let base_vault = resolve_acc(ix.accounts[7])?;
            let quote_vault = resolve_acc(ix.accounts[8])?;
            let base_mint = resolve_acc(ix.accounts[9])?;
            let quote_mint = resolve_acc(ix.accounts[10])?;
            let base_prog = resolve_acc(ix.accounts[11])?;
            let quote_prog = resolve_acc(ix.accounts[12])?;
            let event_authority = resolve_acc(ix.accounts[13])?;
            let program_acc = resolve_acc(ix.accounts[14])?;
            let sys_acc = resolve_acc(ix.accounts[15])?;
            let platform_fee_vault = resolve_acc(ix.accounts[16])?;
            let creator_fee_vault = resolve_acc(ix.accounts[17])?;

            let expected_creator_fee_vault = ctx.expected_launchlab_creator_fee_vault.ok_or_else(|| {
                ValidationError::DangerousInstruction(
                    "LaunchLab validation requires creator fee vault derived from authoritative on-chain pool state".into(),
                )
            })?;
            if creator_fee_vault != expected_creator_fee_vault {
                return Err(ValidationError::DangerousInstruction(format!(
                    "LaunchLab creator_fee_vault {} does not match canonical pool creator vault {}",
                    creator_fee_vault, expected_creator_fee_vault
                )));
            }

            if base_mint != ctx.target_mint {
                return Err(ValidationError::InvalidIntent(format!(
                    "LaunchLab base_token_mint {} does not match target mint {}",
                    base_mint, ctx.target_mint
                )));
            }
            if quote_mint != WRAPPED_SOL_MINT {
                return Err(ValidationError::DangerousInstruction(format!(
                    "LaunchLab quote_token_mint {} does not match WSOL {}",
                    quote_mint, WRAPPED_SOL_MINT
                )));
            }
            if base_prog != spl_token::id()
                && base_prog != protocol_launchlab::addresses::TOKEN_2022_PROGRAM
            {
                return Err(ValidationError::ForbiddenProgram(base_prog));
            }
            if quote_prog != spl_token::id() {
                return Err(ValidationError::ForbiddenProgram(quote_prog));
            }

            let expected_user_base = get_associated_token_address_with_program_id(
                ctx.expected_signer,
                &ctx.target_mint,
                &base_prog,
            );
            if user_base_token != expected_user_base {
                return Err(ValidationError::DangerousInstruction(format!(
                    "LaunchLab user_base_token {} does not match expected ATA {}",
                    user_base_token, expected_user_base
                )));
            }
            if user_quote_token != ctx.user_wsol_ata {
                return Err(ValidationError::DangerousInstruction(format!(
                    "LaunchLab user_quote_token {} does not match expected WSOL ATA {}",
                    user_quote_token, ctx.user_wsol_ata
                )));
            }
            if base_vault
                != protocol_launchlab::addresses::derive_pool_vault(&pool_state, &base_mint).0
                || quote_vault
                    != protocol_launchlab::addresses::derive_pool_vault(&pool_state, &quote_mint).0
            {
                return Err(ValidationError::DangerousInstruction(
                    "LaunchLab vault PDA mismatch".into(),
                ));
            }
            if event_authority != protocol_launchlab::addresses::derive_event_authority_pda().0
                || program_acc != protocol_launchlab::addresses::LAUNCHLAB_PROGRAM
                || sys_acc != protocol_launchlab::addresses::SYSTEM_PROGRAM
                || platform_fee_vault
                    != protocol_launchlab::addresses::derive_platform_fee_vault(
                        &platform_config,
                        &quote_mint,
                    )
                    .0
            {
                return Err(ValidationError::DangerousInstruction(
                    "LaunchLab program/authority/fee-vault PDA mismatch".into(),
                ));
            }
            if creator_fee_vault == Pubkey::default()
                || creator_fee_vault == platform_fee_vault
                || creator_fee_vault == pool_state
                || creator_fee_vault == base_vault
                || creator_fee_vault == quote_vault
                || creator_fee_vault == user_base_token
                || creator_fee_vault == user_quote_token
                || creator_fee_vault == *ctx.expected_signer
                || creator_fee_vault == CONFIGURED_PLATFORM_TREASURY
                || is_forbidden_writable(&creator_fee_vault)
            {
                return Err(ValidationError::DangerousInstruction(
                    "LaunchLab creator_fee_vault at account 17 is invalid or aliases a protected account".into(),
                ));
            }

            let amount_in = u64::from_le_bytes(ix.data[8..16].try_into().unwrap_or_default());
            let min_amount_out = u64::from_le_bytes(ix.data[16..24].try_into().unwrap_or_default());
            let share_fee_rate = u64::from_le_bytes(ix.data[24..32].try_into().unwrap_or_default());
            if share_fee_rate != 0 {
                return Err(ValidationError::DangerousInstruction(format!(
                    "LaunchLab share_fee_rate must be 0, got {}",
                    share_fee_rate
                )));
            }

            if is_ll_buy {
                st.launchlab_buy_amount_in = Some(amount_in);
                if amount_in > ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: amount_in,
                    });
                }
                if min_amount_out < ctx.candidate.minimum_output_atomic {
                    return Err(ValidationError::OutputTooLow {
                        min_out: ctx.candidate.minimum_output_atomic,
                        actual: min_amount_out,
                    });
                }
            } else {
                st.pumpswap_sell_user_quote_ata = Some(user_quote_token);
                if amount_in != ctx.candidate.input_amount_atomic {
                    return Err(ValidationError::SpendAmountExceeded {
                        max_spend: ctx.candidate.input_amount_atomic,
                        actual: amount_in,
                    });
                }
                let sell_fee =
                    match shared_types::fee::compute_fee(min_amount_out, ctx.allowed_rate_bps) {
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
                if min_amount_out < required_gross_min_out {
                    return Err(ValidationError::OutputTooLow {
                        min_out: required_gross_min_out,
                        actual: min_amount_out,
                    });
                }
            }
    Ok(())
}
