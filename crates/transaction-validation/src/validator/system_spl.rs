use protocol_pump::addresses::WRAPPED_SOL_MINT;
use solana_sdk::instruction::CompiledInstruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::system_program;
use spl_associated_token_account::get_associated_token_address_with_program_id;

use shared_types::fee::CONFIGURED_PLATFORM_TREASURY;

use crate::allowlist::COMPUTE_BUDGET_PROGRAM;
use super::{ValidationContext, ValidationError, ValidationState, WSOL_MINT_STR};

pub(super) fn validate_system_spl_ix(
    ctx: &ValidationContext<'_>,
    st: &mut ValidationState,
    ix_idx: usize,
    ix: &CompiledInstruction,
    program_id: Pubkey,
    resolve_acc: &dyn Fn(u8) -> Result<Pubkey, ValidationError>,
) -> Result<(), ValidationError> {
        // Check Compute Budget program
        if program_id == COMPUTE_BUDGET_PROGRAM && !ix.data.is_empty() {
            match ix.data[0] {
                2 if ix.data.len() >= 5 => {
                    st.cu_limit = u32::from_le_bytes(ix.data[1..5].try_into().unwrap_or_default());
                    if st.cu_limit > 1_400_000 {
                        return Err(ValidationError::InvalidIntent(format!(
                            "Compute unit limit {} exceeds safe bound 1,400,000",
                            st.cu_limit
                        )));
                    }
                }
                3 if ix.data.len() >= 9 => {
                    st.priority_fee = u64::from_le_bytes(ix.data[1..9].try_into().unwrap_or_default());
                    if st.priority_fee > 5_000_000 {
                        return Err(ValidationError::InvalidIntent(format!(
                            "Priority fee {} exceeds safe bound 5,000,000",
                            st.priority_fee
                        )));
                    }
                }
                _ => {}
            }
        }

        // Check System Program transfers (enforce CONFIGURED_PLATFORM_TREASURY)
        if program_id == system_program::ID && ix.data.len() >= 4 {
            let type_idx = u32::from_le_bytes(ix.data[0..4].try_into().unwrap_or_default());
            if type_idx == 2 && ix.accounts.len() >= 2 {
                let from_pubkey = resolve_acc(ix.accounts[0])?;
                let to_pubkey = resolve_acc(ix.accounts[1])?;
                let lamports = if ix.data.len() >= 12 {
                    u64::from_le_bytes(ix.data[4..12].try_into().unwrap_or_default())
                } else {
                    0
                };

                if to_pubkey == CONFIGURED_PLATFORM_TREASURY {
                    if st.fee_transfer_found {
                        return Err(ValidationError::DangerousInstruction(
                            "Duplicate platform fee transfer instruction detected".into(),
                        ));
                    }
                    if from_pubkey != *ctx.expected_signer {
                        return Err(ValidationError::SignerMismatch {
                            expected: *ctx.expected_signer,
                            actual: from_pubkey,
                        });
                    }
                    st.fee_transfer_found = true;
                    st.fee_transfer_ix_idx = Some(ix_idx);
                    st.fee_amount = lamports;
                } else if ctx.candidate.jito_tip_lamports > 0
                    && ctx.candidate.jito_tip_recipient.as_deref() == Some(to_pubkey.to_string().as_str())
                {
                    if st.jito_tip_found {
                        return Err(ValidationError::DangerousInstruction("Duplicate Jito tip".into()));
                    }
                    if from_pubkey != *ctx.expected_signer {
                        return Err(ValidationError::SignerMismatch { expected: *ctx.expected_signer, actual: from_pubkey });
                    }
                    if lamports != ctx.candidate.jito_tip_lamports {
                        return Err(ValidationError::FeeAmountMismatch { expected: ctx.candidate.jito_tip_lamports, actual: lamports });
                    }
                    st.jito_tip_found = true;
                    st.jito_tip_amount = lamports;
                    st.jito_tip_ix_idx = Some(ix_idx);
                } else if ctx.is_buy
                    && (ctx.is_jupiter || ctx.is_pumpswap || ctx.is_launchlab)
                    && to_pubkey == ctx.user_wsol_ata
                {
                    if st.wsol_wrap_transfer_found {
                        return Err(ValidationError::DangerousInstruction(
                            "Duplicate WSOL wrapping transfer detected in swap ctx.candidate".into(),
                        ));
                    }
                    st.wsol_wrap_transfer_found = true;
                    st.wsol_wrap_lamports = Some(lamports);
                    st.wsol_wrap_transfer_ix_idx = Some(ix_idx);
                    // Jupiter and PumpSwap buy routes wrap native SOL by transferring user funds into their own WSOL ATA
                    if from_pubkey != *ctx.expected_signer {
                        return Err(ValidationError::SignerMismatch {
                            expected: *ctx.expected_signer,
                            actual: from_pubkey,
                        });
                    }
                    if lamports > ctx.candidate.input_amount_atomic {
                        return Err(ValidationError::SpendAmountExceeded {
                            max_spend: ctx.candidate.input_amount_atomic,
                            actual: lamports,
                        });
                    }
                } else if from_pubkey == *ctx.expected_signer {
                    // Any unexpected transfer from the user wallet is rejected
                    return Err(ValidationError::UnexpectedSystemTransfer(format!(
                        "Unauthorized transfer of {} lamports to {}",
                        lamports, to_pubkey
                    )));
                }
            } else if type_idx == 4 {
                // AdvanceNonceAccount instruction rejected
                return Err(ValidationError::DangerousInstruction(
                    "Durable nonce instruction is forbidden".into(),
                ));
            }
        }

        // Check SPL Token & Token-2022 programs: reject approvals and authority delegation
        if (program_id == spl_token::id()
            || program_id == protocol_pump::addresses::TOKEN_2022_PROGRAM)
            && !ix.data.is_empty()
        {
            if program_id == spl_token::id() && ix.data[0] == 17 {
                if ix.data.len() != 1
                    || ix.accounts.len() != 1
                    || resolve_acc(ix.accounts[0])? != ctx.user_wsol_ata
                {
                    return Err(ValidationError::DangerousInstruction(
                        "SyncNative must target exactly the expected user WSOL ATA".into(),
                    ));
                }
                if st.wsol_sync_native_ix_idx.replace(ix_idx).is_some() {
                    return Err(ValidationError::DangerousInstruction(
                        "Duplicate SyncNative instruction detected".into(),
                    ));
                }
            }
            match ix.data[0] {
                4 | 14 => {
                    return Err(ValidationError::DangerousInstruction(
                        "Token Approve instruction is strictly forbidden".into(),
                    ));
                }
                6 => {
                    return Err(ValidationError::DangerousInstruction(
                        "Token SetAuthority instruction is strictly forbidden".into(),
                    ));
                }
                9 => {
                    // CloseAccount instruction: must strictly unwrap the user's WSOL ATA and credit back to user wallet
                    if ix.accounts.len() < 3 {
                        return Err(ValidationError::DangerousInstruction(
                            "Token CloseAccount instruction has insufficient accounts (minimum 3 required)".into(),
                        ));
                    }

                    if ctx.is_buy && !ctx.is_jupiter && !ctx.is_pumpswap && !ctx.is_launchlab {
                        return Err(ValidationError::DangerousInstruction(
                            "Token CloseAccount instruction is forbidden in non-Jupiter, non-PumpSwap, and non-LaunchLab buy transactions".into(),
                        ));
                    }

                    if ctx.candidate.output_mint != WSOL_MINT_STR
                        && !ctx.is_jupiter
                        && !ctx.is_pumpswap
                        && !ctx.is_launchlab
                    {
                        return Err(ValidationError::DangerousInstruction(
                            "Token CloseAccount instruction is only permitted when output_mint is WSOL or for WSOL buy unwraps".into(),
                        ));
                    }

                    if st.wsol_unwrap_ix_idx.is_some() {
                        return Err(ValidationError::DangerousInstruction(
                            "Multiple Token CloseAccount instructions detected in swap ctx.candidate"
                                .into(),
                        ));
                    }

                    let closed_account = resolve_acc(ix.accounts[0])?;
                    let dest_key = resolve_acc(ix.accounts[1])?;
                    let authority_key = resolve_acc(ix.accounts[2])?;

                    if dest_key != *ctx.expected_signer {
                        return Err(ValidationError::DangerousInstruction(format!(
                            "Token CloseAccount destination {} does not match user wallet {}",
                            dest_key, ctx.expected_signer
                        )));
                    }

                    if authority_key != *ctx.expected_signer {
                        return Err(ValidationError::DangerousInstruction(format!(
                            "Token CloseAccount authority {} does not match user wallet {}",
                            authority_key, ctx.expected_signer
                        )));
                    }

                    // Confirm that the account being closed is the expected WSOL ATA for ctx.expected_signer
                    let expected_wsol_ata = get_associated_token_address_with_program_id(
                        ctx.expected_signer,
                        &WRAPPED_SOL_MINT,
                        &program_id,
                    );
                    if closed_account != expected_wsol_ata {
                        return Err(ValidationError::DangerousInstruction(format!(
                            "Token CloseAccount target {} does not match expected WSOL ATA {}",
                            closed_account, expected_wsol_ata
                        )));
                    }

                    st.wsol_unwrap_ix_idx = Some(ix_idx);
                    st.closed_wsol_account = Some(closed_account);
                }
                _ => {}
            }
        }
    Ok(())
}
