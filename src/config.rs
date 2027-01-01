use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    env,
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-4.1-mini";
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-haiku-4-5-20251001";
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_MAX_TOKENS: u32 = 4096;
pub const DEFAULT_TEMPERATURE: f64 = 0.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    Windsurf,
    OpenAi,
    Anthropic,
}

impl ProviderKind {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windsurf" => Ok(Self::Windsurf),
            "openai" => Ok(Self::OpenAi),
            "anthropic" => Ok(Self::Anthropic),
            other => bail!(
                "unsupported provider '{other}' (expected 'windsurf', 'openai', or 'anthropic')"
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenAiConfig {
    pub base_url: String,
    pub endpoint_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub max_tokens: u32,
    pub temperature: f64,
    pub extra_headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AnthropicConfig {
    pub base_url: String,
    pub endpoint_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub max_tokens: u32,
    pub temperature: f64,
    pub anthropic_version: String,
    pub extra_headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProviderConfig {
    Windsurf { model: Option<String> },
    OpenAi(OpenAiConfig),
    Anthropic(AnthropicConfig),
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppConfig {
    pub provider: ProviderConfig,
    pub profile: Option<String>,
}

impl AppConfig {
    pub fn kind(&self) -> ProviderKind {
        match &self.provider {
            ProviderConfig::Windsurf { .. } => ProviderKind::Windsurf,
            ProviderConfig::OpenAi(_) => ProviderKind::OpenAi,
            ProviderConfig::Anthropic(_) => ProviderKind::Anthropic,
        }
    }

    /// Cache key tuple containing only non-secret backend identity fields.
    pub fn cache_identity(&self) -> Value {
        match &self.provider {
            ProviderConfig::Windsurf { model } => serde_json::json!({
                "provider": "windsurf",
                "base_url": "",
                "model": model,
            }),
            ProviderConfig::OpenAi(c) => serde_json::json!({
                "provider": "openai",
                "base_url": c.endpoint_url,
                "model": c.model,
                "max_tokens": c.max_tokens,
                "temperature": c.temperature,
            }),
            ProviderConfig::Anthropic(c) => serde_json::json!({
                "provider": "anthropic",
                "base_url": c.endpoint_url,
                "model": c.model,
                "max_tokens": c.max_tokens,
                "temperature": c.temperature,
                "anthropic_version": c.anthropic_version,
            }),
        }
    }

    /// Optional suffix for the `[config]` summary line. Returns `None` for default `windsurf`
    /// to preserve exact output compatibility.
    pub fn config_tag(&self) -> Option<String> {
        match &self.provider {
            ProviderConfig::Windsurf { .. } => None,
            ProviderConfig::OpenAi(c) => Some(format!("provider=openai, model={}", c.model)),
            ProviderConfig::Anthropic(c) => Some(format!("provider=anthropic, model={}", c.model)),
        }
    }

    pub fn network_hint(&self) -> &'static str {
        match &self.provider {
            ProviderConfig::Windsurf { .. } => "Check connectivity to Windsurf.",
            ProviderConfig::OpenAi(_) => "Check connectivity to the configured OpenAI endpoint.",
            ProviderConfig::Anthropic(_) => {
                "Check connectivity to the configured Anthropic endpoint."
            }
        }
    }
}

#[derive(Default)]
struct RawProviderFields {
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    anthropic_version: Option<String>,
    extra_headers: BTreeMap<String, String>,
}

impl RawProviderFields {
    fn merge_from_object(&mut self, obj: &Map<String, Value>, ctx: &str) -> Result<()> {
        if let Some(v) = opt_string(obj, "base_url", ctx)? {
            self.base_url = Some(v);
        }
        if let Some(v) = opt_string(obj, "api_key", ctx)? {
            self.api_key = Some(v);
        }
        if let Some(v) = opt_string(obj, "model", ctx)? {
            self.model = Some(v);
        }
        if let Some(v) = opt_u32(obj, "max_tokens", ctx)? {
            ensure!(v > 0, "{ctx}.max_tokens must be greater than 0");
            self.max_tokens = Some(v);
        }
        if let Some(v) = opt_f64(obj, "temperature", ctx)? {
            ensure!(
                v.is_finite() && (0.0..=2.0).contains(&v),
                "{ctx}.temperature must be between 0.0 and 2.0"
            );
            self.temperature = Some(v);
        }
        if let Some(v) = opt_string(obj, "anthropic_version", ctx)? {
            self.anthropic_version = Some(v);
        }
        if let Some(raw_headers) = obj.get("extra_headers")
            && !raw_headers.is_null()
        {
            let map = raw_headers
                .as_object()
                .with_context(|| format!("{ctx}.extra_headers must be a JSON object"))?;
            for (k, v) in map {
                let name = k.trim();
                ensure!(!name.is_empty(), "{ctx}.extra_headers contains empty key");
                let val = v
                    .as_str()
                    .with_context(|| format!("{ctx}.extra_headers.{name} must be a string"))?;
                self.extra_headers.insert(name.to_owned(), val.to_owned());
            }
        }
        Ok(())
    }
}

fn opt_string(obj: &Map<String, Value>, key: &str, ctx: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .with_context(|| format!("{ctx}.{key} must be a string"))?
                .trim();
            Ok((!s.is_empty()).then(|| s.to_owned()))
        }
    }
}

fn opt_u32(obj: &Map<String, Value>, key: &str, ctx: &str) -> Result<Option<u32>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .with_context(|| format!("{ctx}.{key} must be a positive integer"))?;
            let n = u32::try_from(n).with_context(|| format!("{ctx}.{key} is out of range"))?;
            Ok(Some(n))
        }
    }
}

