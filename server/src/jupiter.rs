//! Reusable Jupiter Swap V2 client, instruction assembler, and ALT fetcher.
//!
//! Used by both immediate swap preparation (`routes/swap.rs`) and limit-order
//! trigger evaluation / candidate building (`limit_orders/keeper.rs`).
//!
//! ## What "Jupiter route" means in this codebase
//! - **Quote/Build API:** Jupiter Swap V2 `/build` (`GET {base_url}/swap/v2/build`),
//!   returning `outAmount`, `routePlan`, `swapInstruction`, optional setup/cleanup/compute-budget
//!   instructions, and `addressLookupTableAddresses`.
//! - **On-chain Program:** Jupiter V6 (`JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4`).
//! - **Accepted Route Formats:** The 8 Jupiter V6 route discriminators enforced by
//!   `transaction_validation::validator` (`route`, `shared_accounts_route`,
//!   `route_with_token_ledger`, `shared_accounts_route_with_token_ledger`, and their `_v2` variants).
//! - **Venue & Account Constraints:** Underlying DEX programs are constrained by
//!   `transaction_validation::allowlist::ALLOWED_PROGRAMS`. Every ALT is fetched from RPC,
//!   checked for official ALT program ownership and active state (`deactivation_slot == u64::MAX`),
//!   and resolved before signing.

use base64::Engine;
use reqwest::Client;
use serde::Deserialize;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::address_lookup_table::program::id as address_lookup_table_program_id;
use solana_sdk::address_lookup_table::state::AddressLookupTable;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::system_instruction;
use std::collections::HashMap;
use std::str::FromStr;

