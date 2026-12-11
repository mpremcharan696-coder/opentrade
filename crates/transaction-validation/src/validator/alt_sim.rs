use base64::Engine;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::address_lookup_table::program::id as address_lookup_table_program_id;
use solana_sdk::address_lookup_table::state::AddressLookupTable;
use solana_sdk::message::VersionedMessage;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::transaction::VersionedTransaction;

use shared_types::fee::FeeConfig;
use shared_types::swap::{HumanReadableReviewSummary, PreparedSwapCandidate, SwapValidationResult};

use super::{ValidationError, WSOL_MINT_STR, validate_swap_candidate_with_alts};
use crate::simulator::simulate_transaction_rpc;
/// Enforces:
/// 1. Account owner is strictly AddressLookupTab1e1111111111111111111111111
/// 2. State deserializes with official SDK AddressLookupTable
/// 3. Lookup table is active (deactivation_slot == u64::MAX)
pub async fn fetch_and_validate_address_lookup_tables(
    rpc_url: &str,
    table_addresses: &[Pubkey],
) -> Result<Vec<AddressLookupTableAccount>, ValidationError> {
    if table_addresses.is_empty() {
        return Ok(Vec::new());
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(5000))
        .build()
        .map_err(|e| {
            ValidationError::SimulationError(format!(
                "Failed to build HTTP client for ALT fetch: {}",
                e
            ))
        })?;

    let table_keys_strings: Vec<String> = table_addresses.iter().map(|k| k.to_string()).collect();

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getMultipleAccounts",
        "params": [
            table_keys_strings,
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let json = crate::simulator::post_json_rpc_with_retry(&client, rpc_url, &body)
        .await
        .map_err(|e| ValidationError::SimulationError(format!("RPC ALT fetch failed: {}", e)))?;

    let accounts = json["result"]["value"].as_array().ok_or_else(|| {
        ValidationError::SimulationError(
            "Missing result.value in getMultipleAccounts for ALTs".into(),
        )
    })?;

    let mut lookup_tables = Vec::new();
    for (idx, acc_val) in accounts.iter().enumerate() {
        let table_key = table_addresses[idx];
        if acc_val.is_null() {
            return Err(ValidationError::UnknownLookupTable(format!(
                "ALT account {} not found on-chain",
                table_key
            )));
        }

        let owner_str = acc_val["owner"].as_str().ok_or_else(|| {
            ValidationError::InvalidLookupTable(format!("Missing owner for ALT {}", table_key))
        })?;

        let expected_owner = address_lookup_table_program_id().to_string();
        if owner_str != expected_owner {
            return Err(ValidationError::InvalidLookupTable(format!(
                "ALT account {} has invalid owner: expected {}, got {}",
                table_key, expected_owner, owner_str
            )));
        }

        let b64 = acc_val["data"][0].as_str().ok_or_else(|| {
            ValidationError::InvalidLookupTable(format!(
                "Missing base64 data for ALT {}",
                table_key
            ))
        })?;

        let data = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| {
                ValidationError::Base64Decode(format!(
                    "Failed to decode base64 for ALT {}: {}",
                    table_key, e
                ))
            })?;

        let lookup_table = AddressLookupTable::deserialize(&data).map_err(|e| {
            ValidationError::InvalidLookupTable(format!(
                "Failed to deserialize ALT {}: {:?}",
                table_key, e
            ))
        })?;

        if lookup_table.meta.deactivation_slot != u64::MAX {
            return Err(ValidationError::InvalidLookupTable(format!(
                "ALT {} is inactive or deactivated (deactivation_slot: {})",
                table_key, lookup_table.meta.deactivation_slot
            )));
        }

        lookup_tables.push(AddressLookupTableAccount {
            key: table_key,
            addresses: lookup_table.addresses.to_vec(),
        });
    }

    Ok(lookup_tables)
}

