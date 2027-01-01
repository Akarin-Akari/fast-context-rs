mod evidence;
mod repair;
use crate::{
    config::{AppConfig, ProviderKind},
    provider::{self, PromptVars, Session, TurnAction},
    rpc,
};
use anyhow::{Context, Result, ensure};
use fast_context_mcp_rs::*;
use regex::Regex;
use serde_json::Value;
use std::{
    env,
    path::PathBuf,
    sync::LazyLock,
    time::{Duration, Instant},
};

pub fn env_num(k: &str, d: u64, min: u64, max: u64) -> u64 {
    env::var(k)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(d)
        .clamp(min, max)
}
fn num(a: &Value, key: &str, d: u64, max: u64) -> Result<u64> {
    let n = a
        .get(key)
        .map_or(Some(d), Value::as_u64)
        .context("expected integer")?;
    ensure!((1..=max).contains(&n), "invalid {key}");
    Ok(n)
}
pub(crate) fn definitions(n: u64) -> String {
    // Preserve exact property order from commands.json (do NOT round-trip through serde_json::Value,
    // whose default BTreeMap sorts keys alphabetically and pushes "type" to the end, causing Devstral
    // to omit "type" in later rounds).
    let raw = include_str!("../assets/commands.json").trim();
    if n <= 1 {
        return raw.to_owned();
    }
    let cmd1_start = raw
        .find(r#""command1":"#)
        .expect("command1 in commands.json");
    let cmd1_body_start = cmd1_start + r#""command1":"#.len();
    let tail_marker = r#"},"required":["command1"]"#;
    let cmd1_body_end = raw[cmd1_body_start..]
        .find(tail_marker)
        .map(|i| cmd1_body_start + i)
        .expect("command1 end in commands.json");
    let cmd1_body = &raw[cmd1_body_start..cmd1_body_end];
    let mut out = String::with_capacity(raw.len() + (n as usize - 1) * (cmd1_body.len() + 16));
    out.push_str(&raw[..cmd1_body_end]);
    for i in 2..=n {
        out.push_str(&format!(r#","command{i}":"#));
        out.push_str(&cmd1_body.replace("Command 1", &format!("Command {i}")));
    }
    out.push_str(&raw[cmd1_body_end..]);
    out
}

/// Serialize tool call arguments keeping natural command order and `"type"` first in each command,
/// matching Node.js JSON.stringify insertion order so the remote model's in-context tool format stays stable.
pub(crate) fn serialize_tool_args(args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return args.to_string();
    };
    let mut entries: Vec<(&String, &Value)> = obj.iter().collect();
    entries.sort_by_key(|(k, _)| {
        k.strip_prefix("command")
            .and_then(|n| n.parse::<u32>().ok())
            .map_or((1u8, 0u32, k.as_str()), |n| (0u8, n, k.as_str()))
    });
    let mut out = String::from("{");
    for (idx, (k, v)) in entries.into_iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(k).unwrap_or_default());
        out.push(':');
        if let Some(cmd) = v.as_object() {
            const ORDER: &[&str] = &[
                "type",
                "pattern",
                "file",
                "path",
                "start_line",
                "end_line",
                "levels",
                "include",
                "exclude",
                "long_format",
                "all",
                "type_filter",
                "case_sensitive",
            ];
            out.push('{');
            let mut first = true;
            for &key in ORDER {
                if let Some(val) = cmd.get(key) {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    out.push_str(&serde_json::to_string(key).unwrap_or_default());
                    out.push(':');
                    out.push_str(&val.to_string());
                }
            }
            for (key, val) in cmd {
                if !ORDER.contains(&key.as_str()) {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    out.push_str(&serde_json::to_string(key).unwrap_or_default());
                    out.push(':');
                    out.push_str(&val.to_string());
                }
            }
            out.push('}');
        } else {
            out.push_str(&v.to_string());
        }
    }
    out.push('}');
    out
}

pub(crate) fn repair_arguments(name: &str, raw: &str) -> Option<Value> {
    repair::arguments(name, raw)
}

pub(crate) fn parse_tool_call(text: &str) -> Option<(&str, &str, Value)> {
    static CALL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[TOOL_CALLS\]\s*([A-Za-z0-9_]+)\s*\[ARGS\]").unwrap());
    for caps in CALL.captures_iter(text) {
        let m = caps.get(0)?;
        let name = caps.get(1)?.as_str();
        let raw = text[m.end()..].trim_start();
        if let Some(args) = repair::arguments(name, raw) {
            return Some((text[..m.start()].trim(), name, args));
        }
    }
    None
}