pub const DEFAULT_JUPITER_API_BASE_URL: &str = "https://api.jup.ag";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JupiterAccountMetaJson {
    pub pubkey: String,
    pub is_signer: bool,
    pub is_writable: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JupiterInstructionJson {
    pub program_id: String,
    pub accounts: Vec<JupiterAccountMetaJson>,
    pub data: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct JupiterBuildResponse {
    pub out_amount: String,
    #[serde(default)]
    pub other_amount_threshold: Option<String>,
    #[serde(default)]
    pub route_plan: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub token_ledger_instruction: Option<JupiterInstructionJson>,
    #[serde(default)]
    pub compute_budget_instructions: Option<Vec<JupiterInstructionJson>>,
    #[serde(default)]
    pub setup_instructions: Option<Vec<JupiterInstructionJson>>,
    pub swap_instruction: JupiterInstructionJson,
    #[serde(default)]
    pub cleanup_instruction: Option<JupiterInstructionJson>,
    #[serde(default)]
    pub other_instructions: Option<Vec<JupiterInstructionJson>>,
    #[serde(default)]
    pub address_lookup_table_addresses: Option<Vec<String>>,
    #[serde(default)]
    pub addresses_by_lookup_table_address: Option<HashMap<String, Vec<String>>>,
}

/// Reusable HTTP client for Jupiter Swap V2 `/build`.
#[derive(Clone)]
pub struct JupiterClient {
    http_client: Client,
    base_url: String,
    api_key: Option<String>,
}

impl JupiterClient {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        let http_client = Client::builder()
            .timeout(std::time::Duration::from_millis(8000))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http_client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.filter(|k| !k.trim().is_empty()),
        }
    }

    pub fn from_env() -> Self {
        let base_url = std::env::var("JUPITER_API_BASE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_JUPITER_API_BASE_URL.to_string());
        let api_key = std::env::var("JUPITER_API_KEY").ok();
        Self::new(base_url, api_key)
    }

    /// Calls Jupiter Swap V2 `/build` and validates the response structure and `outAmount`.
    pub async fn fetch_build(
        &self,
        input_mint: &str,
        output_mint: &str,
        amount: u64,
        taker: &Pubkey,
        slippage_bps: u16,
        dex_filter: Option<&str>,
    ) -> Result<(u64, JupiterBuildResponse), String> {
        if amount == 0 {
            return Err("Jupiter swap amount must be greater than zero".to_string());
        }
        let filter_suffix = dex_filter.unwrap_or("");
        let build_url = format!(
            "{}/swap/v2/build?inputMint={}&outputMint={}&amount={}&taker={}&slippageBps={}&transactionVersion=0&maxAccounts=30{}",
            self.base_url, input_mint, output_mint, amount, taker, slippage_bps, filter_suffix
        );

        let mut req = self.http_client.get(&build_url);
        if let Some(key) = &self.api_key {
            req = req.header("x-api-key", key);
        }

        let res = req
            .send()
            .await
            .map_err(|e| format!("Jupiter build request failed: {}", e))?;
        if !res.status().is_success() {
            let status = res.status();
            let err_text = res.text().await.unwrap_or_default();
            return Err(format!(
                "Jupiter build failed (HTTP {}): {}",
                status, err_text
            ));
        }

        let b_data = res
            .json::<JupiterBuildResponse>()
            .await
            .map_err(|e| format!("Failed to parse Jupiter build response: {}", e))?;

        let est_out = b_data
            .out_amount
            .parse::<u64>()
            .map_err(|e| format!("Invalid outAmount from Jupiter: {}", e))?;
        if est_out == 0 {
            return Err("Jupiter returned zero outAmount".to_string());
        }

        Ok((est_out, b_data))
    }
}

pub fn convert_jupiter_instruction(
    json_ix: &JupiterInstructionJson,
) -> Result<Instruction, String> {
    let program_id = Pubkey::from_str(&json_ix.program_id).map_err(|e| {
        format!(
            "Invalid Jupiter instruction program_id {}: {}",
            json_ix.program_id, e
        )
    })?;

    let accounts = json_ix
        .accounts
        .iter()
        .map(|meta| {
            let pubkey = Pubkey::from_str(&meta.pubkey).map_err(|e| {
                format!(
                    "Invalid Jupiter instruction account pubkey {}: {}",
                    meta.pubkey, e
                )
            })?;
            Ok(AccountMeta {
                pubkey,
                is_signer: meta.is_signer,
                is_writable: meta.is_writable,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let data = base64::engine::general_purpose::STANDARD
        .decode(&json_ix.data)
        .map_err(|e| format!("Failed to base64 decode Jupiter instruction data: {}", e))?;

    Ok(Instruction {
        program_id,
        accounts,
        data,
    })
}

/// Assembles ordered instructions for a Jupiter swap with native platform fee transfer.
pub fn assemble_jupiter_instructions(
    build_data: &JupiterBuildResponse,
    wallet: &Pubkey,
    treasury: &Pubkey,
    is_buy: bool,
    fee_lamports: u64,
    default_cu_limit: u32,
    default_priority_fee: u64,
) -> Result<Vec<Instruction>, String> {
    let mut ixs = Vec::new();

    if let Some(cb_ixs) = &build_data.compute_budget_instructions {
        for cb in cb_ixs {
            ixs.push(convert_jupiter_instruction(cb)?);
        }
    } else {
        ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(
            default_cu_limit,
        ));
        ixs.push(ComputeBudgetInstruction::set_compute_unit_price(
            default_priority_fee,
        ));
    }

    if is_buy {
        ixs.push(system_instruction::transfer(wallet, treasury, fee_lamports));
    }

    if let Some(setups) = &build_data.setup_instructions {
        for s in setups {
            ixs.push(convert_jupiter_instruction(s)?);
        }
    }

    ixs.push(convert_jupiter_instruction(&build_data.swap_instruction)?);

    if let Some(cleanup) = &build_data.cleanup_instruction {
        ixs.push(convert_jupiter_instruction(cleanup)?);
    }

    if let Some(other_ixs) = &build_data.other_instructions {
        for o in other_ixs {
            ixs.push(convert_jupiter_instruction(o)?);
        }
    }

    if !is_buy {
        ixs.push(system_instruction::transfer(wallet, treasury, fee_lamports));
    }

    Ok(ixs)
}

pub fn extract_alt_addresses(build_data: &JupiterBuildResponse) -> Vec<String> {
    let mut alt_addresses = build_data
        .address_lookup_table_addresses
        .clone()
        .unwrap_or_default();
    if alt_addresses.is_empty() {
        if let Some(map) = &build_data.addresses_by_lookup_table_address {
            alt_addresses = map.keys().cloned().collect();
        }
    }
    alt_addresses
}

pub fn extract_jupiter_venue_and_pool(
    build_data: &JupiterBuildResponse,
) -> (String, Option<String>, Vec<String>) {
    let mut dex_labels = Vec::new();
    let mut extracted_pool_address: Option<String> = None;

    if let Some(route_plan) = &build_data.route_plan {
        for step in route_plan {
            if let Some(swap_info) = step.get("swapInfo") {
                if let Some(label) = swap_info.get("label").and_then(|l| l.as_str()) {
                    if !dex_labels.contains(&label.to_string()) {
                        dex_labels.push(label.to_string());
                    }
                }
                if extracted_pool_address.is_none() {
                    if let Some(amm_key) = swap_info.get("ammKey").and_then(|k| k.as_str()) {
                        extracted_pool_address = Some(amm_key.to_string());
                    }
                }
            }
        }
    }

    let venue = if !dex_labels.is_empty() {
        format!("Jupiter ({})", dex_labels.join(", "))
    } else {
        "Jupiter".to_string()
    };

    (venue, extracted_pool_address, dex_labels)
}

/// Fetches and validates Address Lookup Tables from authoritative RPC state.
/// Rejects missing accounts, non-ALT program owners, malformed data, and deactivated tables.
pub async fn fetch_address_lookup_tables(
    rpc_url: &str,
    table_addresses: &[String],
) -> Result<Vec<AddressLookupTableAccount>, String> {
    if table_addresses.is_empty() {
        return Ok(Vec::new());
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_millis(5000))
        .build()
        .map_err(|e| format!("Failed to build HTTP client for ALT fetch: {}", e))?;

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getMultipleAccounts",
        "params": [
            table_addresses,
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let res = client
        .post(rpc_url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC ALT request failed: {}", e))?;

    if !res.status().is_success() {
        return Err(format!("RPC ALT query returned HTTP {}", res.status()));
    }

    let json = res
        .json::<serde_json::Value>()
        .await
        .map_err(|e| format!("Failed to parse RPC ALT response: {}", e))?;

    if let Some(err) = json.get("error").filter(|e| !e.is_null()) {
        return Err(format!("RPC ALT error response: {}", err));
    }

    let accounts = json["result"]["value"]
        .as_array()
        .ok_or_else(|| "Missing result.value in getMultipleAccounts for ALTs".to_string())?;

    if accounts.len() != table_addresses.len() {
        return Err(format!(
            "ALT account count mismatch: requested {}, received {}",
            table_addresses.len(),
            accounts.len()
        ));
    }

    let mut lookup_tables = Vec::new();
    let expected_owner = address_lookup_table_program_id().to_string();
    for (idx, acc_val) in accounts.iter().enumerate() {
        if acc_val.is_null() {
            return Err(format!(
                "ALT account {} not found on-chain",
                table_addresses[idx]
            ));
        }

        let owner_str = acc_val["owner"]
            .as_str()
            .ok_or_else(|| format!("Missing owner for ALT {}", table_addresses[idx]))?;
        if owner_str != expected_owner {
            return Err(format!(
                "ALT account {} has invalid owner: expected {}, got {}",
                table_addresses[idx], expected_owner, owner_str
            ));
        }

        let b64 = acc_val["data"][0]
            .as_str()
            .ok_or_else(|| format!("Missing base64 data for ALT {}", table_addresses[idx]))?;
        let data = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| {
                format!(
                    "Failed to decode base64 for ALT {}: {}",
                    table_addresses[idx], e
                )
            })?;

        let lookup_table = AddressLookupTable::deserialize(&data).map_err(|e| {
            format!(
                "Failed to deserialize ALT {}: {:?}",
                table_addresses[idx], e
            )
        })?;

        if lookup_table.meta.deactivation_slot != u64::MAX {
            return Err(format!(
                "ALT {} is inactive or deactivated (deactivation_slot: {})",
                table_addresses[idx], lookup_table.meta.deactivation_slot
            ));
        }

        let addresses = lookup_table.addresses.to_vec();
        let key = Pubkey::from_str(&table_addresses[idx])
            .map_err(|e| format!("Invalid ALT pubkey {}: {}", table_addresses[idx], e))?;

        lookup_tables.push(AddressLookupTableAccount { key, addresses });
    }

    Ok(lookup_tables)
}
