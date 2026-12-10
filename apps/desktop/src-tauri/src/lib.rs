//! Tauri 2 desktop application commands and security boundary.

pub mod keystore;
pub mod limit_orders;
pub mod submission;


use keystore::{encrypt_keypair, list_wallets, save_keystore, WalletSummary};
use shared_types::fee::FeeTier;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Keypair;
use std::path::PathBuf;

fn get_wallet_dir() -> PathBuf {
    let mut dir = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("./data"));
    dir.push("axiom-trading-terminal");
    dir.push("wallets");
    dir
}

/// Create a new Solana wallet, encrypt it locally with password, and store to disk.
#[tauri::command]
fn create_new_wallet(label: String, password: String) -> Result<WalletSummary, String> {
    if password.len() < 8 {
        return Err("Password must be at least 8 characters long".to_string());
    }

    let keypair = Keypair::new();
    let keystore = encrypt_keypair(&keypair, &label, &password)
        .map_err(|e| format!("Keystore encryption error: {}", e))?;

    let dir = get_wallet_dir();
    save_keystore(&keystore, &dir).map_err(|e| format!("Failed to save keystore: {}", e))?;

    Ok(WalletSummary {
        pubkey: keystore.pubkey,
        label: keystore.label,
        is_default: true,
    })
}

/// Import an existing private key (base58 encoded or JSON byte array), encrypt it, and save to disk.
#[tauri::command]
fn import_wallet_private_key(
    secret_base58: String,
    label: String,
    password: String,
) -> Result<WalletSummary, String> {
    if password.len() < 8 {
        return Err("Password must be at least 8 characters long".to_string());
    }

    let trimmed = secret_base58.trim().trim_matches('"').trim();

    let secret_bytes = if trimmed.starts_with('[') && trimmed.ends_with(']') {
        serde_json::from_str::<Vec<u8>>(trimmed)
            .map_err(|e| format!("Invalid JSON byte array key: {}", e))?
    } else {
        bs58::decode(trimmed)
            .into_vec()
            .map_err(|e| format!("Invalid base58 private key: {}", e))?
    };

    let keypair = if secret_bytes.len() == 64 {
        Keypair::try_from(secret_bytes.as_slice())
            .map_err(|e| format!("Invalid 64-byte keypair: {}", e))?
    } else if secret_bytes.len() == 32 {
        let seed: [u8; 32] = secret_bytes
            .as_slice()
            .try_into()
            .map_err(|_| "Failed to convert 32-byte seed".to_string())?;
        Keypair::new_from_array(seed)
    } else {
        return Err(format!(
            "Invalid key length ({} bytes). Expected 32-byte seed or 64-byte keypair",
            secret_bytes.len()
        ));
    };

    let keystore = encrypt_keypair(&keypair, &label, &password)
        .map_err(|e| format!("Keystore encryption error: {}", e))?;

    let dir = get_wallet_dir();
    save_keystore(&keystore, &dir).map_err(|e| format!("Failed to save keystore: {}", e))?;

    Ok(WalletSummary {
        pubkey: keystore.pubkey,
        label: keystore.label,
        is_default: true,
    })
}

/// List all wallets stored locally.
#[tauri::command]
fn list_local_wallets() -> Result<Vec<WalletSummary>, String> {
    let dir = get_wallet_dir();
    list_wallets(&dir).map_err(|e| format!("Failed to list wallets: {}", e))
}

/// Validate a trade intent against local security bounds and produce a TradePreview.
///
/// Independently validates that:
/// 1. The signer matches the local wallet.
/// 2. Platform fee recipient matches our configured treasury, NOT an arbitrary wallet from the intent.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LiveTokenData {
    pub symbol: String,
    pub name: String,
    pub mint: String,
    pub price_sol: f64,
    pub price_usd: f64,
    pub mcap_usd: f64,
    pub volume_24h: f64,
    pub change_24h: f64,
    pub dex_id: String,
    pub pair_address: String,
    pub image_url: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TokenBalanceSummary {
    pub mint: String,
    pub amount_atomic: u64,
    pub decimals: u8,
    pub ui_amount: f64,
    pub ui_amount_string: String,
}