struct FormatResult {
    text: String,
    filtered_invalid: usize,
    truncated: usize,
}
fn format_files(t: &Tools, xml: &str, max: u64) -> FormatResult {
    let file = Regex::new(r#"(?s)<file\s+path=["']([^"']+)["']>(.*?)</file>"#).unwrap();
    let range = Regex::new(r"<range>(\d+)-(\d+)</range>").unwrap();
    let mut rows = vec![];
    let mut filtered_invalid = 0usize;
    let mut truncated = 0usize;
    for m in file.captures_iter(xml) {
        let Some(path) = t.answer_path(&m[1]) else {
            filtered_invalid += 1;
            continue;
        };
        if rows.len() >= max as usize {
            truncated += 1;
            continue;
        }
        let spans = range
            .captures_iter(&m[2])
            .map(|r| format!("L{}-{}", &r[1], &r[2]))
            .collect::<Vec<_>>()
            .join(", ");
        rows.push(format!("{} ({spans})", path.display()));
    }
    FormatResult {
        text: render(rows),
        filtered_invalid,
        truncated,
    }
}
fn render(rows: Vec<String>) -> String {
    let n = rows.len();
    if n == 0 {
        return "No relevant files found.".into();
    }
    let mut out = format!("Found {n} relevant files.\n");
    for (i, row) in rows.iter().enumerate() {
        out.push_str(&format!("\n  [{}/{n}] {row}", i + 1))
    }
    out
}
fn perf(stage: &str, start: Instant) {
    if env::var("FC_PERF").as_deref() == Ok("1") {
        eprintln!(
            "[perf] {stage} {:.2}ms",
            start.elapsed().as_secs_f64() * 1000.
        );
    }
}

trait TurnDriver {
    fn kind(&self) -> ProviderKind;
    async fn next_turn(&mut self, timeout_ms: u64, force_answer: bool) -> Result<TurnAction>;
    fn push_tool_results(&mut self, results: Vec<(String, String)>);
    fn push_empty_answer_retry(&mut self, notice: String);
    fn push_user_notice(&mut self, notice: String);
    fn compact_history(&mut self) -> bool;
    fn history_text(&self) -> String;
}

impl TurnDriver for Session {
    fn kind(&self) -> ProviderKind {
        Session::kind(self)
    }
    async fn next_turn(&mut self, timeout_ms: u64, force_answer: bool) -> Result<TurnAction> {
        Session::next_turn(self, timeout_ms, force_answer).await
    }
    fn push_tool_results(&mut self, results: Vec<(String, String)>) {
        Session::push_tool_results(self, results)
    }
    fn push_empty_answer_retry(&mut self, notice: String) {
        Session::push_empty_answer_retry(self, notice)
    }
    fn push_user_notice(&mut self, notice: String) {
        Session::push_user_notice(self, notice)
    }
    fn compact_history(&mut self) -> bool {
        Session::compact_history(self)
    }
    fn history_text(&self) -> String {
        Session::history_text(self)
    }
}

pub async fn search(a: Value) -> Result<String> {
    let start = Instant::now();
    let config = crate::config::load()?;
    let budget = env::var("FC_TOTAL_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(|n| Duration::from_millis(n.clamp(1000, 600000)));
    let result = search_with_config(a, &config, start, budget).await;
    perf("total", start);
    result.map_err(|e| diagnostic(e, &config))
}

pub(crate) async fn search_with_config(
    a: Value,
    config: &AppConfig,
    start: Instant,
    budget: Option<Duration>,
) -> Result<String> {
    search_with_driver(a, config, start, budget, async |vars, user| {
        Session::init(config, &vars, user).await
    })
    .await
}

fn diagnostic(err: anyhow::Error, config: &AppConfig) -> anyhow::Error {
    let message = format!("{err:#}");
    let (code, hint) = if let Some(remote) = err.downcast_ref::<rpc::RemoteError>() {
        let (code, default_hint) = remote.diagnostic();
        let hint = if code == "AUTH_ERROR" && config.kind() != ProviderKind::Windsurf {
            "Check the configured API key and provider credentials."
        } else {
            default_hint
        };
        (code, hint)
    } else if message.contains("response too large") {
        (
            "PAYLOAD_TOO_LARGE",
            "Reduce tree_depth or narrow project_path.",
        )
    } else if err
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|e| e.is_timeout())
    {
        ("TIMEOUT", "Reduce max_turns or narrow project_path.")
    } else if err.downcast_ref::<reqwest::Error>().is_some() {
        ("NETWORK_ERROR", config.network_hint())
    } else {
        return err;
    };
    anyhow::anyhow!("{message}\n\n[diagnostic] error_type={code}\n[hint] {hint}")
}

async fn search_with_driver<D, Init>(
    a: Value,
    config: &AppConfig,
    start: Instant,
    budget: Option<Duration>,
    init_driver: Init,
) -> Result<String>
where
    D: TurnDriver,
    Init: AsyncFnOnce(PromptVars, String) -> Result<D>,
{
    let query = a["query"].as_str().context("query required")?;
    let turns = num(&a, "max_turns", env_num("FC_MAX_TURNS", 3, 1, 5), 5)?;
    let max = num(&a, "max_results", 10, 30)?;
    let depth = num(&a, "tree_depth", 3, 6)?;
    let commands = env_num("FC_MAX_COMMANDS", 8, 1, 20);
    let timeout = env_num("FC_TIMEOUT_MS", 30000, 1000, 300000);
    let exclude: Vec<String> = serde_json::from_value(
        a.get("exclude_paths")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
    )?;
    let include_generated = match a.get("include_generated") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().context("invalid include_generated")?,
    };
    let root = match a
        .get("project_path")
        .map(|v| v.as_str().context("invalid project_path"))
        .transpose()?
        .unwrap_or("")
    {
        "" => env::current_dir()?,
        s => PathBuf::from(s),
    };
    let exclude_note = if exclude.is_empty() {
        String::new()
    } else {
        format!(", exclude_paths=[{}]", exclude.join(", "))
    };
    let mut normalized_exclude = exclude.clone();
    normalized_exclude.sort();
    normalized_exclude.dedup();
    let enabled = crate::cache::enabled();
    let (tools, repo_map, stamp) = tokio::task::spawn_blocking(move || -> Result<_> {
        let timer = Instant::now();
        let t = Tools::new(&root)?
            .with_exclusions(&exclude)
            .with_include_generated(include_generated);
        let repo_map = t.repo_map_with_stats(depth, &[])?;
        perf("repo_map", timer);
        let timer = Instant::now();
        let stamp = enabled.then(|| t.fingerprint()).flatten();
        perf("fingerprint", timer);
        Ok((t, repo_map, stamp))
    })
    .await??;
    let effective_include_generated = tools.include_generated();
    let RepoMap {
        text: map,
        depth: d,
        omitted_dirs,
    } = repo_map;
    let key = stamp.map(|s| {
        (
            s,
            serde_json::json!([
                query,
                turns,
                max,
                depth,
                commands,
                normalized_exclude,
                effective_include_generated,
                config.cache_identity()
            ])
            .to_string(),
        )
    });
    if let Some(k) = &key
        && let Some(hit) = crate::cache::lookup(k)
    {
        return Ok(hit);
    }
    let kb = (map.len() as f64 / 1024. * 10.).round() / 10.;
    let user = format!(
        "Problem Statement: {query}\n\nRepo Map (tree -L {d} /codebase):\n\x60\x60\x60text\n{map}\n\x60\x60\x60"
    );
    let vars = PromptVars {
        max_turns: turns,
        max_commands: commands,
        max_results: max,
    };
    let timer = Instant::now();
    let mut driver = init_driver(vars, user).await?;
    perf("login", timer);
    let mut patterns = Vec::<String>::new();
    let mut answer = String::new();
    let mut evidence = evidence::Evidence::default();
    let mut rounds = 0;
    let mut extra = 0;
    let mut retried_empty = false;
    let retry_empty_enabled = !matches!(
        env::var("FC_RETRY_EMPTY")
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "0" | "false" | "off" | "no"
    );
    let mut stream_err: Option<anyhow::Error> = None;
    while rounds <= turns {
        let timer = Instant::now();
        let remaining = budget.map(|b| b.saturating_sub(start.elapsed()));
        if remaining.is_some_and(|r| r.is_zero()) {
            stream_err = Some(anyhow::anyhow!("TIMEOUT: search time budget exhausted"));
            break;
        }
        let force_answer = rounds == turns;
        let call_fut = async {
            match driver.next_turn(timeout, force_answer).await {
                Err(e)
                    if (e
                        .downcast_ref::<rpc::RemoteError>()
                        .is_some_and(|e| e.status == 413)
                        || e.downcast_ref::<reqwest::Error>()
                            .is_some_and(|r| r.is_timeout()))
                        && driver.compact_history() =>
                {
                    driver.next_turn(timeout, force_answer).await
                }
                other => other,
            }
        };
        let action = match remaining {
            Some(rem) => match tokio::time::timeout(rem, call_fut).await {
                Ok(Ok(act)) => act,
                Ok(Err(e)) => {
                    stream_err = Some(e);
                    break;
                }
                Err(_) => {
                    stream_err = Some(anyhow::anyhow!("TIMEOUT: search time budget exhausted"));
                    break;
                }
            },
            None => match call_fut.await {
                Ok(act) => act,
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            },
        };
        perf("rpc", timer);
        match action {
            TurnAction::Unstructured(text) => {
                answer = text;
                break;
            }
            TurnAction::Answer(ans) => {
                answer = ans;
                let within_retry_budget = budget.is_none_or(|b| start.elapsed() < b * 2 / 3);
                if retry_empty_enabled
                    && !answer.contains("<file ")
                    && !retried_empty
                    && rounds < turns
                    && within_retry_budget
                {
                    retried_empty = true;
                    answer.clear();
                    rounds += 1;
                    driver.push_empty_answer_retry(
                        "No files were returned. Try an alternative search using file names, glob or narrower directories before answering."
                            .into(),
                    );
                    continue;
                }
                break;
            }
            TurnAction::ToolCalls(calls) => {
                let mut valid = 0usize;
                let mut results = Vec::with_capacity(calls.len());
                let timer = Instant::now();
                for call in calls {
                    let normalized = if call.name == "restricted_exec" {
                        if driver.kind() == ProviderKind::Windsurf {
                            call.args
                        } else {
                            provider::normalize_exec_args(&call.args, commands)
                        }
                    } else if driver.kind() != ProviderKind::Windsurf
                        && provider::is_direct_subcommand(&call.name)
                    {
                        provider::wrap_direct_subcommand(&call.name, &call.args)
                    } else {
                        ensure!(
                            driver.kind() != ProviderKind::Windsurf,
                            "unsupported remote tool"
                        );
                        results.push((
                            call.id,
                            format!(
                                "Error: unsupported tool '{}'; use restricted_exec or answer.",
                                call.name
                            ),
                        ));
                        continue;
                    };
                    let obj = normalized.as_object();
                    if obj.is_none() {
                        ensure!(driver.kind() != ProviderKind::Windsurf, "malformed command");
                    }
                    if let Some(obj) = obj {
                        for (k, v) in obj {
                            if !k.starts_with("command") {
                                continue;
                            }
                            if v["type"].is_string()
                                || v["file"].is_string()
                                || (v["pattern"].is_string() && v["path"].is_string())
                            {
                                valid += 1;
                            }
                            if v["type"] == "rg"
                                && let Some(p) = v["pattern"].as_str()
                                && !patterns.iter().any(|s| s == p)
                            {
                                patterns.push(p.into());
                            }
                        }
                    }
                    let out = tools
                        .batch_observed(&normalized, |cmd, text| evidence.record(cmd, text))
                        .await;
                    results.push((call.id, out));
                }
                rpc::trace(&format!("restricted_exec: {valid} commands"));
                perf("local_batch", timer);
                driver.push_tool_results(results);
                // Only converge early when user explicitly configured FC_TOTAL_TIMEOUT_MS.
                if rounds < turns
                    && budget.is_some_and(|b| {
                        b.saturating_sub(start.elapsed())
                            <= Duration::from_millis(timeout).min(b / 3)
                    })
                {
                    rounds = turns;
                } else if valid == 0 && extra < 2 {
                    extra += 1;
                    continue;
                } else {
                    rounds += 1;
                }
                if rounds == turns {
                    driver.push_user_notice(include_str!("../assets/final.txt").into());
                }
            }
        }
    }
    let history = driver.history_text();
    let (mut out, mut patterns, salvaged, filtered_invalid, truncated_results) =
        tokio::task::spawn_blocking(move || {
            let formatted = format_files(&tools, &answer, max);
            if !formatted.text.starts_with("Found ")
                && let Some(recovered) =
                    evidence.recover_with_history(&tools, &answer, &history, &mut patterns, max)
            {
                return (
                    recovered,
                    patterns,
                    true,
                    formatted.filtered_invalid,
                    formatted.truncated,
                );
            }
            (
                formatted.text,
                patterns,
                false,
                formatted.filtered_invalid,
                formatted.truncated,
            )
        })
        .await?;
    if let Some(err) = stream_err
        && !salvaged
    {
        return Err(err);
    }
    patterns.retain(|p| p.encode_utf16().count() >= 3);
    if !patterns.is_empty() {
        if out == "No relevant files found." {
            out = "No files found.".into();
        }
        out.push_str(&format!("\n\ngrep keywords: {}", patterns.join(", ")))
    }
    out.push_str(&format!("\n\n[config] tree_depth={d}, tree_size={kb}KB, max_turns={turns}, max_results={max}, timeout_ms={timeout}{exclude_note}"));
    if let Some(tag) = config.config_tag() {
        out.push_str(&format!(", {tag}"));
    }
    if effective_include_generated {
        out.push_str(", include_generated=true");
    }
    if omitted_dirs > 0 {
        out.push_str(&format!(", omitted_dirs={omitted_dirs}"));
    }
    if filtered_invalid > 0 {
        out.push_str(&format!(", filtered_invalid={filtered_invalid}"));
    }
    if truncated_results > 0 {
        out.push_str(&format!(", truncated_results={truncated_results}"));
    }
    if retried_empty {
        out.push_str(", retried_empty=true");
    }
    if salvaged {
        out.push_str(", salvaged_response=true");
        rpc::trace("salvaged response");
    }
    if !salvaged
        && let Some(key) = key
        && out.starts_with("Found ")
    {
        crate::cache::insert(key, out.clone())
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tool_args() {
        let (thought, tool, args) = parse_tool_call(
            r#"plan[TOOL_CALLS]restricted_exec[ARGS]{"command1":{"type":"rg","pattern":"[{}]"}}trailing"#,
        )
        .unwrap();
        assert_eq!(thought, "plan");
        assert_eq!(tool, "restricted_exec");
        assert_eq!(args["command1"]["pattern"], "[{}]");
        assert!(parse_tool_call("missing").is_none());
        // Literal [TOOL_CALLS] mentioned inside thinking must not shadow the real tool call.
        let with_literal = concat!(
            "I noticed [TOOL_CALLS] parsing in core.mjs and example [TOOL_CALLS]fake[ARGS]not-json. ",
            r#"[TOOL_CALLS]restricted_exec[ARGS]{"command1":{"type":"ls","path":"/codebase"}}"#
        );
        let (thought2, tool2, args2) = parse_tool_call(with_literal).unwrap();
        assert!(thought2.contains("[TOOL_CALLS] parsing in core.mjs"));
        assert_eq!(tool2, "restricted_exec");
        assert_eq!(args2["command1"]["type"], "ls");
    }
    #[test]
    fn command_schema() {
        let raw = definitions(8);
        let v: Value = serde_json::from_str(&raw).unwrap();
        let props = &v[0]["function"]["parameters"]["properties"];
        assert_eq!(props.as_object().unwrap().len(), 8);
        assert_eq!(props["command8"]["oneOf"].as_array().unwrap().len(), 5);
        // Ensure original key order is preserved ("type" before "function" / "pattern" / "file").
        assert!(raw.starts_with(r#"[{"type":"function","function":{"name":"restricted_exec""#));
        assert!(raw.contains(r#"{"type":{"type":"string","const":"rg""#));
        assert!(raw.contains(r#"{"type":{"type":"string","const":"readfile""#));
        let serialized = serialize_tool_args(&serde_json::json!({
            "command2": {"file": "/codebase/a.rs", "start_line": 1, "type": "readfile"},
            "command1": {"path": "/codebase", "pattern": "foo", "type": "rg"}
        }));
        assert_eq!(
            serialized,
            r#"{"command1":{"type":"rg","pattern":"foo","path":"/codebase"},"command2":{"type":"readfile","file":"/codebase/a.rs","start_line":1}}"#
        );
    }
    #[test]
    fn valid_files_only() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "test").unwrap();
        let t = Tools::new(tmp.path()).unwrap();
        let res = format_files(
            &t,
            r#"<file path="/codebase/a.rs"><range>1-2</range></file><file path="../private"></file>"#,
            5,
        );
        assert!(res.text.contains("a.rs (L1-2)"));
        assert!(!res.text.contains("private"));
        assert_eq!(res.filtered_invalid, 1);
        assert_eq!(res.truncated, 0);
    }
}

#[test]
fn node_response_repair() {
    let data: Value = serde_json::from_str(include_str!("../tests/fixtures/repair.json")).unwrap();
    for row in data["calls"].as_array().unwrap() {
        let actual = parse_tool_call(row[0].as_str().unwrap());
        assert_eq!(serde_json::json!(actual), row[1], "{}", row[0]);
    }
}

#[cfg(test)]
mod replay {
    use super::*;
    use crate::config::{AnthropicConfig, OpenAiConfig, ProviderConfig};
    use serde_json::json;
    use std::{
        collections::{BTreeMap, VecDeque},
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    struct MockWindsurfDriver<S> {
        session: provider::windsurf::WindsurfSession,
        req_mirror: StreamRequest,
        stream: S,
    }

    impl<S> TurnDriver for MockWindsurfDriver<S>
    where
        S: AsyncFnMut(&mut StreamRequest, u64) -> Result<String>,
    {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Windsurf
        }
        async fn next_turn(&mut self, timeout_ms: u64, _force_answer: bool) -> Result<TurnAction> {
            let raw = (self.stream)(&mut self.req_mirror, timeout_ms).await?;
            let action = self.session.consume_reply(&raw);
            if let TurnAction::ToolCalls(ref calls) = action
                && let Some(c) = calls.first()
                && c.name == "restricted_exec"
            {
                self.req_mirror.messages.push(ChatMessage {
                    role: 2,
                    content: String::new(),
                    call: Some(ToolCall {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        arguments: serialize_tool_args(&c.args),
                    }),
                    reference: None,
                });
            }
            Ok(action)
        }
        fn push_tool_results(&mut self, results: Vec<(String, String)>) {
            for (id, out) in &results {
                self.req_mirror.messages.push(ChatMessage {
                    role: 4,
                    content: out.clone(),
                    call: None,
                    reference: Some(id.clone()),
                });
            }
            self.session.push_tool_results(results);
        }
        fn push_empty_answer_retry(&mut self, notice: String) {
            self.push_user_notice(notice);
        }
        fn push_user_notice(&mut self, notice: String) {
            self.req_mirror.messages.push(ChatMessage {
                role: 1,
                content: notice.clone(),
                ..Default::default()
            });
            self.session.push_user_notice(notice);
        }
        fn compact_history(&mut self) -> bool {
            self.session.compact_history()
        }
        fn history_text(&self) -> String {
            self.session.history_text()
        }
    }

    async fn search_windsurf_replay(
        a: Value,
        start: Instant,
        budget: Option<Duration>,
        login: impl Future<Output = Result<Metadata>>,
        stream: impl AsyncFnMut(&mut StreamRequest, u64) -> Result<String>,
    ) -> Result<String> {
        let cfg = AppConfig {
            provider: ProviderConfig::Windsurf { model: None },
            profile: None,
        };
        search_with_driver(a, &cfg, start, budget, async |vars, user| {
            let metadata = login.await?;
            let sys = provider::build_windsurf_system_prompt(&vars);
            let req_mirror = StreamRequest {
                metadata: metadata.clone(),
                messages: vec![
                    ChatMessage {
                        role: 5,
                        content: sys.clone(),
                        ..Default::default()
                    },
                    ChatMessage {
                        role: 1,
                        content: user.clone(),
                        ..Default::default()
                    },
                ],
                tools: definitions(vars.max_commands),
            };
            let session = provider::windsurf::WindsurfSession::from_metadata(
                metadata,
                sys,
                user,
                vars.max_commands,
            );
            Ok(MockWindsurfDriver {
                session,
                req_mirror,
                stream,
            })
        })
        .await
    }

    async fn run(last: &str, query: &str) -> String {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("orchestrator.py"),
            "EventHandler\norchestrator.dispatching\n",
        )
        .unwrap();
        std::fs::write(root.path().join("other.py"), "pass").unwrap();
        let mut replies = vec![
            last,
            r#"[TOOL_CALLS]restricted_exec[ARGS]{command1:{type:"rg",pattern:"EventHandler",path:"/codebase",},command2:{type:"rg",pattern:"dispatch",path:"/codebase"}}"#,
        ];
        let result = search_windsurf_replay(
            json!({"query":query,"project_path":root.path(),"max_turns":1}),
            Instant::now(),
            Some(Duration::from_secs(90)),
            async { Ok(Metadata::default()) },
            async |req: &mut StreamRequest, _: u64| {
                if replies.len() == 1 {
                    assert!(
                        req.messages[3]
                            .content
                            .contains("/codebase/orchestrator.py:2:")
                    );
                    assert_eq!(req.messages[4].content, include_str!("../assets/final.txt"));
                }
                Ok(replies.pop().unwrap().to_owned())
            },
        )
        .await
        .unwrap();
        assert!(replies.is_empty());
        result
    }

    #[tokio::test]
    async fn dispatch_replay() {
        let q = "How does the orchestrator dispatch incoming events to the right handler?";
        for bad in [
            "",
            "unstructured",
            r#"[TOOL_CALLS]answer[ARGS]{"answer":""}"#,
            r#"[TOOL_CALLS]restricted_exec[ARGS]{"command1":{"type":"ls","path":"/codebase"}}"#,
        ] {
            let out = run(bad, q).await;
            assert!(
                out.contains("orchestrator.py (L1-1, L2-2)")
                    && out.contains("salvaged_response=true"),
                "{out}"
            );
            assert!(!out.contains("other.py"));
            assert!(!out.contains("provider="), "{out}");
        }
        let ok = run(
            r#"[TOOL_CALLS]answer[ARGS]{"answer":"<file path='/codebase/other.py'><range>1-1</range></file>"}"#,
            q,
        )
        .await;
        assert!(ok.contains("other.py (L1-1)") && !ok.contains("salvaged_response"));
        assert!(!ok.contains("orchestrator.py"));
        assert!(!ok.contains("provider="), "{ok}");
    }

    #[tokio::test]
    async fn default_empty_retry_and_diagnostics() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("node_modules/pkg")).unwrap();
        std::fs::write(
            root.path().join("node_modules/pkg/dep.js"),
            "export const x = 1;",
        )
        .unwrap();
        std::fs::write(root.path().join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.path().join("b.rs"), "fn b() {}\n").unwrap();
        let mut replies = vec![
            r#"[TOOL_CALLS]answer[ARGS]{"answer":"<ANSWER><file path=\"/codebase/a.rs\"><range>1-1</range></file><file path=\"/codebase/b.rs\"><range>1-1</range></file><file path=\"/codebase/missing.rs\"><range>1-1</range></file></ANSWER>"}"#,
            r#"[TOOL_CALLS]answer[ARGS]{"answer":"<ANSWER></ANSWER>"}"#,
        ];
        let out = search_windsurf_replay(
            json!({
                "query": "find a and b",
                "project_path": root.path(),
                "max_turns": 2,
                "max_results": 1
            }),
            Instant::now(),
            Some(Duration::from_secs(90)),
            async { Ok(Metadata::default()) },
            async |req: &mut StreamRequest, _: u64| {
                if replies.len() == 2 {
                    assert!(req.messages[1].content.contains("node_modules/ (omitted)"));
                }
                Ok(replies.pop().unwrap().to_owned())
            },
        )
        .await
        .unwrap();
        assert!(replies.is_empty());
        assert!(out.contains("Found 1 relevant files."), "{out}");
        assert!(out.contains("omitted_dirs=1"), "{out}");
        assert!(out.contains("filtered_invalid=1"), "{out}");
        assert!(out.contains("truncated_results=1"), "{out}");
        assert!(out.contains("retried_empty=true"), "{out}");
    }

    #[derive(Clone)]
    struct RecordedRequest {
        path: String,
        headers: BTreeMap<String, String>,
        body: Value,
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    fn spawn_mock_server(
        responses: Vec<MockResponse>,
    ) -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let q = Arc::clone(&queue);
        let rec = Arc::clone(&recorded);
        std::thread::spawn(move || {
            loop {
                let next = { q.lock().unwrap().pop_front() };
                let Some(resp) = next else {
                    break;
                };
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                if let Some(end) = header_end {
                    let head = String::from_utf8_lossy(&buf[..end - 4]);
                    let mut lines = head.lines();
                    let first = lines.next().unwrap_or("");
                    let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                    let mut headers = BTreeMap::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                        }
                    }
                    let body =
                        serde_json::from_slice(&buf[end..end + content_len]).unwrap_or(Value::Null);
                    rec.lock().unwrap().push(RecordedRequest {
                        path,
                        headers,
                        body,
                    });
                }
                let reason = match resp.status {
                    200 => "OK",
                    401 => "Unauthorized",
                    413 => "Payload Too Large",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let mut raw = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status,
                    reason,
                    resp.body.len()
                );
                for (k, v) in resp.headers {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&resp.body);
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), recorded)
    }

    fn openai_cfg(base: &str, model: &str, api_key: Option<&str>) -> AppConfig {
        let endpoint = crate::config::normalize_openai_url(base).unwrap();
        AppConfig {
            provider: ProviderConfig::OpenAi(OpenAiConfig {
                base_url: base.into(),
                endpoint_url: endpoint,
                api_key: api_key.map(str::to_owned),
                model: model.into(),
                max_tokens: 2048,
                temperature: 0.0,
                extra_headers: BTreeMap::from([("X-Custom".into(), "ok".into())]),
            }),
            profile: None,
        }
    }

    fn anthropic_cfg(base: &str, model: &str, api_key: Option<&str>) -> AppConfig {
        let endpoint = crate::config::normalize_anthropic_url(base).unwrap();
        AppConfig {
            provider: ProviderConfig::Anthropic(AnthropicConfig {
                base_url: base.into(),
                endpoint_url: endpoint,
                api_key: api_key.map(str::to_owned),
                model: model.into(),
                max_tokens: 2048,
                temperature: 0.0,
                anthropic_version: "2023-06-01".into(),
                extra_headers: BTreeMap::from([("X-Trace".into(), "yes".into())]),
            }),
            profile: None,
        }
    }

    #[tokio::test]
    async fn openai_multi_tool_calls_and_answer_loopback() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("billing.rs"),
            "pub fn apply_discount(p: i64) -> i64 {\n    p - 10\n}\n",
        )
        .unwrap();
        let (base, recorded) = spawn_mock_server(vec![
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [
                                {
                                    "id": "call_rg",
                                    "type": "function",
                                    "function": {
                                        "name": "restricted_exec",
                                        "arguments": json!({"commands": [{"type": "rg", "pattern": "apply_discount", "path": "/codebase"}]}).to_string()
                                    }
                                },
                                {
                                    "id": "call_read",
                                    "type": "function",
                                    "function": {
                                        "name": "restricted_exec",
                                        "arguments": json!({"commands": [{"type": "readfile", "file": "/codebase/billing.rs", "start_line": 1, "end_line": 3}]}).to_string()
                                    }
                                }
                            ]
                        }
                    }]
                })
                .to_string(),
            },
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_ans",
                                "type": "function",
                                "function": {
                                    "name": "answer",
                                    "arguments": json!({
                                        "files": [{"path": "/codebase/billing.rs", "ranges": ["1-3"]}]
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                })
                .to_string(),
            },
        ]);

        let cfg = openai_cfg(&base, "gpt-4.1-mini", Some("sk-secret-openai-999"));
        let out = search_with_config(
            json!({
                "query": "where is discount applied",
                "project_path": root.path(),
                "max_turns": 3
            }),
            &cfg,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();

        assert!(out.contains("Found 1 relevant files."), "{out}");
        assert!(out.contains("billing.rs (L1-3)"), "{out}");
        assert!(out.contains("grep keywords: apply_discount"), "{out}");
        assert!(out.contains("provider=openai, model=gpt-4.1-mini"), "{out}");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].path, "/v1/chat/completions");
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer sk-secret-openai-999")
        );
        assert_eq!(
            reqs[0].headers.get("x-custom").map(String::as_str),
            Some("ok")
        );
        // Second turn must send matching role=tool results for BOTH call IDs.
        let msgs = reqs[1].body["messages"].as_array().unwrap();
        let tool_ids: Vec<&str> = msgs
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["tool_call_id"].as_str())
            .collect();
        assert_eq!(tool_ids, vec!["call_rg", "call_read"]);
    }

    #[tokio::test]
    async fn openai_xml_in_content_fallback_and_auth_redaction() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("auth.rs"), "pub fn check_jwt() {}\n").unwrap();

        // 1. Direct <ANSWER> in plain text content (no tool_calls) + empty API key (local server)
        let (base, recorded) = spawn_mock_server(vec![MockResponse {
            status: 200,
            headers: vec![],
            body: json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "<ANSWER><file path=\"/codebase/auth.rs\"><range>1-1</range></file></ANSWER>"
                    }
                }]
            })
            .to_string(),
        }]);
        let cfg = openai_cfg(&base, "local-qwen", None);
        let out = search_with_config(
            json!({"query": "jwt check", "project_path": root.path(), "max_turns": 2}),
            &cfg,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();
        assert!(out.contains("auth.rs (L1-1)"), "{out}");
        assert!(
            !recorded.lock().unwrap()[0]
                .headers
                .contains_key("authorization")
        );

        // 2. 401 error redacts secret API key and produces AUTH_ERROR diagnostic
        let (base_err, _) = spawn_mock_server(vec![MockResponse {
            status: 401,
            headers: vec![],
            body: json!({
                "error": {
                    "code": "invalid_api_key",
                    "message": "Rejected key sk-topsecret-1234567890 in Authorization: Bearer sk-topsecret-1234567890"
                }
            })
            .to_string(),
        }]);
        let cfg_err = openai_cfg(&base_err, "gpt-4.1-mini", Some("sk-topsecret-1234567890"));
        let err = search_with_config(
            json!({"query": "jwt check 2", "project_path": root.path(), "max_turns": 2}),
            &cfg_err,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .map_err(|e| diagnostic(e, &cfg_err))
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("sk-topsecret"), "{text}");
        assert!(text.contains("error_type=AUTH_ERROR"), "{text}");

        // 3. 429 with Retry-After > 5 skips retry and classifies RATE_LIMITED
        let (base_429, rec_429) = spawn_mock_server(vec![MockResponse {
            status: 429,
            headers: vec![("Retry-After".into(), "12".into())],
            body: json!({
                "error": {
                    "code": "rate_limit_exceeded",
                    "message": "Too many requests"
                }
            })
            .to_string(),
        }]);
        let cfg_429 = openai_cfg(&base_429, "gpt-4.1-mini", Some("sk-key-429"));
        let err_429 = search_with_config(
            json!({"query": "jwt check 3", "project_path": root.path(), "max_turns": 2}),
            &cfg_429,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .map_err(|e| diagnostic(e, &cfg_429))
        .unwrap_err();
        let text_429 = format!("{err_429:#}");
        assert!(text_429.contains("error_type=RATE_LIMITED"), "{text_429}");
        assert!(text_429.contains("retry_after_s=12"), "{text_429}");
        assert_eq!(rec_429.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn anthropic_tool_use_to_answer_loopback() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("router.rs"),
            "pub fn dispatch_route() {\n    // route\n}\n",
        )
        .unwrap();
        let (base, recorded) = spawn_mock_server(vec![
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "Let me search for route dispatch."},
                        {
                            "type": "tool_use",
                            "id": "toolu_01",
                            "name": "restricted_exec",
                            "input": {
                                "commands": [
                                    {"type": "rg", "pattern": "dispatch_route", "path": "/codebase"},
                                    {"type": "readfile", "file": "/codebase/router.rs", "start_line": 1, "end_line": 3}
                                ]
                            }
                        }
                    ]
                })
                .to_string(),
            },
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "id": "msg_2",
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "toolu_02",
                            "name": "answer",
                            "input": {
                                "answer": "<ANSWER><file path=\"/codebase/router.rs\"><range>1-3</range></file></ANSWER>"
                            }
                        }
                    ]
                })
                .to_string(),
            },
        ]);

        let cfg = anthropic_cfg(
            &base,
            "claude-haiku-4-5-20251001",
            Some("sk-ant-test-secret"),
        );
        let out = search_with_config(
            json!({
                "query": "where is route dispatch",
                "project_path": root.path(),
                "max_turns": 1
            }),
            &cfg,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();

        assert!(out.contains("Found 1 relevant files."), "{out}");
        assert!(out.contains("router.rs (L1-3)"), "{out}");
        assert!(
            out.contains("provider=anthropic, model=claude-haiku-4-5-20251001"),
            "{out}"
        );

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].path, "/v1/messages");
        assert_eq!(
            reqs[0].headers.get("x-api-key").map(String::as_str),
            Some("sk-ant-test-secret")
        );
        assert_eq!(
            reqs[0].headers.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );
        assert!(
            reqs[0].body["system"]
                .as_str()
                .unwrap()
                .contains("restricted_exec")
        );
        // Verify strict user -> assistant -> user alternation even when final.txt notice is added!
        let msgs = reqs[1].body["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        let last_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(last_blocks[0]["type"], "tool_result");
        assert_eq!(last_blocks[0]["tool_use_id"], "toolu_01");
        assert_eq!(last_blocks[1]["type"], "text");
        assert_eq!(last_blocks[1]["text"], include_str!("../assets/final.txt"));
        // Final turn (rounds == turns) must force the answer tool.
        assert_eq!(reqs[1].body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(reqs[1].body["tools"][0]["name"], "answer");
        assert_eq!(
            reqs[1].body["tool_choice"],
            json!({"type": "tool", "name": "answer"})
        );
    }

    #[tokio::test]
    async fn cache_isolates_different_providers_and_models() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("one.rs"), "pub fn one() {}\n").unwrap();
        std::fs::write(root.path().join("two.rs"), "pub fn two() {}\n").unwrap();

        let (base_a, rec_a) = spawn_mock_server(vec![MockResponse {
            status: 200,
            headers: vec![],
            body: json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "<ANSWER><file path=\"/codebase/one.rs\"><range>1-1</range></file></ANSWER>"
                    }
                }]
            })
            .to_string(),
        }]);
        let (base_b, rec_b) = spawn_mock_server(vec![MockResponse {
            status: 200,
            headers: vec![],
            body: json!({
                "id": "msg_cache",
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "text",
                    "text": "<ANSWER><file path=\"/codebase/two.rs\"><range>1-1</range></file></ANSWER>"
                }]
            })
            .to_string(),
        }]);

        let query = json!({
            "query": "cache isolation unique query",
            "project_path": root.path(),
            "max_turns": 2
        });

        let cfg_a = openai_cfg(&base_a, "model-a", None);
        let out_a1 = search_with_config(
            query.clone(),
            &cfg_a,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();
        assert!(out_a1.contains("one.rs (L1-1)"), "{out_a1}");
        assert!(!out_a1.contains("cache_hit=true"), "{out_a1}");

        // Same provider + model hits cache (no second HTTP call to base_a)
        let out_a2 = search_with_config(
            query.clone(),
            &cfg_a,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();
        assert!(out_a2.contains("one.rs (L1-1)"), "{out_a2}");
        assert!(out_a2.contains("cache_hit=true"), "{out_a2}");
        assert_eq!(rec_a.lock().unwrap().len(), 1);

        // Different provider (Anthropic) for the exact same query must NOT hit OpenAI's cache
        let cfg_b = anthropic_cfg(&base_b, "model-b", None);
        let out_b =
            search_with_config(query, &cfg_b, Instant::now(), Some(Duration::from_secs(30)))
                .await
                .unwrap();
        assert!(out_b.contains("two.rs (L1-1)"), "{out_b}");
        assert!(!out_b.contains("cache_hit=true"), "{out_b}");
        assert_eq!(rec_b.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn openai_413_compacts_history_preserving_tool_pairs() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("core.rs"), "pub fn core_entry() {}\n").unwrap();
        let (base, recorded) = spawn_mock_server(vec![
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_1",
                                "type": "function",
                                "function": {
                                    "name": "restricted_exec",
                                    "arguments": json!({"commands": [{"type": "ls", "path": "/codebase"}]}).to_string()
                                }
                            }]
                        }
                    }]
                })
                .to_string(),
            },
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_2",
                                "type": "function",
                                "function": {
                                    "name": "restricted_exec",
                                    "arguments": json!({"commands": [{"type": "rg", "pattern": "core_entry", "path": "/codebase"}]}).to_string()
                                }
                            }]
                        }
                    }]
                })
                .to_string(),
            },
            MockResponse {
                status: 413,
                headers: vec![],
                body: json!({"error": {"code": "payload_too_large", "message": "too big"}})
                    .to_string(),
            },
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "<ANSWER><file path=\"/codebase/core.rs\"><range>1-1</range></file></ANSWER>"
                        }
                    }]
                })
                .to_string(),
            },
        ]);

        let cfg = openai_cfg(&base, "compact-model", None);
        let out = search_with_config(
            json!({
                "query": "find core entry",
                "project_path": root.path(),
                "max_turns": 3
            }),
            &cfg,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();
        assert!(out.contains("core.rs (L1-1)"), "{out}");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        let compacted = reqs[3].body["messages"].as_array().unwrap();
        let roles: Vec<&str> = compacted
            .iter()
            .filter_map(|m| m["role"].as_str())
            .collect();
        // system, initial user, omitted user notice, last assistant(call_2), tool(call_2)
        assert_eq!(roles, vec!["system", "user", "user", "assistant", "tool"]);
        assert_eq!(compacted[4]["tool_call_id"], "call_2");
    }

    #[tokio::test]
    async fn anthropic_empty_answer_retry_preserves_tool_result_alternation() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("svc.rs"), "pub fn handle() {}\n").unwrap();
        let (base, recorded) = spawn_mock_server(vec![
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "id": "msg_empty",
                    "type": "message",
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_empty",
                        "name": "answer",
                        "input": { "answer": "<ANSWER></ANSWER>" }
                    }]
                })
                .to_string(),
            },
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "id": "msg_found",
                    "type": "message",
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_ok",
                        "name": "answer",
                        "input": { "files": [{"path": "/codebase/svc.rs", "ranges": ["1-1"]}] }
                    }]
                })
                .to_string(),
            },
        ]);

        let cfg = anthropic_cfg(&base, "claude-haiku-4-5-20251001", Some("sk-ant-retry"));
        let out = search_with_config(
            json!({
                "query": "find svc handle",
                "project_path": root.path(),
                "max_turns": 2
            }),
            &cfg,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();
        assert!(out.contains("svc.rs (L1-1)"), "{out}");
        assert!(out.contains("retried_empty=true"), "{out}");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let msgs = reqs[1].body["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_empty");
    }

    #[tokio::test]
    async fn openai_direct_subcommand_tool_calls_execute_without_retry() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("discount.rs"),
            "pub fn calc_discount() -> i32 { 42 }\n",
        )
        .unwrap();
        let (base, recorded) = spawn_mock_server(vec![
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [
                                {
                                    "id": "call_direct_rg",
                                    "type": "function",
                                    "function": {
                                        "name": "rg",
                                        "arguments": json!({"pattern": "calc_discount", "path": "/codebase"}).to_string()
                                    }
                                },
                                {
                                    "id": "call_direct_read",
                                    "type": "function",
                                    "function": {
                                        "name": "readfile",
                                        "arguments": json!({"file": "/codebase/discount.rs", "start_line": 1, "end_line": 1}).to_string()
                                    }
                                }
                            ]
                        }
                    }]
                })
                .to_string(),
            },
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "<ANSWER><file path=\"/codebase/discount.rs\"><range>1-1</range></file></ANSWER>"
                        }
                    }]
                })
                .to_string(),
            },
        ]);

        let cfg = openai_cfg(&base, "qwen3.5-4b", None);
        let out = search_with_config(
            json!({
                "query": "where is calc_discount",
                "project_path": root.path(),
                "max_turns": 2
            }),
            &cfg,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();

        assert!(out.contains("discount.rs (L1-1)"), "{out}");
        assert!(out.contains("grep keywords: calc_discount"), "{out}");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let tool_msgs: Vec<&Value> = reqs[1].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .collect();
        assert_eq!(tool_msgs.len(), 2);
        assert_eq!(tool_msgs[0]["tool_call_id"], "call_direct_rg");
        assert!(
            tool_msgs[0]["content"]
                .as_str()
                .unwrap()
                .contains("/codebase/discount.rs:1:pub fn calc_discount")
        );
        assert_eq!(tool_msgs[1]["tool_call_id"], "call_direct_read");
        assert!(
            tool_msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains("1:pub fn calc_discount")
        );
    }

    #[tokio::test]
    async fn openai_final_turn_forces_answer_and_defaults_missing_path() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("cooldown.rs"),
            "pub fn check_cooldown() -> u64 { 429 }\n",
        )
        .unwrap();
        let (base, recorded) = spawn_mock_server(vec![
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_rg_nopath",
                                "type": "function",
                                "function": {
                                    "name": "rg",
                                    "arguments": json!({"pattern": "check_cooldown"}).to_string()
                                }
                            }]
                        }
                    }]
                })
                .to_string(),
            },
            MockResponse {
                status: 200,
                headers: vec![],
                body: json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_forced_answer",
                                "type": "function",
                                "function": {
                                    "name": "answer",
                                    "arguments": json!({
                                        "files": [{"path": "/codebase/cooldown.rs", "ranges": ["1-1"]}]
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                })
                .to_string(),
            },
        ]);

        let cfg = openai_cfg(&base, "qwen3.5-4b", None);
        let out = search_with_config(
            json!({
                "query": "where is cooldown checked",
                "project_path": root.path(),
                "max_turns": 1
            }),
            &cfg,
            Instant::now(),
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();

        assert!(out.contains("cooldown.rs (L1-1)"), "{out}");
        assert!(out.contains("grep keywords: check_cooldown"), "{out}");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        // Turn 1 had no `path`, defaulted to `/codebase`, and succeeded.
        let tool_content = reqs[1].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(tool_content.contains("/codebase/cooldown.rs:1:pub fn check_cooldown"));
        // Final turn (rounds == turns) narrowed tools to `answer` only and set forced tool_choice.
        assert_eq!(reqs[1].body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(reqs[1].body["tools"][0]["function"]["name"], "answer");
        assert_eq!(
            reqs[1].body["tool_choice"],
            json!({"type": "function", "function": {"name": "answer"}})
        );
    }
}
