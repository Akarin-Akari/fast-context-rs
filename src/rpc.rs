use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::BytesMut;
use fast_context_mcp_rs::*;
use prost::Message;
use reqwest::{Client, Response};
use serde_json::{Value, json};
use std::{
    env,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[cfg(not(target_os = "macos"))]
use sysinfo::System;
use tokio::sync::Mutex;
use uuid::Uuid;
const HOST: &str = "https://server.self-serve.windsurf.com";
const API: &str = "exa.api_server_pb.ApiServerService";
const AUTH: &str = "exa.auth_pb.AuthService/GetUserJwt";
const MAX: usize = 16 * 1024 * 1024;
static HTTP: OnceLock<Client> = OnceLock::new();
static TOKEN: Mutex<Option<(String, String, u64)>> = Mutex::const_new(None);
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn expiry(token: &str) -> Option<u64> {
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    serde_json::from_slice::<Value>(&payload).ok()?["exp"].as_u64()
}
fn strings(mut bytes: &[u8]) -> Vec<String> {
    let mut result = vec![];
    while !bytes.is_empty() {
        let Ok((tag, wire)) = prost::encoding::decode_key(&mut bytes) else {
            break;
        };
        if wire == prost::encoding::WireType::LengthDelimited {
            let Ok(len) = prost::decode_length_delimiter(&mut bytes) else {
                break;
            };
            if len > bytes.len() {
                break;
            }
            result.push(String::from_utf8_lossy(&bytes[..len]).to_string());
            bytes = &bytes[len..];
        } else if prost::encoding::skip_field(wire, tag, &mut bytes, Default::default()).is_err() {
            break;
        }
    }
    result
}
fn client() -> Result<&'static Client> {
    if let Some(c) = HTTP.get() {
        return Ok(c);
    }
    let c = Client::builder()
        .user_agent("connect-go/1.18.1 (go1.25.5)")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    Ok(HTTP.get_or_init(|| c))
}
fn post(path: &str) -> Result<reqwest::RequestBuilder> {
    Ok(client()?
        .post(format!("{HOST}/{path}"))
        .header("Connect-Protocol-Version", "1"))
}
async fn unary(path: &str, bytes: Vec<u8>, gzip: bool) -> Result<Response> {
    let mut r = post(path)?
        .header("Content-Type", "application/proto")
        .header("Accept-Encoding", "gzip");
    if gzip {
        r = r
            .header("Content-Encoding", "gzip")
            .body(encode(&bytes, 1)?[5..].to_vec())
    } else {
        r = r.body(bytes)
    }
    Ok(r.send().await?)
}
async fn jwt(meta: &Metadata, stale: Option<&str>) -> Result<String> {
    let mut guard = TOKEN.lock().await;
    if let Some((key, token, exp)) = &*guard
        && key == &meta.key
        && *exp > now() + 60
        && stale != Some(token.as_str())
    {
        trace("jwt cache hit");
        return Ok(token.clone());
    }
    if stale.is_some()
        && guard
            .as_ref()
            .is_some_and(|(_, t, _)| Some(t.as_str()) == stale)
    {
        *guard = None;
    }
    let mut auth = meta.clone();
    auth.system = None;
    auth.cpu = None;
    auth.jwt = None;
    let mut r = unary(AUTH, JwtRequest { metadata: auth }.encode_to_vec(), false)
        .await
        .context("GetUserJwt")?
        .error_for_status()?;
    let mut body = vec![];
    while let Some(chunk) = r.chunk().await? {
        ensure!(body.len() + chunk.len() <= MAX, "JWT response too large");
        body.extend_from_slice(&chunk)
    }
    let token = strings(&body)
        .into_iter()
        .find(|s| s.starts_with("eyJ") && s.contains('.'))
        .context("No JWT returned")?;
    *guard = Some((
        meta.key.clone(),
        token.clone(),
        expiry(&token).unwrap_or(now() + 3600),
    ));
    trace("jwt fetched");
    Ok(token)
}
pub fn trace(s: &str) {
    if env::var("FC_TRACE").as_deref() == Ok("1") {
        eprintln!("[fc] {s}")
    }
}
fn metadata(key: String) -> Result<Metadata> {
    #[cfg(target_os = "macos")]
    let (release, version, host, n, model, memory) = {
        use sysctl::{Ctl, Sysctl};
        let read = |k: &str| {
            Ctl::new(k)
                .and_then(|ctl| ctl.value_string())
                .unwrap_or_default()
        };
        (
            read("kern.osrelease"),
            read("kern.version"),
            read("kern.hostname"),
            read("hw.logicalcpu").parse::<usize>().unwrap_or(4),
            read("machdep.cpu.brand_string"),
            read("hw.memsize").parse::<u64>().unwrap_or_default(),
        )
    };
    #[cfg(not(target_os = "macos"))]
    let (release, version, host, n, model, memory) = {
        let mut s = System::new().map_err(|_| anyhow::anyhow!("system info unavailable"))?;
        s.refresh_memory();
        s.refresh_cpu_all();
        (
            System::kernel_version().unwrap_or_default(),
            System::long_os_version().unwrap_or_default(),
            System::host_name().unwrap_or_default(),
            s.cpus().len(),
            s.cpus()
                .first()
                .map(|c| c.brand())
                .unwrap_or("Unknown")
                .to_string(),
            s.total_memory(),
        )
    };
    let a = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        a => a,
    };
    let (os, name) = match env::consts::OS {
        "macos" => ("darwin", "Darwin"),
        "windows" => ("win32", "Windows_NT"),
        _ => ("linux", "Linux"),
    };
    let system = json!({"Os":os,"Arch":a,"Release":release,"Version":version,"Machine":a,"Nodename":host,"Sysname":name,"ProductVersion":""});

    let cpu = json!({"NumSockets":1,"NumCores":n,"NumThreads":n,"VendorID":"","Family":"0","Model":"0","ModelName":model,"Memory":memory});
    Ok(Metadata {
        app: "windsurf".into(),
        version: env::var("WS_APP_VER").unwrap_or("1.48.2".into()),
        key,
        language: "en".into(),
        system: Some(system.to_string()),
        ls_version: env::var("WS_LS_VER").unwrap_or("1.9544.35".into()),
        cpu: Some(cpu.to_string()),
        client: "windsurf".into(),
        jwt: None,
        flags: vec![0, 1],
    })
}
#[derive(Default)]
struct AuthRetry {
    used: bool,
}
impl AuthRetry {
    fn take(&mut self, status: u16) -> bool {
        if self.used || !matches!(status, 401 | 403) {
            return false;
        }
        self.used = true;
        true
    }
}

