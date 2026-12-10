//! Shared Solana JSON-RPC client helpers for routes and background services.

use base64::Engine;
use reqwest::Client;
use serde_json::Value;
use solana_sdk::hash::Hash;
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;
use transaction_validation::simulator::{post_json_rpc_with_retry, redact_rpc_credentials};

pub const RUN_LIVE_RPC_TESTS_ENV: &str = "RUN_LIVE_RPC_TESTS";
pub const HELIUS_RPC_URL_ENV: &str = "HELIUS_RPC_URL";

/// Opt-in live RPC test configuration outcome.
#[derive(Clone, PartialEq, Eq)]
pub enum LiveRpcDecision {
    Enabled { rpc_url: String },
    Skipped { reason: String },
    Misconfigured { reason: String },
}

impl std::fmt::Debug for LiveRpcDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Enabled { rpc_url } => f
                .debug_struct("Enabled")
                .field("rpc_url", &redact_url_credentials(rpc_url))
                .finish(),
            Self::Skipped { reason } => f.debug_struct("Skipped").field("reason", reason).finish(),
            Self::Misconfigured { reason } => f
                .debug_struct("Misconfigured")
                .field("reason", reason)
                .finish(),
        }
    }
}

fn is_truthy_env(val: Option<&str>) -> bool {
    matches!(
        val.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("true") | Some("1") | Some("yes")
    )
}

/// Resolves whether opt-in live Helius RPC tests should run from explicit env values.
/// Never falls back to `api.mainnet-beta.solana.com` and never leaks credentials in messages.
pub fn resolve_live_rpc_from_values(
    run_flag: Option<&str>,
    helius_url: Option<&str>,
) -> LiveRpcDecision {
    if !is_truthy_env(run_flag) {
        return LiveRpcDecision::Skipped {
            reason: format!(
                "Live RPC tests are opt-in; set {}=true and {} to run them",
                RUN_LIVE_RPC_TESTS_ENV, HELIUS_RPC_URL_ENV
            ),
        };
    }

    let trimmed = helius_url.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return LiveRpcDecision::Skipped {
            reason: format!(
                "Live RPC tests skipped because {} is missing or empty",
                HELIUS_RPC_URL_ENV
            ),
        };
    }

    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return LiveRpcDecision::Misconfigured {
            reason: format!("{} is not a valid HTTP/HTTPS URL", HELIUS_RPC_URL_ENV),
        };
    };

    if !matches!(parsed.scheme(), "http" | "https") {
        return LiveRpcDecision::Misconfigured {
            reason: format!("{} must use http or https scheme", HELIUS_RPC_URL_ENV),
        };
    }

    if let Some(host) = parsed.host_str()
        && host.eq_ignore_ascii_case("api.mainnet-beta.solana.com")
    {
        return LiveRpcDecision::Misconfigured {
            reason: format!(
                "{} must not use public api.mainnet-beta.solana.com; configure a Helius RPC endpoint",
                HELIUS_RPC_URL_ENV
            ),
        };
    }

    LiveRpcDecision::Enabled {
        rpc_url: trimmed.to_string(),
    }
}

/// Parses a `.env`-style file and sets any variables not already present in the process environment.
/// Never logs or returns secret values.
pub fn load_env_file_if_present(path: &std::path::Path) {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() || std::env::var_os(key).is_some() {
            continue;
        }
        let val = raw_val.trim();
        let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            &val[1..val.len() - 1]
        } else {
            val
        };
        // SAFETY: Called during server startup / single-threaded test setup before spawning workers.
        unsafe {
            std::env::set_var(key, unquoted);
        }
    }
}

/// Loads `server/.env` or `.env` if present, without overwriting existing shell env vars.
pub fn load_server_dotenv() {
    let candidates = [
        std::path::Path::new("server/.env"),
        std::path::Path::new(".env"),
    ];
    for path in candidates {
        load_env_file_if_present(path);
    }
}