fn opt_f64(obj: &Map<String, Value>, key: &str, ctx: &str) -> Result<Option<f64>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_f64()
                .with_context(|| format!("{ctx}.{key} must be a number"))?;
            Ok(Some(n))
        }
    }
}

fn non_empty_env<F>(env_get: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    env_get(key)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn parse_env_u32<F>(env_get: &F, key: &str) -> Result<Option<u32>>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(env_get, key) else {
        return Ok(None);
    };
    let n: u32 = raw
        .parse()
        .with_context(|| format!("invalid {key}='{raw}' (expected positive integer)"))?;
    ensure!(n > 0, "{key} must be greater than 0");
    Ok(Some(n))
}

fn parse_env_f64<F>(env_get: &F, key: &str) -> Result<Option<f64>>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(env_get, key) else {
        return Ok(None);
    };
    let n: f64 = raw
        .parse()
        .with_context(|| format!("invalid {key}='{raw}' (expected number)"))?;
    ensure!(
        n.is_finite() && (0.0..=2.0).contains(&n),
        "{key} must be between 0.0 and 2.0"
    );
    Ok(Some(n))
}

pub fn default_config_path() -> Option<PathBuf> {
    default_config_path_with(|k| env::var(k).ok(), env::home_dir())
}

fn default_config_path_with<F>(env_get: F, home: Option<PathBuf>) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    #[cfg(windows)]
    {
        let _ = home;
        non_empty_env(&env_get, "APPDATA")
            .map(|d| PathBuf::from(d).join("fast-context").join("config.json"))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = non_empty_env(&env_get, "XDG_CONFIG_HOME") {
            return Some(PathBuf::from(xdg).join("fast-context").join("config.json"));
        }
        home.map(|h| h.join(".config").join("fast-context").join("config.json"))
    }
}

fn read_config_json(path: &Path, required: bool) -> Result<Option<Map<String, Value>>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if !required && e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("failed to read config file '{}'", path.display()));
        }
    };
    let parsed: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in config file '{}'", path.display()))?;
    let obj = parsed.as_object().with_context(|| {
        format!(
            "config file '{}' must contain a JSON object",
            path.display()
        )
    })?;
    Ok(Some(obj.clone()))
}

fn split_scheme_and_rest(url: &str) -> Result<(&str, &str)> {
    let trimmed = url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        ensure!(!rest.is_empty(), "invalid URL '{url}': missing host");
        Ok(("https://", rest))
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ensure!(!rest.is_empty(), "invalid URL '{url}': missing host");
        Ok(("http://", rest))
    } else {
        bail!("invalid base_url '{url}': must start with http:// or https://");
    }
}

/// Normalize OpenAI-compatible base URL into the chat completions endpoint:
/// - `https://api.openai.com` -> `https://api.openai.com/v1/chat/completions`
/// - `https://api.openai.com/v1` -> `https://api.openai.com/v1/chat/completions`
/// - `https://example.com/api/v3` -> `https://example.com/api/v3/chat/completions`
/// - `https://example.com/v1/chat/completions` -> unchanged
pub fn normalize_openai_url(base_url: &str) -> Result<String> {
    let (scheme, rest) = split_scheme_and_rest(base_url)?;
    let normalized = format!("{scheme}{rest}");
    let path = rest.find('/').map_or("", |i| &rest[i..]);
    if path.ends_with("/chat/completions") {
        Ok(normalized)
    } else if path.is_empty() {
        Ok(format!("{normalized}/v1/chat/completions"))
    } else {
        Ok(format!("{normalized}/chat/completions"))
    }
}