/// Query real on-chain SOL balance for a given wallet address.
#[tauri::command]
async fn get_wallet_balance(pubkey: String, rpc_url: Option<String>) -> Result<f64, String> {
    let rpc = rpc_url.unwrap_or_else(|| PUBLIC_SOLANA_RPC.to_string());
    let client = reqwest::Client::new();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getBalance",
        "params": [
            pubkey,
            { "commitment": "confirmed" }
        ]
    });
    let res = client
        .post(&rpc)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC request failed: {}", e))?;
    let json: serde_json::Value = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse RPC response: {}", e))?;
    if let Some(err) = json.get("error") {
        return Err(format!("RPC error: {}", err));
    }
    let lamports = json["result"]["value"].as_u64().unwrap_or(0);
    Ok(lamports as f64 / 1_000_000_000.0)
}

/// Query real on-chain SPL token balance for a given wallet address and token mint.
#[tauri::command]
async fn get_token_balance(
    pubkey: String,
    mint: String,
    rpc_url: Option<String>,
) -> Result<TokenBalanceSummary, String> {
    let rpc = rpc_url.unwrap_or_else(|| PUBLIC_SOLANA_RPC.to_string());
    let client = reqwest::Client::new();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getTokenAccountsByOwner",
        "params": [
            pubkey,
            { "mint": mint },
            { "encoding": "jsonParsed", "commitment": "confirmed" }
        ]
    });

    let res = client
        .post(&rpc)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC request failed: {}", e))?;

    let json: serde_json::Value = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse RPC response: {}", e))?;

    if let Some(err) = json.get("error") {
        return Err(format!("RPC error: {}", err));
    }

    let mut total_atomic: u64 = 0;
    let mut decimals: u8 = 0;
    let mut total_ui_amount: f64 = 0.0;

    if let Some(accounts) = json["result"]["value"].as_array() {
        for acc in accounts {
            let info = &acc["account"]["data"]["parsed"]["info"]["tokenAmount"];
            let mut atomic_val: u64 = 0;
            if let Some(amt_str) = info["amount"].as_str() {
                if let Ok(atomic) = amt_str.parse::<u64>() {
                    atomic_val = atomic;
                    total_atomic = total_atomic.saturating_add(atomic);
                }
            }
            let dec = info["decimals"].as_u64().unwrap_or(0) as u8;
            decimals = dec;

            let ui_amt = if let Some(ui) = info["uiAmount"].as_f64() {
                ui
            } else if let Some(ui_str) = info["uiAmountString"].as_str().and_then(|s| s.parse::<f64>().ok()) {
                ui_str
            } else if dec > 0 {
                (atomic_val as f64) / 10f64.powi(dec as i32)
            } else {
                atomic_val as f64
            };
            total_ui_amount += ui_amt;
        }
    }

    let ui_amount_string = if total_atomic == 0 {
        "0".to_string()
    } else if decimals == 0 {
        total_atomic.to_string()
    } else {
        let factor = 10u64.pow(decimals as u32);
        let whole = total_atomic / factor;
        let frac = total_atomic % factor;
        if frac == 0 {
            whole.to_string()
        } else {
            let frac_str = format!("{:0width$}", frac, width = decimals as usize);
            let trimmed = frac_str.trim_end_matches('0');
            format!("{}.{}", whole, trimmed)
        }
    };

    Ok(TokenBalanceSummary {
        mint,
        amount_atomic: total_atomic,
        decimals,
        ui_amount: total_ui_amount,
        ui_amount_string,
    })
}

