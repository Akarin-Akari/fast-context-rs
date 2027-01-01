use anyhow::{Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    env,
    path::{Path, PathBuf},
    sync::RwLock,
};

pub const DEFAULT_APP_VER: &str = "1.48.2";
pub const DEFAULT_LS_VER: &str = "1.9544.35";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientVersions {
    pub app_ver: String,
    pub ls_ver: String,
}

impl Default for ClientVersions {
    fn default() -> Self {
        Self {
            app_ver: DEFAULT_APP_VER.into(),
            ls_ver: DEFAULT_LS_VER.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Credentials {
    pub key: String,
    pub versions: ClientVersions,
}

static CACHED_VERSIONS: RwLock<Option<ClientVersions>> = RwLock::new(None);

pub async fn load() -> Result<Credentials> {
    tokio::task::spawn_blocking(discover).await?
}

/// Reload credentials and refresh cached client versions from local installation.
pub async fn reload() -> Result<Credentials> {
    tokio::task::spawn_blocking(|| {
        if let Ok(mut guard) = CACHED_VERSIONS.write() {
            *guard = None;
        }
        discover()
    })
    .await?
}

fn status((key, source): (String, String)) -> String {
    format!("Length: {}\nSource: {source}", key.encode_utf16().count())
}

pub async fn local_status() -> Result<String> {
    tokio::task::spawn_blocking(|| discover_local().map(status)).await?
}

fn discover() -> Result<Credentials> {
    let key = if let Ok(k) = env::var("WINDSURF_API_KEY")
        && !k.is_empty()
    {
        k
    } else {
        discover_local()?.0
    };
    let versions = cached_versions();
    Ok(Credentials { key, versions })
}

fn cached_versions() -> ClientVersions {
    if let Ok(guard) = CACHED_VERSIONS.read()
        && let Some(cached) = guard.as_ref()
    {
        return apply_env_version_overrides(cached.clone());
    }
    let detected = detect_local_versions().unwrap_or_default();
    if let Ok(mut guard) = CACHED_VERSIONS.write() {
        *guard = Some(detected.clone());
    }
    apply_env_version_overrides(detected)
}

fn apply_env_version_overrides(mut versions: ClientVersions) -> ClientVersions {
    if let Ok(v) = env::var("WS_APP_VER")
        && !v.trim().is_empty()
    {
        versions.app_ver = v.trim().to_owned();
    }
    if let Ok(v) = env::var("WS_LS_VER")
        && !v.trim().is_empty()
    {
        versions.ls_ver = v.trim().to_owned();
    }
    versions
}

fn parse_product_json(raw: &str) -> Option<ClientVersions> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let app_ver = v["codeiumVersion"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let ls_ver = v["windsurfVersion"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if app_ver.is_none() && ls_ver.is_none() {
        return None;
    }
    Some(ClientVersions {
        app_ver: app_ver.unwrap_or_else(|| DEFAULT_APP_VER.into()),
        ls_ver: ls_ver.unwrap_or_else(|| DEFAULT_LS_VER.into()),
    })
}

fn detect_local_versions() -> Option<ClientVersions> {
    for path in product_json_candidates() {
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Some(versions) = parse_product_json(&raw)
        {
            return Some(versions);
        }
    }
    None
}

fn product_json_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(target_os = "macos")]
    {
        for app in ["Devin.app", "Windsurf.app"] {
            paths.push(
                Path::new("/Applications")
                    .join(app)
                    .join("Contents/Resources/app/product.json"),
            );
            if let Some(home) = env::home_dir() {
                paths.push(
                    home.join("Applications")
                        .join(app)
                        .join("Contents/Resources/app/product.json"),
                );
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        for base in [
            "/usr/share/devin",
            "/usr/share/windsurf",
            "/opt/Devin",
            "/opt/Windsurf",
        ] {
            paths.push(Path::new(base).join("resources/app/product.json"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = env::var("LOCALAPPDATA") {
            for app in ["Programs/Devin", "Programs/Windsurf"] {
                paths.push(
                    Path::new(&local)
                        .join(app)
                        .join("resources/app/product.json"),
                );
            }
        }
    }
    paths
}

pub fn discover_local() -> Result<(String, String)> {
    let home = env::home_dir().unwrap_or_default();
    if cfg!(target_os = "linux") {
        let path = home.join(".local/share/devin/credentials.toml");
        if let Ok(s) = std::fs::read_to_string(&path) {
            for line in s.lines() {
                if let Some((name, value)) = line.split_once('=')
                    && matches!(
                        name.trim(),
                        "api_key"
                            | "apiKey"
                            | "devin_api_key"
                            | "devinApiKey"
                            | "windsurf_api_key"
                            | "windsurfApiKey"
                            | "access_token"
                            | "accessToken"
                            | "token"
                    )
                {
                    return Ok((
                        value.trim().trim_matches(['"', '\'']).into(),
                        path.display().to_string(),
                    ));
                }
            }
        }
    }
    let base = match env::consts::OS {
        "macos" => home.join("Library/Application Support"),
        "windows" => PathBuf::from(env::var("APPDATA")?),
        _ => env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or(home.join(".config")),
    };
    for app in ["Devin", "Deviv", "Windsurf"] {
        let path = base.join(app).join("User/globalStorage/state.vscdb");
        let Ok(db) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            continue;
        };
        if let Ok(row) = db.query_row(
            "SELECT value FROM ItemTable WHERE key='windsurfAuthStatus'",
            [],
            |r| r.get::<_, String>(0),
        ) && let Ok(v) = serde_json::from_str::<Value>(&row)
            && let Some(key) = v["apiKey"].as_str().filter(|s| !s.is_empty())
        {
            return Ok((key.into(), path.display().to_string()));
        }
    }
    bail!("Windsurf login unavailable. Set WINDSURF_API_KEY or log in to Devin.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_contains_only_length_and_source() {
        let status = status(("synthetic-key".into(), "fixture".into()));
        assert_eq!(status, "Length: 13\nSource: fixture");
    }

    #[test]
    fn parses_versions_from_product_json() {
        let parsed = parse_product_json(
            r#"{"codeiumVersion":"1.48.2","windsurfVersion":"3.17.27","version":"1.141.2"}"#,
        )
        .unwrap();
        assert_eq!(parsed.app_ver, "1.48.2");
        assert_eq!(parsed.ls_ver, "3.17.27");
    }

    #[test]
    fn falls_back_when_product_json_lacks_versions() {
        assert!(parse_product_json(r#"{"version":"1.141.2"}"#).is_none());
    }
}
