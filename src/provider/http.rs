use crate::rpc::{RemoteError, clean_secrets, retry_after, trace};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Response};
use serde_json::Value;
use std::{env, sync::OnceLock, time::Duration};

const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 16 * 1024;

static HTTP_DEFAULT: OnceLock<Client> = OnceLock::new();
static HTTP_LOOPBACK: OnceLock<Client> = OnceLock::new();

fn insecure_tls_enabled() -> bool {
    matches!(
        env::var("FC_ALLOW_INSECURE_TLS")
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "on" | "yes"
    )
}

fn build_client(no_proxy: bool) -> Result<Client> {
    let mut builder = Client::builder()
        .user_agent("fast-context-mcp-rs/0.1.0")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60));
    if no_proxy {
        builder = builder.no_proxy();
    }
    if insecure_tls_enabled() {
        trace("FC_ALLOW_INSECURE_TLS enabled: accepting invalid TLS certificates");
        builder = builder.danger_accept_invalid_certs(true);
    }
    Ok(builder.build()?)
}

fn is_loopback_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.starts_with("[::1]") {
        return true;
    }
    let host = host_port.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

fn client_for(url: &str) -> Result<&'static Client> {
    let loopback = is_loopback_url(url);
    let slot = if loopback {
        &HTTP_LOOPBACK
    } else {
        &HTTP_DEFAULT
    };
    if let Some(c) = slot.get() {
        return Ok(c);
    }
    let built = build_client(loopback)?;
    Ok(slot.get_or_init(|| built))
}

fn should_retry_status(status: u16) -> bool {
    status >= 500 || status == 429
}

async fn read_bounded(mut resp: Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        ensure!(body.len() + chunk.len() <= limit, "response too large");
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn http_error(method: &str, mut resp: Response, secrets: &[&str]) -> RemoteError {
    let status = resp.status().as_u16();
    let wait = retry_after(&resp);
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if body.len() + chunk.len() > MAX_ERROR_BYTES {
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let parsed = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    let err = parsed.get("error").unwrap_or(&parsed);
    let raw_code = err["code"]
        .as_str()
        .or_else(|| err["type"].as_str())
        .unwrap_or("unknown");
    let raw_msg = err["message"]
        .as_str()
        .or_else(|| parsed["message"].as_str())
        .unwrap_or("");
    let code = clean_secrets(raw_code, secrets);
    let msg = clean_secrets(raw_msg, secrets);
    let mut detail = format!("{method} HTTP {status} code={code}");
    if !msg.is_empty() {
        detail.push_str(&format!(" message={msg}"));
    }
    if let Some(n) = wait {
        detail.push_str(&format!(" retry_after_s={n}"));
    }
    RemoteError::new(status, code, detail)
}

pub async fn post_json(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    payload: &Value,
    timeout_ms: u64,
    secrets: &[&str],
) -> Result<Value> {
    let body = serde_json::to_vec(payload).context("failed to encode request JSON")?;
    let client = client_for(url)?;
    let timeout = Duration::from_millis(timeout_ms.saturating_add(5000));
    for attempt in 0..=2u64 {
        let mut req = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .timeout(timeout)
            .body(body.clone());
        for (name, value) in headers {
            req = req.header(name.as_str(), value.as_str());
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let bytes = read_bounded(resp, MAX_RESPONSE_BYTES).await?;
                return serde_json::from_slice(&bytes)
                    .with_context(|| format!("{method}: invalid JSON response"));
            }
            Ok(resp) => {
                let status = resp.status().as_u16();
                let long_wait = status == 429 && retry_after(&resp).is_some_and(|s| s > 5);
                if !should_retry_status(status) || long_wait || attempt == 2 {
                    return Err(http_error(method, resp, secrets).await.into());
                }
            }
            Err(err) if attempt == 2 => return Err(err.into()),
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(attempt + 1)).await;
    }
    unreachable!("post_json retry loop returns on every attempt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_detection() {
        assert!(is_loopback_url(
            "http://127.0.0.1:11434/v1/chat/completions"
        ));
        assert!(is_loopback_url("http://localhost:8080/v1/chat/completions"));
        assert!(is_loopback_url("http://[::1]:8080/v1/messages"));
        assert!(!is_loopback_url(
            "https://api.openai.com/v1/chat/completions"
        ));
        assert!(!is_loopback_url("https://localhost.example.com/v1"));
    }
}