/// Query all SPL token accounts owned by a wallet with non-zero balances.
#[tauri::command]
async fn get_wallet_token_accounts(
    pubkey: String,
    rpc_url: Option<String>,
) -> Result<Vec<TokenBalanceSummary>, String> {
    let rpc = rpc_url.unwrap_or_else(|| PUBLIC_SOLANA_RPC.to_string());
    let client = reqwest::Client::new();

    // Query standard SPL Token program accounts with confirmed commitment
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getTokenAccountsByOwner",
        "params": [
            pubkey,
            { "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA" },
            { "encoding": "jsonParsed", "commitment": "confirmed" }
        ]
    });

    let res = client
        .post(&rpc)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC request failed: {}", e))?;

    let json: serde_json::Value = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse RPC response: {}", e))?;

    if let Some(err) = json.get("error") {
        return Err(format!("RPC error: {}", err));
    }

    let mut token_map: std::collections::HashMap<String, (u64, u8, f64)> = std::collections::HashMap::new();

    if let Some(accounts) = json["result"]["value"].as_array() {
        for acc in accounts {
            let info = &acc["account"]["data"]["parsed"]["info"];
            let mint = info["mint"].as_str().unwrap_or("").to_string();
            if mint.is_empty() {
                continue;
            }
            let token_amount = &info["tokenAmount"];
            let atomic = token_amount["amount"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let dec = token_amount["decimals"].as_u64().unwrap_or(0) as u8;
            let ui_amt = if let Some(ui) = token_amount["uiAmount"].as_f64() {
                ui
            } else if let Some(ui_str) = token_amount["uiAmountString"].as_str().and_then(|s| s.parse::<f64>().ok()) {
                ui_str
            } else if dec > 0 {
                (atomic as f64) / 10f64.powi(dec as i32)
            } else {
                atomic as f64
            };

            if atomic > 0 {
                let entry = token_map.entry(mint).or_insert((0, dec, 0.0));
                entry.0 = entry.0.saturating_add(atomic);
                entry.1 = dec;
                entry.2 += ui_amt;
            }
        }
    }

    // Also query Token-2022 program accounts with confirmed commitment
    let body_2022 = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "getTokenAccountsByOwner",
        "params": [
            pubkey,
            { "programId": "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb" },
            { "encoding": "jsonParsed", "commitment": "confirmed" }
        ]
    });

    if let Ok(res_2022) = client.post(&rpc).json(&body_2022).send().await {
        if let Ok(json_2022) = res_2022.json::<serde_json::Value>().await {
            if let Some(accounts_2022) = json_2022["result"]["value"].as_array() {
                for acc in accounts_2022 {
                    let info = &acc["account"]["data"]["parsed"]["info"];
                    let mint = info["mint"].as_str().unwrap_or("").to_string();
                    if mint.is_empty() {
                        continue;
                    }
                    let token_amount = &info["tokenAmount"];
                    let atomic = token_amount["amount"]
                        .as_str()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let dec = token_amount["decimals"].as_u64().unwrap_or(0) as u8;
                    let ui_amt = if let Some(ui) = token_amount["uiAmount"].as_f64() {
                        ui
                    } else if let Some(ui_str) = token_amount["uiAmountString"].as_str().and_then(|s| s.parse::<f64>().ok()) {
                        ui_str
                    } else if dec > 0 {
                        (atomic as f64) / 10f64.powi(dec as i32)
                    } else {
                        atomic as f64
                    };

                    if atomic > 0 {
                        let entry = token_map.entry(mint).or_insert((0, dec, 0.0));
                        entry.0 = entry.0.saturating_add(atomic);
                        entry.1 = dec;
                        entry.2 += ui_amt;
                    }
                }
            }
        }
    }

    let summaries = token_map
        .into_iter()
        .map(|(mint, (atomic, decimals, ui_amount))| {
            let ui_amount_string = if decimals == 0 {
                atomic.to_string()
            } else {
                let factor = 10u64.pow(decimals as u32);
                let whole = atomic / factor;
                let frac = atomic % factor;
                if frac == 0 {
                    whole.to_string()
                } else {
                    let frac_str = format!("{:0width$}", frac, width = decimals as usize);
                    let trimmed = frac_str.trim_end_matches('0');
                    format!("{}.{}", whole, trimmed)
                }
            };
            TokenBalanceSummary {
                mint,
                amount_atomic: atomic,
                decimals,
                ui_amount,
                ui_amount_string,
            }
        })
        .collect();

    Ok(summaries)
}

