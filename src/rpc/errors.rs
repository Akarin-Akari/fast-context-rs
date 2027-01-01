use super::*;
use regex::Regex;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};

static UNTIL: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
pub(crate) struct RemoteError {
    pub status: u16,
    pub code: String,
    detail: String,
}

impl RemoteError {
    pub(crate) fn new(status: u16, code: String, detail: String) -> Self {
        Self {
            status,
            code,
            detail,
        }
    }
    pub fn limited(&self) -> bool {
        self.status == 429 || self.code == "resource_exhausted"
    }
    pub fn diagnostic(&self) -> (&'static str, &'static str) {
        match self.status {
            413 => (
                "PAYLOAD_TOO_LARGE",
                "Reduce tree_depth or narrow project_path.",
            ),
            401 | 403 => ("AUTH_ERROR", "Check credentials and local sign-in."),
            _ if self.limited() => (
                "RATE_LIMITED",
                "Check quota and retry later. Respect retry_after_s when present.",
            ),
            _ => (
                "SERVER_ERROR",
                "Check the RPC status and service availability.",
            ),
        }
    }
}

fn seconds(raw: &str, at: u64) -> Option<u64> {
    raw.trim().parse().ok().or_else(|| {
        let stamp = chrono::DateTime::parse_from_rfc2822(raw.trim())
            .ok()?
            .timestamp();
        Some((stamp.max(0) as u64).saturating_sub(at))
    })
}
pub(crate) fn retry_after(resp: &Response) -> Option<u64> {
    seconds(resp.headers().get("retry-after")?.to_str().ok()?, now())
}

pub(super) fn check() -> Result<()> {
    let left = UNTIL.load(Ordering::Relaxed).saturating_sub(now());
    if left > 0 {
        return Err(RemoteError {
            status: 429,
            code: "cooldown".into(),
            detail: format!("Local cooldown: retry_after_s={left}"),
        }
        .into());
    }
    Ok(())
}

pub(crate) fn clean_secrets(raw: &str, secrets: &[&str]) -> String {
    static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?i)(?:bearer\s+|(?:authorization|x-api-key|api[_-]?key|token|password|secret)["']?\s*[:=]\s*["']?(?:bearer\s+)?)[^\s,;'"]+|eyJ[\w.-]+|sk-[A-Za-z0-9_-]{8,}"#
    ).unwrap()
    });
    let mut msg = raw.to_owned();
    for &secret in secrets {
        if !secret.is_empty() {
            msg = msg.replace(secret, "[redacted]");
        }
    }
    PRIVATE
        .replace_all(&msg, "[redacted]")
        .chars()
        .filter(|c| !c.is_control())
        .take(1024)
        .collect()
}

fn clean(raw: &str, meta: &Metadata) -> String {
    clean_secrets(raw, &[meta.key.as_str(), meta.jwt.as_deref().unwrap_or("")])
}

pub(super) fn remote(
    method: &str,
    status: u16,
    v: &Value,
    wait: Option<u64>,
    meta: &Metadata,
) -> RemoteError {
    let err = v.get("error").unwrap_or(v);
    let code = clean(err["code"].as_str().unwrap_or("unknown"), meta);
    let msg = clean(err["message"].as_str().unwrap_or(""), meta);
    let mut detail = format!("{method} HTTP {status} code={code}");
    if !msg.is_empty() {
        detail.push_str(&format!(" message={msg}"))
    }
    if let Some(n) = wait {
        detail.push_str(&format!(" retry_after_s={n}"));
    }
    let error = RemoteError {
        status,
        code,
        detail,
    };
    // Only honor explicit Retry-After from the server; never invent a blind 30s local block.
    if error.limited()
        && let Some(delay) = wait.filter(|&d| d > 0)
    {
        UNTIL.fetch_max(
            now().saturating_add(delay.clamp(1, 86400)),
            Ordering::Relaxed,
        );
    }
    error
}

pub(super) async fn http(method: &str, mut r: Response, meta: &Metadata) -> RemoteError {
    let status = r.status().as_u16();
    let wait = retry_after(&r);
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = r.chunk().await {
        if body.len() + chunk.len() > 16384 {
            break;
        }
        body.extend_from_slice(&chunk);
    }
    // Never surface unstructured proxy pages or dump raw request data.
    remote(
        method,
        status,
        &serde_json::from_slice(&body).unwrap_or(Value::Null),
        wait,
        meta,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_dates_and_redaction() {
        assert_eq!(seconds("5", 0), Some(5));
        assert_eq!(seconds("Sun, 06 Nov 1994 08:49:37 GMT", 784111770), Some(7));
        assert_eq!(seconds("later", 0), None);
        let m = Metadata {
            key: "fixture-key".into(),
            jwt: Some("fixture-jwt".into()),
            ..Default::default()
        };
        let text = clean(
            "quota\nfixture-key fixture-jwt token=private Bearer abc",
            &m,
        );
        assert!(
            !text.contains("fixture")
                && !text.contains("abc")
                && !text.contains("private")
                && !text.contains('\n')
        );
    }
}
