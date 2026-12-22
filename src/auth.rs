use anyhow::{Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{env, path::PathBuf};
pub async fn load() -> Result<(String, String)> {
    tokio::task::spawn_blocking(discover).await?
}
fn status((key, source): (String, String)) -> String {
    format!("Length: {}\nSource: {source}", key.encode_utf16().count())
}

pub async fn local_status() -> Result<String> {
    tokio::task::spawn_blocking(|| discover_local().map(status)).await?
}
fn discover() -> Result<(String, String)> {
    if let Ok(k) = env::var("WINDSURF_API_KEY")
        && !k.is_empty()
    {
        return Ok((k, "WINDSURF_API_KEY".into()));
    }
    discover_local()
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
    #[test]
    fn status_contains_only_length_and_source() {
        let status = super::status(("synthetic-key".into(), "fixture".into()));
        assert_eq!(status, "Length: 13\nSource: fixture");
    }
}