/// Combined validation and RPC simulation pipeline for Phase 3 desktop authorization review.
pub async fn validate_and_simulate_swap_candidate(
    candidate: &PreparedSwapCandidate,
    expected_signer: &Pubkey,
    fee_config: &FeeConfig,
    rpc_url: &str,
) -> SwapValidationResult {
    let mut validation_errors = Vec::new();
    let validation_warnings = Vec::new();

    // Check if the transaction message uses address table lookups and resolve them from RPC
    let (alts_res, has_lookups) =
        match base64::engine::general_purpose::STANDARD.decode(&candidate.unsigned_tx_base64) {
            Ok(tx_bytes) => match bincode::deserialize::<VersionedTransaction>(&tx_bytes) {
                Ok(tx) => match &tx.message {
                    VersionedMessage::V0(v0) if !v0.address_table_lookups.is_empty() => {
                        let table_keys: Vec<Pubkey> = v0
                            .address_table_lookups
                            .iter()
                            .map(|l| l.account_key)
                            .collect();
                        (
                            fetch_and_validate_address_lookup_tables(rpc_url, &table_keys).await,
                            true,
                        )
                    }
                    _ => (Ok(Vec::new()), false),
                },
                Err(e) => (
                    Err(ValidationError::TransactionDeserialize(e.to_string())),
                    false,
                ),
            },
            Err(e) => (Err(ValidationError::Base64Decode(e.to_string())), false),
        };

    let alts = match alts_res {
        Ok(tables) => {
            if has_lookups {
                tables
            } else {
                candidate.parsed_address_lookup_tables().unwrap_or_default()
            }
        }
        Err(e) => {
            validation_errors.push(format!("On-chain ALT validation failed: {}", e));
            Vec::new()
        }
    };

    let review_summary = if validation_errors.is_empty() {
        match validate_swap_candidate_with_alts(candidate, expected_signer, fee_config, &alts) {
            Ok(summary) => summary,
            Err(e) => {
                validation_errors.push(format!("Native validation failed: {}", e));
                HumanReadableReviewSummary {
                    venue: candidate.venue.clone(),
                    side: if candidate.input_mint == WSOL_MINT_STR {
                        "Buy".to_string()
                    } else {
                        "Sell".to_string()
                    },
                    input_display: format!("{}", candidate.input_amount_atomic),
                    estimated_output_display: format!("{}", candidate.estimated_output_atomic),
                    minimum_output_display: format!("{}", candidate.minimum_output_atomic),
                    slippage_display: format!("{:.1}%", candidate.slippage_bps as f64 / 100.0),
                    platform_fee_display: format!(
                        "{} atomic",
                        candidate.summary.platform_fee_atomic
                    ),
                    platform_fee_recipient_verified: false,
                    venue_fee_display: "Not reported".into(),
                    jito_tip_display: format!("{} lamports", candidate.jito_tip_lamports),
                    priority_fee_display: "0".to_string(),
                    rent_cost_display: "0".to_string(),
                    total_sol_estimated_display: "0".to_string(),
                    transaction_size_bytes: candidate.summary.tx_byte_size,
                    quote_age_seconds: (candidate.summary.quote_freshness_ms / 1000) as u64,
                    authorization_status: "REJECTED (Native Validation Failed)".to_string(),
                }
            }
        }
    } else {
        HumanReadableReviewSummary {
            venue: candidate.venue.clone(),
            side: if candidate.input_mint == WSOL_MINT_STR {
                "Buy".to_string()
            } else {
                "Sell".to_string()
            },
            input_display: format!("{}", candidate.input_amount_atomic),
            estimated_output_display: format!("{}", candidate.estimated_output_atomic),
            minimum_output_display: format!("{}", candidate.minimum_output_atomic),
            slippage_display: format!("{:.1}%", candidate.slippage_bps as f64 / 100.0),
            platform_fee_display: format!("{} atomic", candidate.summary.platform_fee_atomic),
            platform_fee_recipient_verified: false,
            venue_fee_display: "Not reported".into(),
            jito_tip_display: format!("{} lamports", candidate.jito_tip_lamports),
            priority_fee_display: "0".to_string(),
            rent_cost_display: "0".to_string(),
            total_sol_estimated_display: "0".to_string(),
            transaction_size_bytes: candidate.summary.tx_byte_size,
            quote_age_seconds: (candidate.summary.quote_freshness_ms / 1000) as u64,
            authorization_status: "REJECTED (Native Validation Failed)".to_string(),
        }
    };

    let mut is_simulated = false;
    let mut simulation_units_consumed = None;
    let mut simulation_logs = Vec::new();

    // If native checks passed, simulate transaction on-chain via Solana RPC (read-only)
    if validation_errors.is_empty() {
        match simulate_transaction_rpc(rpc_url, &candidate.unsigned_tx_base64).await {
            Ok(sim) => {
                is_simulated = true;
                simulation_units_consumed = Some(sim.units_consumed);
                simulation_logs = sim.logs;
            }
            Err(e) => {
                validation_errors.push(format!("RPC Simulation Reverted / Failed: {}", e));
            }
        }
    }

    let is_valid = validation_errors.is_empty() && is_simulated;

    SwapValidationResult {
        is_valid,
        is_simulated,
        candidate_id: candidate.candidate_id.clone(),
        validation_errors,
        validation_warnings,
        simulation_units_consumed,
        simulation_logs,
        candidate_summary: Some(candidate.summary.clone()),
        review_summary,
        candidate: Some(candidate.clone()),
    }
}