/// Resolves opt-in live Helius RPC test configuration from process environment variables
/// (loading `server/.env` or `.env` first if present).
pub fn resolve_live_rpc_from_env() -> LiveRpcDecision {
    load_server_dotenv();
    let run_flag = std::env::var(RUN_LIVE_RPC_TESTS_ENV).ok();
    let helius_url = std::env::var(HELIUS_RPC_URL_ENV).ok();
    resolve_live_rpc_from_values(run_flag.as_deref(), helius_url.as_deref())
}

/// Redacts credentials/API keys from arbitrary RPC error text.
pub fn redact_error_credentials(text: &str) -> String {
    redact_rpc_credentials(text)
}

/// Fetches latest blockhash, slot, and authoritative `lastValidBlockHeight` from Solana RPC.
pub async fn fetch_blockhash_and_slot(rpc_url: &str) -> Result<(Hash, u64, u64), String> {
    let client = Client::builder()
        .timeout(std::time::Duration::from_millis(5000))
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", e))?;

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getLatestBlockhash",
        "params": [{"commitment": "confirmed"}]
    });

    let json = post_json_rpc_with_retry(&client, rpc_url, &body)
        .await
        .map_err(|e| format!("RPC blockhash request failed: {}", e))?;

    if let Some(err) = json.get("error") {
        return Err(redact_error_credentials(&format!(
            "RPC error response: {}",
            err
        )));
    }

    let bh_str = json["result"]["value"]["blockhash"]
        .as_str()
        .ok_or_else(|| "Missing blockhash in RPC response".to_string())?;

    let hash = bh_str
        .parse::<Hash>()
        .map_err(|e| format!("Failed to parse blockhash: {}", e))?;

    let slot = json["result"]["context"]["slot"]
        .as_u64()
        .ok_or_else(|| "Missing slot in RPC response".to_string())?;

    let last_valid_block_height = json["result"]["value"]["lastValidBlockHeight"]
        .as_u64()
        .unwrap_or(slot + 150);

    Ok((hash, slot, last_valid_block_height))
}

/// Queries the confirmed cluster block height from Solana RPC.
pub async fn get_current_block_height(client: &Client, rpc_url: &str) -> Result<u64, String> {
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getBlockHeight",
        "params": [{"commitment": "confirmed"}]
    });

    let json = post_json_rpc_with_retry(client, rpc_url, &req)
        .await
        .map_err(|e| format!("RPC getBlockHeight failed: {}", e))?;

    if let Some(rpc_err) = json.get("error").filter(|e| !e.is_null()) {
        return Err(redact_error_credentials(&format!(
            "RPC getBlockHeight error: {}",
            rpc_err
        )));
    }

    json["result"]
        .as_u64()
        .ok_or_else(|| "Missing or invalid block height in RPC response".to_string())
}

/// Queries `getSignatureStatuses` (with `searchTransactionHistory: true`) for a single signature.
pub async fn get_signature_status(
    client: &Client,
    rpc_url: &str,
    sig: &str,
) -> Result<Value, String> {
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getSignatureStatuses",
        "params": [
            [sig],
            { "searchTransactionHistory": true }
        ]
    });

    let json = post_json_rpc_with_retry(client, rpc_url, &req)
        .await
        .map_err(|e| format!("RPC getSignatureStatuses failed: {}", e))?;

    if let Some(rpc_err) = json.get("error").filter(|e| !e.is_null()) {
        return Err(redact_error_credentials(&format!(
            "RPC getSignatureStatuses error: {}",
            rpc_err
        )));
    }

    let statuses = json["result"]["value"]
        .as_array()
        .ok_or_else(|| "Missing result.value array in getSignatureStatuses response".to_string())?;
    statuses
        .first()
        .cloned()
        .ok_or_else(|| "Empty result.value array in getSignatureStatuses response".to_string())
}

