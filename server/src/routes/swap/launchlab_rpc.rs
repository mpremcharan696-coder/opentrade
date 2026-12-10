use base64::Engine;
use solana_sdk::pubkey::Pubkey;
use shared_types::swap::PreparedSwapCandidate;
pub async fn fetch_launchlab_pool_and_configs(
    rpc_url: &str,
    base_mint: &Pubkey,
    quote_mint: &Pubkey,
    pool_override: Option<&Pubkey>,
    current_slot: u64,
) -> Result<
    (
        protocol_launchlab::state::LaunchLabPoolState,
        u64,        // total_fee_rate_ppm
        Pubkey,     // base_token_program
        (u16, u64), // Token-2022 transfer fee (bps, max_fee)
        u64,        // synchronized_slot
    ),
    String,
> {
    if !protocol_launchlab::addresses::is_sol_quote(quote_mint) {
        return Err(format!(
            "Only SOL-quoted LaunchLab pools are supported in Phase 1 (got quote mint {})",
            quote_mint
        ));
    }

    let pool_pda = if let Some(p) = pool_override {
        *p
    } else {
        protocol_launchlab::addresses::derive_pool_address(base_mint, quote_mint).0
    };

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(4500))
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", e))?;

    // 1. Fetch pool state + base mint in a single slot-consistent call
    let first_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getMultipleAccounts",
        "params": [
            [pool_pda.to_string(), base_mint.to_string()],
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let first_res = client
        .post(rpc_url)
        .json(&first_body)
        .send()
        .await
        .map_err(|e| format!("RPC transport error fetching LaunchLab pool: {}", e))?;
    if !first_res.status().is_success() {
        return Err(format!(
            "RPC returned HTTP {} fetching LaunchLab pool",
            first_res.status()
        ));
    }
    let first_json: serde_json::Value = first_res
        .json()
        .await
        .map_err(|e| format!("RPC JSON parse error for LaunchLab pool: {}", e))?;
    if let Some(err) = first_json.get("error").filter(|e| !e.is_null()) {
        return Err(format!("RPC error fetching LaunchLab pool: {}", err));
    }

    let pool_slot = first_json["result"]["context"]["slot"]
        .as_u64()
        .ok_or_else(|| "Missing context slot in LaunchLab pool response".to_string())?;
    let first_vals = first_json["result"]["value"]
        .as_array()
        .ok_or_else(|| "Missing account array in LaunchLab pool response".to_string())?;
    if first_vals.len() < 2 || first_vals[0].is_null() {
        return Err(format!(
            "LaunchLab pool ({}) does not exist on-chain",
            pool_pda
        ));
    }
    if first_vals[1].is_null() {
        return Err(format!(
            "LaunchLab base mint ({}) does not exist on-chain",
            base_mint
        ));
    }

    let pool_owner = first_vals[0]["owner"].as_str().unwrap_or_default();
    if pool_owner != protocol_launchlab::addresses::LAUNCHLAB_PROGRAM.to_string() {
        return Err(format!(
            "LaunchLab pool ({}) has unexpected owner: expected {}, got {}",
            pool_pda,
            protocol_launchlab::addresses::LAUNCHLAB_PROGRAM,
            pool_owner
        ));
    }
    let pool_b64 = first_vals[0]["data"][0]
        .as_str()
        .ok_or_else(|| "Missing base64 data for LaunchLab pool".to_string())?;
    let pool_bytes = base64::engine::general_purpose::STANDARD
        .decode(pool_b64)
        .map_err(|e| format!("Base64 decode error for LaunchLab pool: {}", e))?;
    let pool_state =
        protocol_launchlab::state::LaunchLabPoolState::try_from_slice(pool_pda, &pool_bytes)
            .map_err(|e| format!("Failed to decode LaunchLab pool state: {}", e))?;

    if pool_state.status != 0 {
        return Err(format!(
            "LaunchLab pool ({}) is not active (status={}); curve graduated or migrated",
            pool_pda, pool_state.status
        ));
    }
    if pool_state.base_mint != *base_mint || pool_state.quote_mint != *quote_mint {
        return Err(format!(
            "LaunchLab pool mint mismatch: expected ({}, {}), got ({}, {})",
            base_mint, quote_mint, pool_state.base_mint, pool_state.quote_mint
        ));
    }

    let mint_owner = first_vals[1]["owner"].as_str().unwrap_or_default();
    let base_token_program =
        if mint_owner == protocol_launchlab::addresses::TOKEN_2022_PROGRAM.to_string() {
            protocol_launchlab::addresses::TOKEN_2022_PROGRAM
        } else if mint_owner == protocol_launchlab::addresses::TOKEN_PROGRAM.to_string() {
            protocol_launchlab::addresses::TOKEN_PROGRAM
        } else {
            return Err(format!(
                "Unsupported base mint token program owner: {}",
                mint_owner
            ));
        };

    let mint_b64 = first_vals[1]["data"][0]
        .as_str()
        .ok_or_else(|| "Missing base64 data for LaunchLab base mint".to_string())?;
    let mint_bytes = base64::engine::general_purpose::STANDARD
        .decode(mint_b64)
        .map_err(|e| format!("Base64 decode error for base mint: {}", e))?;
    let transfer_fee =
        protocol_launchlab::state::inspect_mint_transfer_fee_and_extensions(&mint_bytes)
            .map_err(|e| format!("Unsupported LaunchLab mint extension: {}", e))?;

    // 2. Fetch GlobalConfig, PlatformConfig, base_vault, and quote_vault
    let second_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "getMultipleAccounts",
        "params": [
            [
                pool_state.global_config.to_string(),
                pool_state.platform_config.to_string(),
                pool_state.base_vault.to_string(),
                pool_state.quote_vault.to_string()
            ],
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let second_res = client
        .post(rpc_url)
        .json(&second_body)
        .send()
        .await
        .map_err(|e| {
            format!(
                "RPC transport error fetching LaunchLab configs/vaults: {}",
                e
            )
        })?;
    if !second_res.status().is_success() {
        return Err(format!(
            "RPC returned HTTP {} fetching LaunchLab configs/vaults",
            second_res.status()
        ));
    }
    let second_json: serde_json::Value = second_res
        .json()
        .await
        .map_err(|e| format!("RPC JSON parse error for LaunchLab configs: {}", e))?;
    if let Some(err) = second_json.get("error").filter(|e| !e.is_null()) {
        return Err(format!("RPC error fetching LaunchLab configs: {}", err));
    }

    let cfg_slot = second_json["result"]["context"]["slot"]
        .as_u64()
        .ok_or_else(|| "Missing context slot in LaunchLab configs response".to_string())?;
    let sync_slot =
        crate::routes::compare::verify_cross_read_slots(pool_slot, cfg_slot, current_slot)
            .map_err(|e| format!("LaunchLab slot synchronization check failed: {}", e))?;

    let second_vals = second_json["result"]["value"]
        .as_array()
        .ok_or_else(|| "Missing account array in LaunchLab configs response".to_string())?;
    if second_vals.len() < 4 || second_vals.iter().any(|v| v.is_null()) {
        return Err(
            "LaunchLab global_config, platform_config, or vault account missing on-chain"
                .to_string(),
        );
    }

    let expected_prog = protocol_launchlab::addresses::LAUNCHLAB_PROGRAM.to_string();
    if second_vals[0]["owner"].as_str().unwrap_or_default() != expected_prog {
        return Err("LaunchLab global_config has unexpected owner".to_string());
    }
    if second_vals[1]["owner"].as_str().unwrap_or_default() != expected_prog {
        return Err("LaunchLab platform_config has unexpected owner".to_string());
    }

    let global_b64 = second_vals[0]["data"][0]
        .as_str()
        .ok_or_else(|| "Missing global_config data".to_string())?;
    let global_bytes = base64::engine::general_purpose::STANDARD
        .decode(global_b64)
        .map_err(|e| format!("Base64 decode error for global_config: {}", e))?;
    let global_cfg =
        protocol_launchlab::state::LaunchLabGlobalConfig::try_from_slice(&global_bytes)
            .map_err(|e| format!("Failed to decode LaunchLab GlobalConfig: {}", e))?;
    if global_cfg.curve_type != 0 {
        return Err(format!(
            "Unsupported LaunchLab curve_type {} (only constant-product curve_type=0 supported)",
            global_cfg.curve_type
        ));
    }
    if global_cfg.quote_mint != pool_state.quote_mint {
        return Err("LaunchLab GlobalConfig quote_mint does not match PoolState".to_string());
    }

    let platform_b64 = second_vals[1]["data"][0]
        .as_str()
        .ok_or_else(|| "Missing platform_config data".to_string())?;
    let platform_bytes = base64::engine::general_purpose::STANDARD
        .decode(platform_b64)
        .map_err(|e| format!("Base64 decode error for platform_config: {}", e))?;
    let platform_cfg =
        protocol_launchlab::state::LaunchLabPlatformConfig::try_from_slice(&platform_bytes)
            .map_err(|e| format!("Failed to decode LaunchLab PlatformConfig: {}", e))?;

    let expected_base_vault =
        protocol_launchlab::addresses::derive_pool_vault(&pool_pda, base_mint).0;
    let expected_quote_vault =
        protocol_launchlab::addresses::derive_pool_vault(&pool_pda, quote_mint).0;
    if pool_state.base_vault != expected_base_vault
        || pool_state.quote_vault != expected_quote_vault
    {
        return Err("LaunchLab pool vault PDAs do not match derived vault addresses".to_string());
    }

    let total_fee_rate_ppm =
        protocol_launchlab::curve_math::total_curve_fee_rate_ppm(&global_cfg, &platform_cfg)
            .map_err(|e| format!("LaunchLab fee rate error: {}", e))?;

    Ok((
        pool_state,
        total_fee_rate_ppm,
        base_token_program,
        transfer_fee,
        sync_slot,
    ))
}


/// Handler for `POST /api/v1/swap/prepare`.

pub(super) async fn fetch_launchlab_creator_fee_vault_from_rpc(
    rpc_url: &str,
    candidate: &PreparedSwapCandidate,
) -> Result<Pubkey, String> {
    let pool_key = candidate.pool_address.as_deref().ok_or("candidate has no pool address")?
        .parse::<Pubkey>().map_err(|e| format!("invalid pool address: {}", e))?;
    let input_mint = candidate.input_mint.parse::<Pubkey>().map_err(|e| format!("invalid input mint: {}", e))?;
    let output_mint = candidate.output_mint.parse::<Pubkey>().map_err(|e| format!("invalid output mint: {}", e))?;
    let (base_mint, quote_mint) = if input_mint == protocol_launchlab::addresses::WSOL_MINT {
        (output_mint, input_mint)
    } else { (input_mint, output_mint) };
    if quote_mint != protocol_launchlab::addresses::WSOL_MINT {
        return Err("only WSOL-quoted pools are supported".into());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(5000))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;
    let (owner, bytes, _slot) =
        crate::solana_rpc::get_account_info_raw(&client, rpc_url, &pool_key).await?;
    if owner != protocol_launchlab::addresses::LAUNCHLAB_PROGRAM {
        return Err(format!("unexpected pool owner {}", owner));
    }
    let pool = protocol_launchlab::state::LaunchLabPoolState::try_from_slice(pool_key, &bytes)
        .map_err(|e| format!("pool state decode failed: {}", e))?;
    if pool.status != 0 || pool.base_mint != base_mint || pool.quote_mint != quote_mint {
        return Err("pool is inactive or its mints do not match the candidate".into());
    }
    Ok(protocol_launchlab::addresses::derive_creator_fee_vault(&pool.creator, &pool.quote_mint).0)
}
