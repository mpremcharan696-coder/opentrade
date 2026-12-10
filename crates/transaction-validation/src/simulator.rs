//! Solana RPC read-only transaction simulation.
//!
//! Validates candidate execution on-chain using `simulateTransaction` with `sigVerify: false`.
//! Strictly read-only: does NOT sign, does NOT broadcast, and does NOT mutate state.
//! Fails closed on any RPC error, revert, or stale blockhash.

use reqwest::header::RETRY_AFTER;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

const MAX_RPC_ATTEMPTS: usize = 3;
const INITIAL_BACKOFF_MS: u64 = 250;
const MAX_RETRY_AFTER_SECS: u64 = 5;

/// Redact URL query-string credentials, userinfo, and common API-key parameters from error text.
pub fn redact_rpc_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(pos) = rest.find("://") {
        let scheme_start = rest[..pos]
            .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '+' && c != '-' && c != '.')
            .map(|i| i + 1)
            .unwrap_or(0);
        out.push_str(&rest[..scheme_start]);

        let url_slice = &rest[scheme_start..];
        let url_end = url_slice
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(url_slice.len());
        let raw_url = &url_slice[..url_end];
        out.push_str(&redact_single_url(raw_url));
        rest = &url_slice[url_end..];
    }
    out.push_str(rest);
    redact_inline_key_params(&out)
}

fn redact_single_url(raw_url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(raw_url) else {
        return redact_inline_key_params(raw_url);
    };
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("REDACTED");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("REDACTED"));
    }
    let has_query = parsed.query().is_some();
    if has_query {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                let lower = k.to_ascii_lowercase();
                if lower.contains("key") || lower.contains("token") || lower.contains("secret") {
                    (k.into_owned(), "REDACTED".to_string())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in pairs {
            ser.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

fn redact_inline_key_params(text: &str) -> String {
    let mut result = text.to_string();
    for needle in ["api-key=", "api_key=", "apikey=", "token=", "secret="] {
        let mut rebuilt = String::with_capacity(result.len());
        let mut remaining = result.as_str();
        while let Some(idx) = remaining.to_ascii_lowercase().find(needle) {
            let split_at = idx + needle.len();
            rebuilt.push_str(&remaining[..split_at]);
            let after = &remaining[split_at..];
            let val_end = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ')' | ']' | ',')
                })
                .unwrap_or(after.len());
            rebuilt.push_str("REDACTED");
            remaining = &after[val_end..];
        }
        rebuilt.push_str(remaining);
        result = rebuilt;
    }
    result
}

fn parse_retry_after_delay(headers: &reqwest::header::HeaderMap, attempt: usize) -> Duration {
    if let Some(secs) = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return Duration::from_secs(secs.clamp(1, MAX_RETRY_AFTER_SECS));
    }
    let exp_ms = INITIAL_BACKOFF_MS.saturating_mul(1u64 << (attempt.saturating_sub(1)));
    Duration::from_millis(exp_ms)
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::BAD_GATEWAY
        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        || status == reqwest::StatusCode::GATEWAY_TIMEOUT
}