/// Fetch real-time SOL / USD market price.
#[tauri::command]
async fn fetch_live_sol_price() -> Result<f64, String> {
    let client = reqwest::Client::new();
    let res = client
        .get("https://api.binance.com/api/v3/ticker/price?symbol=SOLUSDT")
        .send()
        .await
        .map_err(|e| format!("Failed to fetch SOL price: {}", e))?;
    let json: serde_json::Value = res
        .json()
        .await
        .map_err(|e| format!("Failed to parse price JSON: {}", e))?;
    let price_str = json["price"].as_str().unwrap_or("0");
    price_str
        .parse::<f64>()
        .map_err(|e| format!("Invalid price: {}", e))
}

/// Search live Solana tokens from DexScreener by query, symbol, or contract address.
#[tauri::command]
async fn search_live_tokens(query: String) -> Result<Vec<LiveTokenData>, String> {
    let client = reqwest::Client::new();
    let q = if query.trim().is_empty() {
        "solana"
    } else {
        query.trim()
    };
    let url = format!("https://api.dexscreener.com/latest/dex/search?q={}", q);
    let res = client
        .get(&url)
        .header("User-Agent", "Mozilla/5.0")
        .send()
        .await
        .map_err(|e| format!("Search request failed: {}", e))?;
    let json: serde_json::Value = res
        .json()
        .await
        .map_err(|e| format!("Invalid search JSON: {}", e))?;

    let mut tokens = Vec::new();
    if let Some(pairs) = json["pairs"].as_array() {
        for p in pairs {
            if p["chainId"].as_str() == Some("solana") {
                let base = &p["baseToken"];
                let symbol = base["symbol"].as_str().unwrap_or("UNKNOWN").to_string();
                let name = base["name"].as_str().unwrap_or(&symbol).to_string();
                let mint = base["address"].as_str().unwrap_or("").to_string();
                let price_usd = p["priceUsd"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let price_sol = p["priceNative"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let mcap_usd = p["marketCap"]
                    .as_f64()
                    .or_else(|| p["fdv"].as_f64())
                    .unwrap_or(0.0);
                let volume_24h = p["volume"]["h24"].as_f64().unwrap_or(0.0);
                let change_24h = p["priceChange"]["h24"].as_f64().unwrap_or(0.0);
                let dex_id = p["dexId"].as_str().unwrap_or("raydium").to_string();
                let pair_address = p["pairAddress"].as_str().unwrap_or("").to_string();
                let image_url = p["info"]["imageUrl"].as_str().map(|s| s.to_string());

                if !mint.is_empty() && !tokens.iter().any(|t: &LiveTokenData| t.mint == mint) {
                    tokens.push(LiveTokenData {
                        symbol,
                        name,
                        mint,
                        price_sol,
                        price_usd,
                        mcap_usd,
                        volume_24h,
                        change_24h,
                        dex_id,
                        pair_address,
                        image_url,
                    });
                }
                if tokens.len() >= 30 {
                    break;
                }
            }
        }
    }
    Ok(tokens)
}

/// Ping Axum strategy server health.
#[tauri::command]
async fn check_server_health(server_url: Option<String>) -> Result<bool, String> {
    let base_url = server_url.unwrap_or_else(|| "http://127.0.0.1:8080".to_string());
    let endpoint = format!("{}/health", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
        .unwrap_or_default();
    match client.get(&endpoint).send().await {
        Ok(res) => Ok(res.status().is_success()),
        Err(_) => Ok(false),
    }
}

/// Request an unsigned trade intent from the Axum strategy server.
/// Fails explicitly if the server is unreachable or returns an error.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct CompareRoutesParams {
    pub mint: String,
    pub side: String,
    pub amount_atomic: u64,
    pub fee_tier: Option<FeeTier>,
    #[serde(default)]
    pub min_liquidity_usd: Option<f64>,
    #[serde(default)]
    pub min_volume_usd: Option<f64>,
}

/// Request live read-only best-route comparison from the Axum strategy server.
#[tauri::command]
async fn compare_routes_command(
    params: CompareRoutesParams,
    server_url: Option<String>,
) -> Result<serde_json::Value, String> {
    let base_url = server_url.unwrap_or_else(|| "http://127.0.0.1:8080".to_string());
    let endpoint = format!("{}/api/v1/routes/compare", base_url.trim_end_matches('/'));

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(10000))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    match client.post(&endpoint).json(&params).send().await {
        Ok(res) if res.status().is_success() => {
            let data = res
                .json::<serde_json::Value>()
                .await
                .map_err(|e| format!("Failed to parse route comparison response: {}", e))?;
            Ok(data)
        }
        Ok(res) => {
            let status = res.status();
            let err_text = res.text().await.unwrap_or_default();
            Err(format!("Route comparator error ({}): {}", status, err_text))
        }
        Err(e) => Err(format!(
            "Strategy server at {} is unreachable ({}). Route comparison unavailable.",
            endpoint, e
        )),
    }
}

pub const PUBLIC_SOLANA_RPC: &str = "https://api.mainnet-beta.solana.com";

pub fn is_custom_rpc(rpc_url: &str) -> bool {
    let trimmed = rpc_url.trim();
    !trimmed.is_empty() && !trimmed.contains("api.mainnet-beta.solana.com")
}

/// Prepare an unsigned swap transaction candidate and independently validate/simulate it natively in Rust.
#[tauri::command]
async fn prepare_and_validate_swap_command(
    params: shared_types::swap::PrepareSwapRequest,
    expected_signer: String,
    server_url: Option<String>,
    rpc_url: Option<String>,
) -> Result<shared_types::swap::SwapValidationResult, String> {
    let signer = expected_signer
        .parse::<Pubkey>()
        .map_err(|e| format!("Invalid expected signer: {}", e))?;

    let base_url = server_url.unwrap_or_else(|| "http://127.0.0.1:8080".to_string());
    let endpoint = format!("{}/api/v1/swap/prepare", base_url.trim_end_matches('/'));

    let rpc = rpc_url.unwrap_or_else(|| PUBLIC_SOLANA_RPC.to_string());

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(8000))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    let res = match client.post(&endpoint).json(&params).send().await {
        Ok(r) => r,
        Err(e) => {
            return Err(format!(
                "Strategy server at {} is unreachable ({}). Cannot prepare transaction candidate.",
                endpoint, e
            ));
        }
    };

    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        return Err(format!("Strategy server error ({}): {}", status, body));
    }

    let candidate = res
        .json::<shared_types::swap::PreparedSwapCandidate>()
        .await
        .map_err(|e| format!("Failed to parse candidate from server: {}", e))?;

    let effective_tier = match params.fee_tier {
        Some(shared_types::fee::FeeTier::UserRpc) => {
            if is_custom_rpc(&rpc) {
                shared_types::fee::FeeTier::UserRpc
            } else {
                shared_types::fee::FeeTier::Default
            }
        }
        Some(shared_types::fee::FeeTier::Default) | None => shared_types::fee::FeeTier::Default,
    };

    let fee_config = shared_types::fee::FeeConfig {
        version: 1,
        fee_wallet: shared_types::fee::CONFIGURED_PLATFORM_TREASURY,
        tier: effective_tier,
    };

    // Run independent native validation and read-only RPC simulation in native Rust desktop app!
    let mut validation_result = transaction_validation::validator::validate_and_simulate_swap_candidate(
        &candidate,
        &signer,
        &fee_config,
        &rpc,
    )
    .await;
    validation_result.candidate = Some(candidate);

    Ok(validation_result)
}

