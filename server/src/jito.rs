use solana_sdk::pubkey::Pubkey;

const BUNDLE_ENDPOINT: &str = "https://mainnet.block-engine.jito.wtf/api/v1/bundles";
const KNOWN_TIP_ACCOUNTS: [&str; 8] = [
    "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
    "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
    "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
    "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
    "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
    "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
    "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
    "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
];

pub fn select_tip_account() -> Result<Pubkey, String> {
    let index = rand::random::<usize>() % KNOWN_TIP_ACCOUNTS.len();
    KNOWN_TIP_ACCOUNTS[index]
        .parse()
        .map_err(|e| format!("Invalid configured Jito tip account: {e}"))
}

pub async fn is_tip_account(candidate: &str) -> Result<bool, String> {
    let response = reqwest::Client::new()
        .post(BUNDLE_ENDPOINT)
        .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"getTipAccounts","params":[]}))
        .send().await.map_err(|e| format!("Jito tip-account request: {e}"))?;
    if !response.status().is_success() { return Err(format!("Jito HTTP {}", response.status())); }
    let body: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let accounts = body.get("result").and_then(|v| v.as_array()).ok_or_else(|| "Jito returned no tip-account list".to_string())?;
    Ok(accounts.iter().any(|account| account.as_str() == Some(candidate)))
}

pub async fn send_bundle(tx: &str) -> Result<String, (bool, String)> {
    let response = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| (false, e.to_string()))?
        .post(BUNDLE_ENDPOINT)
        .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"sendBundle","params":[[tx]]}))
        .send()
        .await
        .map_err(|e| (false, format!("Ambiguous Jito submission: {e}")))?;
    if !response.status().is_success() {
        return Err((true, format!("Jito HTTP {}", response.status())));
    }
    let body: serde_json::Value = response.json().await.map_err(|e| (false, e.to_string()))?;
    if let Some(e) = body.get("error") {
        return Err((true, format!("Jito rejected bundle: {e}")));
    }
    body.get("result")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| (false, "Jito response omitted bundle ID".into()))
}