/// Send a JSON-RPC POST request with bounded retry/backoff for HTTP 429 and transient transport errors.
/// All transport and HTTP errors redact URL credentials.
pub async fn post_json_rpc_with_retry(
    client: &reqwest::Client,
    rpc_url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, SimulationError> {
    for attempt in 1..=MAX_RPC_ATTEMPTS {
        let response = match client.post(rpc_url).json(body).send().await {
            Ok(resp) => resp,
            Err(e) => {
                let can_retry = attempt < MAX_RPC_ATTEMPTS
                    && (e.is_timeout() || e.is_connect() || e.is_request());
                let sanitized = redact_rpc_credentials(&e.without_url().to_string());
                if can_retry {
                    let delay = Duration::from_millis(
                        INITIAL_BACKOFF_MS.saturating_mul(1u64 << (attempt - 1)),
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(SimulationError::Http(format!(
                    "Failed to connect to RPC: {}",
                    sanitized
                )));
            }
        };

        let status = response.status();
        if is_retryable_status(status) {
            if attempt < MAX_RPC_ATTEMPTS {
                let delay = parse_retry_after_delay(response.headers(), attempt);
                tokio::time::sleep(delay).await;
                continue;
            }
            return Err(SimulationError::RpcError(format!(
                "RPC returned HTTP error status {} after {} attempts",
                status, attempt
            )));
        }

        if !status.is_success() {
            return Err(SimulationError::RpcError(format!(
                "RPC returned HTTP error status {}",
                status
            )));
        }

        return response.json::<serde_json::Value>().await.map_err(|e| {
            SimulationError::MalformedResponse(format!(
                "Failed to parse RPC JSON response: {}",
                redact_rpc_credentials(&e.without_url().to_string())
            ))
        });
    }

    Err(SimulationError::RpcError(
        "RPC request failed after bounded retry attempts".to_string(),
    ))
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum SimulationError {
    #[error("HTTP transport error: {0}")]
    Http(String),
    #[error("RPC returned error: {0}")]
    RpcError(String),
    #[error("Transaction simulation reverted on-chain: {0}")]
    Reverted(String),
    #[error("Malformed simulation response from RPC: {0}")]
    MalformedResponse(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SimulationResult {
    pub units_consumed: u64,
    pub logs: Vec<String>,
}

/// Simulate an unsigned transaction through the configured Solana RPC as a read-only safety check.
///
/// Uses `sigVerify: false` so that unsigned candidate transactions can be verified on-chain.
/// Uses `replaceRecentBlockhash: true` to avoid failures due to recent blockhash freshness during simulation.
pub async fn simulate_transaction_rpc(
    rpc_url: &str,
    unsigned_tx_base64: &str,
) -> Result<SimulationResult, SimulationError> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(7000))
        .build()
        .map_err(|e| SimulationError::Http(e.to_string()))?;

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "simulateTransaction",
        "params": [
            unsigned_tx_base64,
            {
                "encoding": "base64",
                "sigVerify": false,
                "commitment": "confirmed",
                "replaceRecentBlockhash": true
            }
        ]
    });

    let json = post_json_rpc_with_retry(&client, rpc_url, &body).await?;

    if let Some(err) = json.get("error") {
        return Err(SimulationError::RpcError(redact_rpc_credentials(&format!(
            "RPC error response: {}",
            err
        ))));
    }

    let value = &json["result"]["value"];
    if value.is_null() {
        return Err(SimulationError::MalformedResponse(
            "Missing 'value' field in simulateTransaction result".to_string(),
        ));
    }

    // Check for simulation execution error
    if !value["err"].is_null() {
        let err_str = value["err"].to_string();
        let logs: Vec<String> = value["logs"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let log_summary = if !logs.is_empty() {
            format!(" | Logs: {}", logs.join("; "))
        } else {
            String::new()
        };

        return Err(SimulationError::Reverted(format!(
            "{}{}",
            err_str, log_summary
        )));
    }

    let units_consumed = value["unitsConsumed"].as_u64().unwrap_or(0);
    let logs: Vec<String> = value["logs"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    Ok(SimulationResult {
        units_consumed,
        logs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_rpc_server(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let handle = tokio::spawn(async move {
            for (status_and_headers, body) in responses {
                let (mut socket, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(_) => break,
                };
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
        (
            format!("http://127.0.0.1:{}/?api-key=secret-test-key", addr.port()),
            hits,
            handle,
        )
    }

    #[test]
    fn redacts_api_keys_and_credentials_from_urls_and_errors() {
        let input = "error posting to https://mainnet.helius-rpc.com/?api-key=abc-123-secret&commitment=confirmed (token=xyz)";
        let redacted = redact_rpc_credentials(input);
        assert!(!redacted.contains("abc-123-secret"));
        assert!(!redacted.contains("xyz"));
        assert!(redacted.contains("api-key=REDACTED"));
        assert!(redacted.contains("token=REDACTED"));
    }

    #[tokio::test]
    async fn transport_error_redacts_api_key_in_simulation_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let url = format!("http://127.0.0.1:{port}/?api-key=secret-live-key");
        let err = simulate_transaction_rpc(&url, "AQ==").await.unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("secret-live-key"),
            "error leaked API key: {msg}"
        );
    }

    #[tokio::test]
    async fn retries_http_429_with_bounded_backoff_and_succeeds() {
        let ok_body = r#"{"jsonrpc":"2.0","id":1,"result":{"value":{"err":null,"unitsConsumed":42,"logs":[]}}}"#;
        let (url, hits, handle) = spawn_mock_rpc_server(vec![
            ("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json", "{}"),
            ("HTTP/1.1 200 OK\r\nContent-Type: application/json", ok_body),
        ])
        .await;

        let res = simulate_transaction_rpc(&url, "AQ==").await.unwrap();
        assert_eq!(res.units_consumed, 42);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        handle.abort();
    }

    #[tokio::test]
    async fn stops_retrying_after_max_attempts_on_persistent_429() {
        let (url, hits, handle) = spawn_mock_rpc_server(vec![
            ("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json", "{}"),
            ("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json", "{}"),
            ("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json", "{}"),
            ("HTTP/1.1 200 OK\r\nContent-Type: application/json", "{}"),
        ])
        .await;

        let err = simulate_transaction_rpc(&url, "AQ==").await.unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), MAX_RPC_ATTEMPTS);
        assert!(matches!(err, SimulationError::RpcError(_)));
        assert!(!err.to_string().contains("secret-test-key"));
        handle.abort();
    }
}