// Replace both fields together. A concurrent request may already have
// obtained a fresh token for the same account.
async fn refresh(meta: &mut Metadata) -> Result<()> {
    let (key, _) = crate::auth::load().await?;
    let stale = meta.jwt.take();
    meta.key = key;
    meta.jwt = Some(jwt(meta, stale.as_deref()).await?);
    trace("authentication refreshed");
    Ok(())
}

pub async fn login() -> Result<Metadata> {
    let (key, _) = crate::auth::load().await?;
    let mut meta = tokio::task::spawn_blocking(move || metadata(key)).await??;
    let mut retry = AuthRetry::default();
    match jwt(&meta, None).await {
        Ok(token) => meta.jwt = Some(token),
        Err(e)
            if e.downcast_ref::<reqwest::Error>()
                .and_then(|e| e.status())
                .is_some_and(|s| retry.take(s.as_u16())) =>
        {
            refresh(&mut meta).await?
        }
        Err(e) => return Err(e),
    }
    let mut retry = AuthRetry::default();
    loop {
        let req = RateRequest {
            metadata: meta.clone(),
            model: env::var("WS_MODEL").unwrap_or("MODEL_SWE_1_6_FAST".into()),
        };
        let Ok(r) = unary(
            &format!("{API}/CheckUserMessageRateLimit"),
            req.encode_to_vec(),
            true,
        )
        .await
        else {
            ensure!(
                !retry.used,
                "rate check failed after authentication refresh"
            );
            break;
        };
        match r.status().as_u16() {
            429 => bail!("RATE_LIMITED"),
            code if retry.take(code) => refresh(&mut meta).await?,
            401 | 403 => bail!("AUTH_ERROR: rate check rejected after credential reload"),
            _ => break,
        }
    }
    Ok(meta)
}
async fn parse(mut r: Response) -> Result<String> {
    let mut buf = BytesMut::new();
    let mut text = String::new();
    let mut size = 0;
    while let Some(chunk) = r.chunk().await? {
        buf.extend_from_slice(&chunk);
        while let Some((flag, data)) = decode(&mut buf)? {
            size += data.len();
            ensure!(size <= MAX, "response too large");
            if let Ok(v) = serde_json::from_slice::<Value>(&data)
                && let Some(err) = v.get("error")
            {
                bail!("Connect error: {}", err["code"])
            }
            if flag & 2 != 0 || flag == 128 {
                continue;
            }
            let parts = strings(&data);
            if parts.is_empty() {
                text.push_str(&String::from_utf8_lossy(&data))
            } else {
                text.extend(parts)
            }
        }
    }
    ensure!(buf.is_empty(), "truncated Connect frame");
    Ok(text)
}
pub async fn stream(req: &mut StreamRequest, ms: u64) -> Result<String> {
    let mut retry = AuthRetry::default();
    let mut attempt = 0;
    loop {
        let id = Uuid::new_v4().simple().to_string();
        let span = Uuid::new_v4().simple().to_string();
        let baggage = format!(
            "sentry-release=language-server-windsurf@{},sentry-environment=stable,sentry-sampled=false,sentry-trace_id={id},sentry-public_key=b813f73488da69eedec534dba1029111",
            req.metadata.ls_version
        );
        let r = post(&format!("{API}/GetDevstralStream"))?
            .header("Content-Type", "application/connect+proto")
            .header("Connect-Accept-Encoding", "gzip")
            .header("Connect-Content-Encoding", "gzip")
            .header("Connect-Timeout-Ms", ms)
            .header("Accept-Encoding", "identity")
            .header("Baggage", baggage)
            .header("Sentry-Trace", format!("{id}-{}-0", &span[..16]))
            .timeout(Duration::from_millis(ms + 5000))
            .body(encode(&req.encode_to_vec(), 1)?)
            .send()
            .await;
        match r {
            Ok(resp) if resp.status().is_success() => return parse(resp).await,
            Ok(resp) if retry.take(resp.status().as_u16()) => {
                refresh(&mut req.metadata).await?;
                continue;
            }
            Ok(resp)
                if retry.used
                    || attempt == 2
                    || (resp.status().is_client_error() && resp.status() != 429) =>
            {
                bail!("GetDevstralStream HTTP {}", resp.status())
            }
            Err(e) if retry.used || attempt == 2 => return Err(e.into()),
            _ => tokio::time::sleep(Duration::from_millis(500 << attempt)).await,
        }
        attempt += 1;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exp() {
        assert_eq!(expiry("eyJ.eyJleHAiOjEyM30.sig"), Some(123));
        assert_eq!(expiry("bad"), None)
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    #[tokio::test]
    async fn concurrent_refresh_reuses_replacement() {
        let meta = Metadata {
            key: "test".into(),
            ..Default::default()
        };
        *TOKEN.lock().await = Some(("test".into(), "fresh".into(), now() + 3600));
        let (a, b) = tokio::join!(jwt(&meta, Some("old")), jwt(&meta, None));
        assert_eq!(a.unwrap(), "fresh");
        assert_eq!(b.unwrap(), "fresh");
        assert!(HTTP.get().is_none());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    // Opt in explicitly. Only the synthetic near-expiry cache entry is local.
    #[tokio::test]
    #[ignore = "requires FC_LIVE_JWT_TEST=1 and a real login"]
    async fn live_refresh() -> Result<()> {
        if env::var("FC_LIVE_JWT_TEST").as_deref() != Ok("1") {
            return Ok(());
        }
        let (key, _) = crate::auth::load().await?;
        let meta = metadata(key)?;
        *TOKEN.lock().await = Some((meta.key.clone(), "placeholder".into(), now() + 59));
        let (one, two) = tokio::try_join!(jwt(&meta, None), jwt(&meta, None))?;
        ensure!(
            one.starts_with("eyJ") && one == two,
            "refresh or coalescing failed"
        );
        ensure!(
            expiry(&one).is_some_and(|e| e > now() + 60),
            "unexpected JWT expiration"
        );
        Ok(())
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    #[test]
    fn only_retry_auth_once() {
        for code in [401, 403] {
            let mut retry = AuthRetry::default();
            assert!(!retry.take(500));
            assert!(retry.take(code));
            assert!(!retry.take(401));
            assert!(!retry.take(403));
        }
        for code in [200, 400, 404, 429, 500] {
            assert!(!AuthRetry::default().take(code));
        }
    }
}
