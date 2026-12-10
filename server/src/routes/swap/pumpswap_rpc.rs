use base64::Engine;
use solana_sdk::pubkey::Pubkey;
pub async fn fetch_pumpswap_pool_and_vaults(
    rpc_url: &str,
    base_mint: &Pubkey,
    quote_mint: &Pubkey,
    preferred_pool: Option<&Pubkey>,
    current_slot: u64,
) -> Result<
    (
        protocol_pumpswap::pool::PumpSwapPoolState,
        u64,    // base reserve
        u64,    // quote reserve
        Pubkey, // base token program (spl_token or token_2022)
        Pubkey, // quote token program (spl_token or token_2022)
        u64,    // derived active fee bps
        u64,    // synchronized state slot
    ),
    String,
> {
    let pool_pda = if let Some(p) = preferred_pool {
        *p
    } else {
        let (pda, _) = protocol_pumpswap::addresses::find_canonical_pool(base_mint, quote_mint);
        pda
    };

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(5000))
        .build()
        .map_err(|e| format!("HTTP client build error: {}", e))?;

    // 1. Fetch pool account info
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getAccountInfo",
        "params": [
            pool_pda.to_string(),
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let res = client
        .post(rpc_url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC pool fetch failed: {}", e))?;

    let json = res
        .json::<serde_json::Value>()
        .await
        .map_err(|e| format!("Failed to parse RPC pool response: {}", e))?;

    if let Some(err) = json.get("error") {
        return Err(format!("RPC error response: {}", err));
    }

    let value = &json["result"]["value"];
    if value.is_null() {
        return Err(format!(
            "Canonical PumpSwap pool ({}) does not exist on-chain.",
            pool_pda
        ));
    }

    // Verify pool program owner
    let pool_owner = value["owner"].as_str().unwrap_or_default();
    if pool_owner != protocol_pumpswap::addresses::PUMP_AMM_PROGRAM.to_string() {
        return Err(format!(
            "PumpSwap pool account ({}) has unexpected owner: expected {}, got {}",
            pool_pda,
            protocol_pumpswap::addresses::PUMP_AMM_PROGRAM,
            pool_owner
        ));
    }

    let pool_slot = json["result"]["context"]["slot"].as_u64().unwrap_or(0);

    let data_b64 = value["data"][0]
        .as_str()
        .ok_or_else(|| "Missing base64 data for pool account".to_string())?;

    let pool_bytes = base64::engine::general_purpose::STANDARD
        .decode(data_b64)
        .map_err(|e| format!("Base64 decode error for pool: {}", e))?;

    let pool_state =
        protocol_pumpswap::pool::PumpSwapPoolState::try_from_slice(pool_pda, &pool_bytes)
            .map_err(|e| format!("Failed to decode PumpSwap pool state: {:?}", e))?;

    // Verify token pair mints inside pool state
    if pool_state.base_mint != *base_mint {
        return Err(format!(
            "PumpSwap pool base mint mismatch: expected {}, got {}",
            base_mint, pool_state.base_mint
        ));
    }
    if pool_state.quote_mint != *quote_mint {
        return Err(format!(
            "PumpSwap pool quote mint mismatch: expected {}, got {}",
            quote_mint, pool_state.quote_mint
        ));
    }

    // 2. Fetch vaults and fee config PDA via getMultipleAccounts
    let (fee_config_pda, _) = protocol_pumpswap::addresses::find_fee_config();
    let vault_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "getMultipleAccounts",
        "params": [
            [
                pool_state.base_account.to_string(),
                pool_state.quote_account.to_string(),
                fee_config_pda.to_string()
            ],
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let vault_res = client
        .post(rpc_url)
        .json(&vault_body)
        .send()
        .await
        .map_err(|e| format!("RPC vault fetch failed: {}", e))?;

    let vault_json = vault_res
        .json::<serde_json::Value>()
        .await
        .map_err(|e| format!("Failed to parse RPC vault response: {}", e))?;

    let vault_slot = vault_json["result"]["context"]["slot"]
        .as_u64()
        .unwrap_or(0);

    let accounts = vault_json["result"]["value"]
        .as_array()
        .ok_or_else(|| "Expected array of vault accounts".to_string())?;

    if accounts.len() < 2 || accounts[0].is_null() || accounts[1].is_null() {
        return Err("One or both pool vault accounts do not exist on-chain".to_string());
    }

    let parse_and_verify_vault = |acc: &serde_json::Value,
                                  expected_mint: &Pubkey,
                                  label: &str|
     -> Result<(u64, Pubkey), String> {
        let acc_owner = acc["owner"].as_str().unwrap_or_default();
        let token_program = if acc_owner == spl_token::id().to_string() {
            spl_token::id()
        } else if acc_owner == protocol_pump::addresses::TOKEN_2022_PROGRAM.to_string() {
            protocol_pump::addresses::TOKEN_2022_PROGRAM
        } else {
            return Err(format!(
                "{} vault account has unexpected program owner: {}",
                label, acc_owner
            ));
        };

        let b64 = acc["data"][0]
            .as_str()
            .ok_or_else(|| format!("Missing {} vault data", label))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("{} vault base64 decode error: {}", label, e))?;
        if bytes.len() < 72 {
            return Err(format!(
                "{} vault data too short for SPL Token account",
                label
            ));
        }

        let mint_bytes: [u8; 32] = bytes[0..32]
            .try_into()
            .map_err(|_| "Failed to parse vault mint")?;
        let vault_mint = Pubkey::new_from_array(mint_bytes);
        if vault_mint != *expected_mint {
            return Err(format!(
                "{} vault mint mismatch: expected {}, got {}",
                label, expected_mint, vault_mint
            ));
        }

        let owner_bytes: [u8; 32] = bytes[32..64]
            .try_into()
            .map_err(|_| "Failed to parse vault owner")?;
        let vault_owner = Pubkey::new_from_array(owner_bytes);
        if vault_owner != pool_pda {
            return Err(format!(
                "{} vault owner mismatch: expected pool {}, got {}",
                label, pool_pda, vault_owner
            ));
        }

        let amount_bytes: [u8; 8] = bytes[64..72]
            .try_into()
            .map_err(|_| "Failed to slice token amount".to_string())?;
        Ok((u64::from_le_bytes(amount_bytes), token_program))
    };

    let (base_reserve, base_token_program) =
        parse_and_verify_vault(&accounts[0], base_mint, "Base")?;
    let (quote_reserve, quote_token_program) =
        parse_and_verify_vault(&accounts[1], quote_mint, "Quote")?;

    // Derive active dynamic fee tier from fee config PDA and pool creator fee
    let mut parsed_fee_config: Option<protocol_pumpswap::pool::PumpSwapFeeConfig> = None;
    if accounts.len() >= 3 && !accounts[2].is_null() {
        let fee_acc = &accounts[2];
        let acc_owner = fee_acc["owner"].as_str().unwrap_or_default();
        if acc_owner == protocol_pumpswap::addresses::PUMP_FEE_PROGRAM.to_string() {
            if let Some(b64) = fee_acc["data"][0].as_str() {
                if let Ok(fee_bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    if let Ok(cfg) =
                        protocol_pumpswap::pool::PumpSwapFeeConfig::try_from_slice(&fee_bytes)
                    {
                        parsed_fee_config = Some(cfg);
                    }
                }
            }
        }
    }

    let effective_quote_for_fee = pool_state
        .effective_quote_reserve(quote_reserve)
        .unwrap_or(quote_reserve);
    let fee_bps = pool_state.derive_dynamic_fee_bps(
        parsed_fee_config.as_ref(),
        base_reserve,
        effective_quote_for_fee,
    );

    // 3. Verify cross-read slots against current slot with cluster drift protection
    let max_future_drift = crate::routes::compare::MAX_CROSS_READ_SLOT_DRIFT;
    if pool_slot > current_slot && pool_slot - current_slot > max_future_drift {
        return Err(format!(
            "PumpSwap pool state slot is in the future beyond allowed drift: pool slot {}, current slot {}",
            pool_slot, current_slot
        ));
    }
    if vault_slot > current_slot && vault_slot - current_slot > max_future_drift {
        return Err(format!(
            "PumpSwap vault state slot is in the future beyond allowed drift: vault slot {}, current slot {}",
            vault_slot, current_slot
        ));
    }
    let effective_current_slot = std::cmp::max(current_slot, std::cmp::max(pool_slot, vault_slot));
    let synchronized_slot = crate::routes::compare::verify_cross_read_slots(
        pool_slot,
        vault_slot,
        effective_current_slot,
    )
    .map_err(|e| format!("PumpSwap slot synchronization check failed: {}", e))?;

    Ok((
        pool_state,
        base_reserve,
        quote_reserve,
        base_token_program,
        quote_token_program,
        fee_bps,
        synchronized_slot,
    ))
}

