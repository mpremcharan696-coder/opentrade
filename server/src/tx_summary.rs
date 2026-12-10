//! Human-readable transaction summary extraction for prepared swap candidates.

use shared_types::swap::{SwapAccountMetaSummary, SwapCandidateSummary, SwapInstructionDetail};
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::instruction::Instruction;
use solana_sdk::message::VersionedMessage;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::transaction::VersionedTransaction;

/// Returns `(created_at, expires_at)` UTC ISO-8601 timestamps (with `expires_at` 60s later).
pub fn current_iso8601_timestamps() -> (String, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    (format_unix_iso8601(now), format_unix_iso8601(now + 60))
}

fn format_unix_iso8601(secs: u64) -> String {
    let days = (secs / 86_400) as i64 + 719_468;
    let rem = secs % 86_400;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = (days - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn analyze_instruction(
    ix: &Instruction,
    wallet: &Pubkey,
    mint: &Pubkey,
    treasury: &Pubkey,
) -> SwapInstructionDetail {
    let program_id_str = ix.program_id.to_string();
    let program_name = if ix.program_id == solana_sdk::system_program::ID {
        "System Program".to_string()
    } else if ix.program_id == solana_sdk::compute_budget::id() {
        "Compute Budget Program".to_string()
    } else if ix.program_id == spl_associated_token_account::id() {
        "Associated Token Account Program".to_string()
    } else if ix.program_id == spl_token::id() {
        "SPL Token Program".to_string()
    } else if ix.program_id == protocol_pump::addresses::PUMP_PROGRAM {
        "Pump.fun Bonding Curve Program".to_string()
    } else if ix.program_id == protocol_pumpswap::addresses::PUMP_AMM_PROGRAM {
        "PumpSwap AMM Program".to_string()
    } else {
        format!("Program ({})", program_id_str)
    };

    let mut description = format!("Invoke {}", program_name);

    if ix.program_id == solana_sdk::compute_budget::id() && !ix.data.is_empty() {
        match ix.data[0] {
            2 if ix.data.len() >= 5 => {
                let units = u32::from_le_bytes(ix.data[1..5].try_into().unwrap_or_default());
                description = format!("Set Compute Unit Limit to {}", units);
            }
            3 if ix.data.len() >= 9 => {
                let price = u64::from_le_bytes(ix.data[1..9].try_into().unwrap_or_default());
                description = format!("Set Compute Unit Price to {} micro-lamports/CU", price);
            }
            _ => {}
        }
    } else if ix.program_id == solana_sdk::system_program::ID && ix.data.len() >= 12 {
        let type_idx = u32::from_le_bytes(ix.data[0..4].try_into().unwrap_or_default());
        if type_idx == 2 && ix.accounts.len() >= 2 {
            let to = ix.accounts[1].pubkey;
            let lamports = u64::from_le_bytes(ix.data[4..12].try_into().unwrap_or_default());
            if to == *treasury {
                description = format!(
                    "Transfer platform fee of {} lamports to native treasury",
                    lamports
                );
            } else {
                description = format!("System transfer of {} lamports to {}", lamports, to);
            }
        }
    } else if ix.program_id == spl_associated_token_account::id() {
        description = "Create Associated Token Account (Idempotent)".to_string();
    } else if ix.program_id == protocol_pump::addresses::PUMP_PROGRAM {
        description = "Execute Swap on Pump.fun Bonding Curve".to_string();
    } else if ix.program_id == protocol_pumpswap::addresses::PUMP_AMM_PROGRAM {
        description = "Execute Swap on PumpSwap AMM".to_string();
    } else if ix.program_id == transaction_validation::allowlist::JUPITER_V6_PROGRAM {
        description = "Execute Swap via Jupiter Meta-Aggregator".to_string();
    } else if (ix.program_id == spl_token::id()
        || ix.program_id == protocol_pump::addresses::TOKEN_2022_PROGRAM)
        && !ix.data.is_empty()
        && ix.data[0] == 9
    {
        description = "Close Wrapped SOL Account (Unwrap WSOL proceeds to native SOL)".to_string();
    }

    let accounts = ix
        .accounts
        .iter()
        .map(|meta| {
            let label = if meta.pubkey == *wallet {
                Some("User Wallet (Signer & Fee Payer)".to_string())
            } else if meta.pubkey == *treasury {
                Some("Configured Platform Treasury".to_string())
            } else if meta.pubkey == *mint {
                Some("Target Token Mint".to_string())
            } else if meta.pubkey == ix.program_id {
                Some("Program Account".to_string())
            } else {
                None
            };

            SwapAccountMetaSummary {
                pubkey: meta.pubkey.to_string(),
                is_signer: meta.is_signer,
                is_writable: meta.is_writable,
                label,
            }
        })
        .collect();

    SwapInstructionDetail {
        program_id: program_id_str,
        program_name,
        accounts,
        data_len: ix.data.len(),
        description,
    }
}

/// Extracts a structured summary from a compiled `VersionedTransaction`.
pub fn extract_tx_summary(
    tx: &VersionedTransaction,
    wallet: &Pubkey,
    mint: &Pubkey,
    treasury: &Pubkey,
    fee_bps: u16,
    fee_atomic: u64,
    venue_fee: Option<u64>,
    rent_lamports: u64,
    input_amount_atomic: u64,
    is_buy: bool,
    quote_freshness_ms: u128,
    alts: &[AddressLookupTableAccount],
) -> SwapCandidateSummary {
    let msg = &tx.message;
    let static_keys = msg.static_account_keys();

    let (loaded_writable, loaded_readonly) = match msg {
        VersionedMessage::V0(v0_msg) => {
            let mut w = Vec::new();
            let mut r = Vec::new();
            for lookup in &v0_msg.address_table_lookups {
                if let Some(table) = alts.iter().find(|a| a.key == lookup.account_key) {
                    for &idx in &lookup.writable_indexes {
                        if let Some(&pk) = table.addresses.get(idx as usize) {
                            w.push(pk);
                        }
                    }
                    for &idx in &lookup.readonly_indexes {
                        if let Some(&pk) = table.addresses.get(idx as usize) {
                            r.push(pk);
                        }
                    }
                }
            }
            (w, r)
        }
        VersionedMessage::Legacy(_) => (Vec::new(), Vec::new()),
    };

    let mut all_keys =
        Vec::with_capacity(static_keys.len() + loaded_writable.len() + loaded_readonly.len());
    all_keys.extend_from_slice(static_keys);
    all_keys.extend_from_slice(&loaded_writable);
    all_keys.extend_from_slice(&loaded_readonly);

    let mut instructions = Vec::new();
    let mut program_ids = Vec::new();
    let mut writable_accounts = Vec::new();
    let mut signer_accounts = Vec::new();
    let mut cu_limit = 200_000u32;
    let mut priority_fee = 0u64;

    for (idx, key) in static_keys.iter().enumerate() {
        if msg.is_signer(idx) && !signer_accounts.contains(&key.to_string()) {
            signer_accounts.push(key.to_string());
        }
        if msg.is_maybe_writable(idx, None) && !writable_accounts.contains(&key.to_string()) {
            writable_accounts.push(key.to_string());
        }
    }

    for key in &loaded_writable {
        let key_str = key.to_string();
        if !writable_accounts.contains(&key_str) {
            writable_accounts.push(key_str);
        }
    }

    let compiled_ixs = match msg {
        VersionedMessage::Legacy(m) => &m.instructions,
        VersionedMessage::V0(m) => &m.instructions,
    };

    for c_ix in compiled_ixs {
        let prog_key = all_keys
            .get(c_ix.program_id_index as usize)
            .copied()
            .unwrap_or_default();
        if !program_ids.contains(&prog_key.to_string()) {
            program_ids.push(prog_key.to_string());
        }

        let decompiled_accounts = c_ix
            .accounts
            .iter()
            .map(|acc_idx| {
                let pk = all_keys.get(*acc_idx as usize).copied().unwrap_or_default();
                let is_signer = if (*acc_idx as usize) < static_keys.len() {
                    msg.is_signer(*acc_idx as usize)
                } else {
                    false
                };
                let is_writable = if (*acc_idx as usize) < static_keys.len() {
                    msg.is_maybe_writable(*acc_idx as usize, None)
                } else {
                    let loaded_idx = (*acc_idx as usize) - static_keys.len();
                    loaded_idx < loaded_writable.len()
                };
                solana_sdk::instruction::AccountMeta {
                    pubkey: pk,
                    is_signer,
                    is_writable,
                }
            })
            .collect();

        let ix = Instruction {
            program_id: prog_key,
            accounts: decompiled_accounts,
            data: c_ix.data.clone(),
        };

        if prog_key == solana_sdk::compute_budget::id() && !ix.data.is_empty() {
            if ix.data[0] == 2 && ix.data.len() >= 5 {
                cu_limit = u32::from_le_bytes(ix.data[1..5].try_into().unwrap_or_default());
            } else if ix.data[0] == 3 && ix.data.len() >= 9 {
                priority_fee = u64::from_le_bytes(ix.data[1..9].try_into().unwrap_or_default());
            }
        }

        instructions.push(analyze_instruction(&ix, wallet, mint, treasury));
    }

    let mut total_sol = 5_000;
    if priority_fee > 0 {
        total_sol += (priority_fee * cu_limit as u64) / 1_000_000;
    }
    if is_buy {
        total_sol += input_amount_atomic;
    }
    total_sol += fee_atomic;
    total_sol += rent_lamports;

    let tx_byte_size = bincode::serialize(tx).map(|b| b.len()).unwrap_or(0);

    SwapCandidateSummary {
        instructions,
        program_ids,
        writable_accounts,
        signer_accounts,
        compute_unit_limit: cu_limit,
        priority_fee_micro_lamports: priority_fee,
        platform_fee_bps: fee_bps,
        platform_fee_atomic: fee_atomic,
        platform_fee_recipient: treasury.to_string(),
        venue_fee_atomic: venue_fee,
        estimated_rent_lamports: rent_lamports,
        total_sol_required_atomic: total_sol,
        tx_byte_size,
        quote_freshness_ms,
    }
}