/// Normalize Anthropic-compatible base URL into the messages endpoint:
/// - `https://api.anthropic.com` -> `https://api.anthropic.com/v1/messages`
/// - `https://api.anthropic.com/v1` -> `https://api.anthropic.com/v1/messages`
/// - `https://example.com/v1/messages` -> unchanged
/// - `https://example.com/messages` -> unchanged
pub fn normalize_anthropic_url(base_url: &str) -> Result<String> {
    let (scheme, rest) = split_scheme_and_rest(base_url)?;
    let normalized = format!("{scheme}{rest}");
    let path = rest.find('/').map_or("", |i| &rest[i..]);
    if path.ends_with("/messages") {
        Ok(normalized)
    } else if path.ends_with("/v1") {
        Ok(format!("{normalized}/messages"))
    } else {
        Ok(format!("{normalized}/v1/messages"))
    }
}

pub fn load() -> Result<AppConfig> {
    load_with(|k| env::var(k).ok(), default_config_path())
}

pub(crate) fn load_with<F>(env_get: F, default_path: Option<PathBuf>) -> Result<AppConfig>
where
    F: Fn(&str) -> Option<String>,
{
    let explicit_config = non_empty_env(&env_get, "FC_CONFIG");
    let root = if let Some(path) = explicit_config {
        read_config_json(Path::new(&path), true)?
    } else if let Some(path) = default_path {
        read_config_json(&path, false)?
    } else {
        None
    };

    let env_profile = non_empty_env(&env_get, "FC_PROFILE");
    let file_profile = match &root {
        Some(obj) => opt_string(obj, "profile", "config")?,
        None => None,
    };
    let active_profile_name = env_profile.or(file_profile);

    let active_profile: Option<&Map<String, Value>> = if let Some(ref name) = active_profile_name {
        let Some(root_obj) = &root else {
            bail!("profile '{name}' requested but no config file was found");
        };
        let profiles = root_obj
            .get("profiles")
            .and_then(Value::as_object)
            .with_context(|| {
                format!("profile '{name}' requested but config has no 'profiles' object")
            })?;
        let entry = profiles
            .get(name)
            .with_context(|| format!("profile '{name}' not found in config 'profiles'"))?;
        let entry_obj = entry
            .as_object()
            .with_context(|| format!("config.profiles.{name} must be a JSON object"))?;
        Some(entry_obj)
    } else {
        None
    };

    let file_provider = match &root {
        Some(obj) => opt_string(obj, "provider", "config")?
            .map(|s| ProviderKind::parse(&s))
            .transpose()?,
        None => None,
    };
    let profile_provider = match active_profile {
        Some(p) => opt_string(p, "provider", "profile")?
            .map(|s| ProviderKind::parse(&s))
            .transpose()?,
        None => None,
    };
    let env_provider = non_empty_env(&env_get, "FC_PROVIDER")
        .map(|s| ProviderKind::parse(&s))
        .transpose()?;

    let kind = env_provider
        .or(profile_provider)
        .or(file_provider)
        .unwrap_or(ProviderKind::Windsurf);

    let env_max_tokens = parse_env_u32(&env_get, "FC_MAX_TOKENS")?;
    let env_temperature = parse_env_f64(&env_get, "FC_TEMPERATURE")?;

    let provider = match kind {
        ProviderKind::Windsurf => ProviderConfig::Windsurf {
            model: non_empty_env(&env_get, "WS_MODEL"),
        },
        ProviderKind::OpenAi => {
            let mut fields = RawProviderFields::default();
            if let Some(root_obj) = &root
                && let Some(section) = root_obj.get("openai")
                && !section.is_null()
            {
                let obj = section
                    .as_object()
                    .context("config.openai must be a JSON object")?;
                fields.merge_from_object(obj, "config.openai")?;
            }
            if let Some(profile_obj) = active_profile {
                let ctx = format!(
                    "config.profiles.{}",
                    active_profile_name.as_deref().unwrap_or("active")
                );
                if let Some(nested) = profile_obj.get("openai")
                    && !nested.is_null()
                {
                    let obj = nested
                        .as_object()
                        .with_context(|| format!("{ctx}.openai must be a JSON object"))?;
                    fields.merge_from_object(obj, &format!("{ctx}.openai"))?;
                }
                fields.merge_from_object(profile_obj, &ctx)?;
            }
            let base_url = non_empty_env(&env_get, "FC_OPENAI_BASE_URL")
                .or(fields.base_url)
                .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned());
            let endpoint_url = normalize_openai_url(&base_url)?;
            let api_key = non_empty_env(&env_get, "FC_OPENAI_API_KEY")
                .or(fields.api_key)
                .or_else(|| non_empty_env(&env_get, "OPENAI_API_KEY"));
            let model = non_empty_env(&env_get, "FC_OPENAI_MODEL")
                .or(fields.model)
                .unwrap_or_else(|| DEFAULT_OPENAI_MODEL.to_owned());
            let max_tokens = env_max_tokens
                .or(fields.max_tokens)
                .unwrap_or(DEFAULT_MAX_TOKENS);
            let temperature = env_temperature
                .or(fields.temperature)
                .unwrap_or(DEFAULT_TEMPERATURE);
            ProviderConfig::OpenAi(OpenAiConfig {
                base_url,
                endpoint_url,
                api_key,
                model,
                max_tokens,
                temperature,
                extra_headers: fields.extra_headers,
            })
        }
        ProviderKind::Anthropic => {
            let mut fields = RawProviderFields::default();
            if let Some(root_obj) = &root
                && let Some(section) = root_obj.get("anthropic")
                && !section.is_null()
            {
                let obj = section
                    .as_object()
                    .context("config.anthropic must be a JSON object")?;
                fields.merge_from_object(obj, "config.anthropic")?;
            }
            if let Some(profile_obj) = active_profile {
                let ctx = format!(
                    "config.profiles.{}",
                    active_profile_name.as_deref().unwrap_or("active")
                );
                if let Some(nested) = profile_obj.get("anthropic")
                    && !nested.is_null()
                {
                    let obj = nested
                        .as_object()
                        .with_context(|| format!("{ctx}.anthropic must be a JSON object"))?;
                    fields.merge_from_object(obj, &format!("{ctx}.anthropic"))?;
                }
                fields.merge_from_object(profile_obj, &ctx)?;
            }
            let base_url = non_empty_env(&env_get, "FC_ANTHROPIC_BASE_URL")
                .or(fields.base_url)
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE_URL.to_owned());
            let endpoint_url = normalize_anthropic_url(&base_url)?;
            let api_key = non_empty_env(&env_get, "FC_ANTHROPIC_API_KEY")
                .or(fields.api_key)
                .or_else(|| non_empty_env(&env_get, "ANTHROPIC_API_KEY"));
            let model = non_empty_env(&env_get, "FC_ANTHROPIC_MODEL")
                .or(fields.model)
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_MODEL.to_owned());
            let max_tokens = env_max_tokens
                .or(fields.max_tokens)
                .unwrap_or(DEFAULT_MAX_TOKENS);
            let temperature = env_temperature
                .or(fields.temperature)
                .unwrap_or(DEFAULT_TEMPERATURE);
            let anthropic_version = non_empty_env(&env_get, "FC_ANTHROPIC_VERSION")
                .or(fields.anthropic_version)
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_VERSION.to_owned());
            ProviderConfig::Anthropic(AnthropicConfig {
                base_url,
                endpoint_url,
                api_key,
                model,
                max_tokens,
                temperature,
                anthropic_version,
                extra_headers: fields.extra_headers,
            })
        }
    };

    Ok(AppConfig {
        provider,
        profile: active_profile_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn defaults_to_windsurf_when_unconfigured() {
        let cfg = load_with(env_map(&[]), None).unwrap();
        assert_eq!(cfg.kind(), ProviderKind::Windsurf);
        assert!(cfg.config_tag().is_none());
    }

    #[test]
    fn explicit_missing_fc_config_errors() {
        let err = load_with(
            env_map(&[("FC_CONFIG", "/nonexistent/fast-context/config.json")]),
            None,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("failed to read config file"));
    }

    #[test]
    fn url_normalization_handles_all_forms() {
        assert_eq!(
            normalize_openai_url("https://api.openai.com").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_url("https://api.openai.com/").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_url("https://api.openai.com/v1").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_url("https://api.openai.com/v1/").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_url("https://api.openai.com/v1/chat/completions").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_url("https://generativelanguage.googleapis.com/v1beta/openai/")
                .unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert!(normalize_openai_url("ftp://example.com").is_err());

        assert_eq!(
            normalize_anthropic_url("https://api.anthropic.com").unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_url("https://api.anthropic.com/").unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_url("https://api.anthropic.com/v1").unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_url("https://api.anthropic.com/v1/messages").unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_url("https://proxy.local/custom/messages").unwrap(),
            "https://proxy.local/custom/messages"
        );
    }

    #[test]
    fn precedence_env_over_profile_over_file_over_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{
              "provider": "openai",
              "openai": {
                "base_url": "https://file.example.com/v1",
                "api_key": "file-key",
                "model": "file-model",
                "max_tokens": 2048,
                "temperature": 0.2,
                "extra_headers": { "X-From": "file", "X-Keep": "1" }
              },
              "profiles": {
                "local": {
                  "provider": "openai",
                  "base_url": "http://127.0.0.1:11434",
                  "model": "qwen2.5-coder:14b",
                  "extra_headers": { "X-From": "profile" }
                },
                "claude": {
                  "provider": "anthropic",
                  "base_url": "https://claude.example.com",
                  "model": "claude-haiku-4-5-20251001",
                  "anthropic_version": "2024-01-01"
                }
              }
            }"#,
        )
        .unwrap();

        // 1. File config only
        let cfg = load_with(env_map(&[]), Some(cfg_path.clone())).unwrap();
        let ProviderConfig::OpenAi(o) = &cfg.provider else {
            panic!("expected openai");
        };
        assert_eq!(
            o.endpoint_url,
            "https://file.example.com/v1/chat/completions"
        );
        assert_eq!(o.api_key.as_deref(), Some("file-key"));
        assert_eq!(o.model, "file-model");
        assert_eq!(o.max_tokens, 2048);
        assert_eq!(o.temperature, 0.2);

        // 2. Profile overrides file
        let cfg = load_with(env_map(&[("FC_PROFILE", "local")]), Some(cfg_path.clone())).unwrap();
        assert_eq!(cfg.profile.as_deref(), Some("local"));
        let ProviderConfig::OpenAi(o) = &cfg.provider else {
            panic!("expected openai");
        };
        assert_eq!(o.endpoint_url, "http://127.0.0.1:11434/v1/chat/completions");
        assert_eq!(o.model, "qwen2.5-coder:14b");
        assert_eq!(
            o.extra_headers.get("X-From").map(String::as_str),
            Some("profile")
        );
        assert_eq!(o.extra_headers.get("X-Keep").map(String::as_str), Some("1"));

        // 3. Env overrides profile and file
        let cfg = load_with(
            env_map(&[
                ("FC_CONFIG", cfg_path.to_str().unwrap()),
                ("FC_PROFILE", "claude"),
                ("FC_ANTHROPIC_MODEL", "claude-override"),
                ("ANTHROPIC_API_KEY", "sk-ant-fallback"),
                ("FC_MAX_TOKENS", "1024"),
                ("FC_TEMPERATURE", "0.5"),
            ]),
            None,
        )
        .unwrap();
        let ProviderConfig::Anthropic(a) = &cfg.provider else {
            panic!("expected anthropic");
        };
        assert_eq!(a.endpoint_url, "https://claude.example.com/v1/messages");
        assert_eq!(a.api_key.as_deref(), Some("sk-ant-fallback"));
        assert_eq!(a.model, "claude-override");
        assert_eq!(a.anthropic_version, "2024-01-01");
        assert_eq!(a.max_tokens, 1024);
        assert_eq!(a.temperature, 0.5);
        assert_eq!(
            cfg.config_tag().as_deref(),
            Some("provider=anthropic, model=claude-override")
        );

        // 4. Unknown profile errors explicitly
        let err = load_with(env_map(&[("FC_PROFILE", "missing")]), Some(cfg_path)).unwrap_err();
        assert!(format!("{err:#}").contains("profile 'missing' not found"));
    }

    #[test]
    fn env_only_without_config_file_and_empty_key_for_local() {
        let cfg = load_with(
            env_map(&[
                ("FC_PROVIDER", "openai"),
                ("FC_OPENAI_BASE_URL", "http://127.0.0.1:8080/v1"),
                ("FC_OPENAI_MODEL", "local-coder"),
            ]),
            None,
        )
        .unwrap();
        let ProviderConfig::OpenAi(o) = &cfg.provider else {
            panic!("expected openai");
        };
        assert_eq!(o.endpoint_url, "http://127.0.0.1:8080/v1/chat/completions");
        assert!(o.api_key.is_none());
        assert_eq!(o.model, "local-coder");
        assert!(!cfg.cache_identity().to_string().contains("api_key"));
    }

    #[test]
    fn invalid_provider_or_malformed_json_errors() {
        assert!(load_with(env_map(&[("FC_PROVIDER", "unknown")]), None).is_err());
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{not valid json").unwrap();
        assert!(load_with(env_map(&[]), Some(bad)).is_err());
    }
}