/// Phase 4 & 5: Sign an independently validated candidate locally, submit to the server for fee validation and Helius broadcast, and track confirmation.
#[tauri::command]
async fn sign_and_submit_swap_candidate_command(
    candidate: shared_types::swap::PreparedSwapCandidate,
    expected_signer: String,
    password: String,
    cluster_safety_confirmed: bool,
    fee_tier: Option<shared_types::fee::FeeTier>,
    server_url: Option<String>,
    rpc_url: Option<String>,
) -> Result<shared_types::swap::SwapSubmissionResult, String> {
    let rpc_endpoint = rpc_url.unwrap_or_else(|| PUBLIC_SOLANA_RPC.to_string());
    let rpc = submission::HttpSolanaRpc::new(rpc_endpoint.clone());
    let dir = get_wallet_dir();

    let effective_tier = match fee_tier {
        Some(shared_types::fee::FeeTier::UserRpc) => {
            if is_custom_rpc(&rpc_endpoint) {
                shared_types::fee::FeeTier::UserRpc
            } else {
                shared_types::fee::FeeTier::Default
            }
        }
        Some(shared_types::fee::FeeTier::Default) | None => shared_types::fee::FeeTier::Default,
    };

    // If server_url is provided, execute the server-validated workflow:
    // 1. Sign locally in client (private key NEVER sent to server).
    // 2. Send signed transaction to server.
    // 3. Server validates platform fee transfer to treasury and broadcasts via Helius RPC.
    // 4. Client tracks confirmation status.
    if let Some(srv_url) = server_url {
        let (signed_tx_base64, signature_str) = match submission::sign_swap_candidate_locally(
            &candidate,
            &expected_signer,
            &password,
            cluster_safety_confirmed,
            &dir,
            Some(effective_tier),
            &rpc,
        )
        .await
        {
            Ok(res) => res,
            Err(fail_res) => return Ok(fail_res),
        };

        // Send signed transaction to server for fee verification & Helius submission
        let server_result = match submission::submit_signed_swap_candidate_to_server(
            &srv_url,
            &signed_tx_base64,
            &candidate,
            &expected_signer,
        )
        .await
        {
            Ok(res) => res,
            Err(e) => {
                return Ok(shared_types::swap::SwapSubmissionResult {
                    status: shared_types::swap::SwapExecutionStatus::Failed,
                    signature: Some(signature_str.clone()),
                    slot: None,
                    confirmations: None,
                    error: Some(format!("Server fee verification and broadcast failed: {}", e)),
                    logs: Vec::new(),
                    explorer_url: Some(format!("https://solscan.io/tx/{}", signature_str)),
                    blockhash_expired: false,
                });
            }
        };

        // If submitted by server, track confirmation status on Solana cluster
        if server_result.status == shared_types::swap::SwapExecutionStatus::Submitted {
            let confirmed = submission::confirm_transaction_status_with_rebroadcast(
                &signature_str,
                candidate.last_valid_block_height,
                &rpc,
                45,
                1500,
                Some(&signed_tx_base64),
            )
            .await;
            return Ok(confirmed);
        }

        return Ok(server_result);
    }

    let result = submission::sign_and_submit_swap_candidate(
        &candidate,
        &expected_signer,
        &password,
        cluster_safety_confirmed,
        &dir,
        Some(effective_tier),
        &rpc,
        45,   // 45 seconds polling timeout
        1500, // 1.5 seconds polling interval
    )
    .await;

    Ok(result)
}