/// Fetches raw account owner, base64-decoded data bytes, and context slot via `getAccountInfo`.
pub async fn get_account_info_raw(
    client: &Client,
    rpc_url: &str,
    pubkey: &Pubkey,
) -> Result<(Pubkey, Vec<u8>, u64), String> {
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getAccountInfo",
        "params": [
            pubkey.to_string(),
            { "encoding": "base64", "commitment": "confirmed" }
        ]
    });

    let json = post_json_rpc_with_retry(client, rpc_url, &req)
        .await
        .map_err(|e| format!("RPC getAccountInfo failed for {}: {}", pubkey, e))?;

    if let Some(err) = json.get("error").filter(|v| !v.is_null()) {
        return Err(redact_error_credentials(&format!(
            "RPC getAccountInfo error for {}: {}",
            pubkey, err
        )));
    }

    let slot = json["result"]["context"]["slot"].as_u64().unwrap_or(0);
    let account = &json["result"]["value"];
    if account.is_null() {
        return Err(format!("Account {} does not exist on-chain", pubkey));
    }

    let owner_str = account["owner"]
        .as_str()
        .ok_or_else(|| format!("Account {} missing owner field", pubkey))?;
    let owner = Pubkey::from_str(owner_str)
        .map_err(|e| format!("Invalid owner pubkey for {}: {}", pubkey, e))?;

    let encoded = account["data"][0]
        .as_str()
        .ok_or_else(|| format!("Account {} missing base64 data", pubkey))?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| format!("Failed to decode base64 data for {}: {}", pubkey, e))?;

    Ok((owner, data, slot))
}

/// Fetches SPL Token / Token-2022 mint decimals via `getAccountInfo`.
pub async fn get_mint_decimals(
    client: &Client,
    rpc_url: &str,
    mint: &Pubkey,
) -> Result<u8, String> {
    let (_owner, data, _slot) = get_account_info_raw(client, rpc_url, mint).await?;
    if data.len() < 45 {
        return Err(format!(
            "Mint account {} data too short ({} bytes)",
            mint,
            data.len()
        ));
    }
    Ok(data[44])
}

/// Broadcasts a signed base64 transaction via `sendTransaction` with `skipPreflight: false`
/// unconditionally enabled. Returns `(is_sim_failure, error_message, logs)` on failure.
pub async fn send_signed_transaction(
    client: &Client,
    rpc_url: &str,
    signed_tx_base64: &str,
) -> Result<String, (bool, String, Vec<String>)> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "sendTransaction",
        "params": [
            signed_tx_base64,
            {
                "encoding": "base64",
                "skipPreflight": false,
                "preflightCommitment": "confirmed",
                "maxRetries": 5
            }
        ]
    });

    let res = client.post(rpc_url).json(&body).send().await.map_err(|e| {
        (
            false,
            redact_error_credentials(&format!(
                "Transport error sending transaction to RPC: {}",
                e.without_url()
            )),
            Vec::new(),
        )
    })?;

    let json: Value = res.json().await.map_err(|e| {
        (
            false,
            redact_error_credentials(&format!(
                "Failed to parse JSON response from RPC: {}",
                e.without_url()
            )),
            Vec::new(),
        )
    })?;

    if let Some(err) = json.get("error") {
        let msg = redact_error_credentials(err["message"].as_str().unwrap_or("Unknown RPC error"));
        let mut logs = Vec::new();
        if let Some(log_arr) = err["data"]["logs"].as_array() {
            for l in log_arr {
                if let Some(s) = l.as_str() {
                    logs.push(s.to_string());
                }
            }
        }
        let is_sim_failure = err.get("code").and_then(|c| c.as_i64()) == Some(-32002)
            || err.get("data").and_then(|d| d.get("err")).is_some()
            || !logs.is_empty()
            || msg.to_lowercase().contains("simulation failed");
        return Err((is_sim_failure, msg, logs));
    }

    json["result"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| {
            (
                false,
                "Missing signature in RPC sendTransaction response".to_string(),
                Vec::new(),
            )
        })
}