/// Phase 4: Query on-chain status of an existing submitted transaction signature.
#[tauri::command]
async fn query_swap_status_command(
    signature: String,
    last_valid_block_height: u64,
    rpc_url: Option<String>,
) -> Result<shared_types::swap::SwapSubmissionResult, String> {
    let rpc_endpoint = rpc_url.unwrap_or_else(|| PUBLIC_SOLANA_RPC.to_string());
    let rpc = submission::HttpSolanaRpc::new(rpc_endpoint);

    let result = submission::confirm_transaction_status(
        &signature,
        last_valid_block_height,
        &rpc,
        30,
        1500,
    )
    .await;

    Ok(result)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .invoke_handler(tauri::generate_handler![
            create_new_wallet,
            import_wallet_private_key,
            list_local_wallets,
            get_wallet_balance,
            get_token_balance,
            get_wallet_token_accounts,
            fetch_live_sol_price,
            search_live_tokens,
            check_server_health,
            compare_routes_command,
            prepare_and_validate_swap_command,
            sign_and_submit_swap_candidate_command,
            query_swap_status_command,
            // Limit order commands
            limit_orders::create_limit_order_command,
            limit_orders::list_limit_orders_command,
            limit_orders::cancel_limit_order_command,
            limit_orders::send_limit_order_heartbeat_command,
            limit_orders::poll_pending_limit_signatures_command,
            limit_orders::sign_and_submit_limit_order_locally_command,
            limit_orders::provision_mode2_dedicated_wallet_command,
            limit_orders::unlock_limit_order_signer_command,
            limit_orders::lock_limit_order_signer_command,
            limit_orders::revoke_mode2_authority_command,
            limit_orders::get_mode2_audit_log_command
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