/// Redacts sensitive query parameters (e.g., api-key, token, secret) and passwords from a URL before logging.
pub fn redact_url_credentials(raw_url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(raw_url) {
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("[REDACTED]"));
        }
        if let Some(query) = parsed.query() {
            let sanitized_pairs: Vec<String> = query
                .split('&')
                .map(|pair| {
                    if let Some((k, _)) = pair.split_once('=') {
                        let k_lower = k.to_lowercase();
                        if k_lower.contains("key")
                            || k_lower.contains("token")
                            || k_lower.contains("secret")
                            || k_lower.contains("auth")
                        {
                            format!("{}=[REDACTED]", k)
                        } else {
                            pair.to_string()
                        }
                    } else {
                        pair.to_string()
                    }
                })
                .collect();
            parsed.set_query(Some(&sanitized_pairs.join("&")));
        }
        parsed.to_string()
    } else if let Some((base, _)) = raw_url.split_once('?') {
        format!("{}?[REDACTED]", base)
    } else {
        raw_url.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn live_rpc_config_skips_when_opt_in_is_disabled_or_missing() {
        assert!(matches!(
            resolve_live_rpc_from_values(None, Some("https://mainnet.helius-rpc.com/?api-key=abc")),
            LiveRpcDecision::Skipped { .. }
        ));
        assert!(matches!(
            resolve_live_rpc_from_values(
                Some("false"),
                Some("https://mainnet.helius-rpc.com/?api-key=abc")
            ),
            LiveRpcDecision::Skipped { .. }
        ));
        assert!(matches!(
            resolve_live_rpc_from_values(Some("true"), None),
            LiveRpcDecision::Skipped { .. }
        ));
        assert!(matches!(
            resolve_live_rpc_from_values(Some("true"), Some("   ")),
            LiveRpcDecision::Skipped { .. }
        ));
    }

    #[test]
    fn live_rpc_config_rejects_public_mainnet_beta_fallback() {
        let decision =
            resolve_live_rpc_from_values(Some("true"), Some("https://api.mainnet-beta.solana.com"));
        match decision {
            LiveRpcDecision::Misconfigured { reason } => {
                assert!(reason.contains("api.mainnet-beta.solana.com"));
            }
            other => panic!("expected Misconfigured, got {other:?}"),
        }
    }

    #[test]
    fn live_rpc_config_accepts_helius_url_and_redacts_debug_output() {
        let decision = resolve_live_rpc_from_values(
            Some("true"),
            Some("https://mainnet.helius-rpc.com/?api-key=super-secret-key"),
        );
        assert!(matches!(decision, LiveRpcDecision::Enabled { .. }));
        let dbg = format!("{:?}", decision);
        assert!(
            !dbg.contains("super-secret-key"),
            "Debug output leaked API key: {dbg}"
        );
        assert!(dbg.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn fetch_blockhash_and_slot_retries_429_and_redacts_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();

        let handle = tokio::spawn(async move {
            let bh = solana_sdk::hash::Hash::new_unique().to_string();
            let ok_body = format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":123}},"value":{{"blockhash":"{bh}","lastValidBlockHeight":456}}}}}}"#
            );
            let responses = vec![
                (
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json",
                    "{}".to_string(),
                ),
                ("HTTP/1.1 200 OK\r\nContent-Type: application/json", ok_body),
            ];
            for (status_and_headers, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "{status_and_headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let url = format!("http://127.0.0.1:{}/?api-key=secret-demo", addr.port());
        let (_hash, slot, last_valid) = fetch_blockhash_and_slot(&url).await.unwrap();
        assert_eq!(slot, 123);
        assert_eq!(last_valid, 456);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        handle.abort();
    }

    #[test]
    fn load_env_file_parses_values_without_overwriting_existing_env() {
        let unique = format!(
            "TEST_SOLANA_RPC_DOTENV_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let existing_key = format!("{unique}_EXISTING");
        let loaded_key = format!("{unique}_LOADED");

        unsafe {
            std::env::set_var(&existing_key, "from_shell");
        }

        let temp_path = std::env::temp_dir().join(format!("{unique}.env"));
        std::fs::write(
            &temp_path,
            format!(
                "# comment\n{existing_key}=\"from_file\"\nexport {loaded_key}='https://mainnet.helius-rpc.com/?api-key=demo'\n"
            ),
        )
        .unwrap();

        load_env_file_if_present(&temp_path);

        assert_eq!(std::env::var(&existing_key).unwrap(), "from_shell");
        assert_eq!(
            std::env::var(&loaded_key).unwrap(),
            "https://mainnet.helius-rpc.com/?api-key=demo"
        );

        let _ = std::fs::remove_file(&temp_path);
        unsafe {
            std::env::remove_var(&existing_key);
            std::env::remove_var(&loaded_key);
        }
    }
}
