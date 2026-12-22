// Mirrors response-repair.mjs. Only a named restricted_exec may execute commands.
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

fn json_prefix(raw: &str) -> Option<Value> {
    serde_json::Deserializer::from_str(raw)
        .into_iter::<Value>()
        .next()?
        .ok()
}

fn repaired(raw: &str) -> Option<Value> {
    if let Some(v) = json_prefix(raw) {
        return Some(v);
    }
    // Consume quoted strings whole so regexes and embedded JSON stay intact.
    static FIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""(?:\\.|[^"\\])*"|([,{]\s*)([A-Za-z_$][\w$-]*)"?\s*:|,\s*([}\]])"#).unwrap()
    });
    let fixed = FIX.replace_all(raw, |c: &regex::Captures<'_>| {
        if let Some(k) = c.get(2) {
            format!("{}\"{}\":", &c[1], k.as_str())
        } else {
            c.get(3)
                .unwrap_or_else(|| c.get(0).unwrap())
                .as_str()
                .to_owned()
        }
    });
    json_prefix(&fixed)
}

pub(super) fn arguments(name: &str, raw: &str) -> Option<Value> {
    if let Some(v) = repaired(raw).filter(Value::is_object) {
        return Some(v);
    }
    if name != "restricted_exec" || !raw.starts_with('{') {
        return None;
    }
    let commands = commands(raw);
    (!commands.is_empty()).then_some(Value::Object(commands))
}

fn commands(raw: &str) -> serde_json::Map<String, Value> {
    static KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"["']?(command[0-9]+)["']?\s*:\s*\{"#).unwrap());
    static FILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"["']?\bfile["']?\s*:\s*["'](/codebase/[^"'\r\n,}]+)["']"#).unwrap()
    });
    static LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"["']?(start_line|end_line)["']?\s*:\s*(\d+)"#).unwrap());
    let mut out = serde_json::Map::new();
    for c in KEY.captures_iter(raw).take(20) {
        let start = c.get(0).unwrap().end() - 1;
        let end = raw.floor_char_boundary((start + 65536).min(raw.len()));
        if let Some(v) = repaired(&raw[start..end])
            && v["type"].is_string()
            && !out.values().any(|old| old == &v)
        {
            out.insert(c[1].to_string(), v);
        }
    }
    for c in FILE.captures_iter(raw).take(20) {
        if out.len() >= 20 {
            break;
        }
        let m = c.get(0).unwrap();
        let lo = raw.ceil_char_boundary(m.start().saturating_sub(240));
        let hi = raw.floor_char_boundary((m.end() + 240).min(raw.len()));
        let left = raw[lo..m.start()].rsplit(['{', '}']).next().unwrap();
        let right = raw[m.end()..hi].split(['{', '}']).next().unwrap();
        let mut v = json!({"type":"readfile","file":c[1].replace("\\/","/")});
        for cap in LINE.captures_iter(left).chain(LINE.captures_iter(right)) {
            if let Ok(n) = cap[2].parse::<u64>()
                && n > 0
            {
                v[&cap[1]] = n.into();
            }
        }
        if !out.values().any(|old| old == &v) {
            let k = (1..=20)
                .map(|i| format!("command{i}"))
                .find(|k| !out.contains_key(k))
                .unwrap();
            out.insert(k, v);
        }
    }
    out
}

pub(super) fn loose(raw: &str, patterns: &mut Vec<String>) -> Vec<(String, Option<(u64, u64)>)> {
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"/codebase/[\p{L}\p{N}_@+.,()\[\]{} !#$%&'=/\-]+\.[a-zA-Z0-9]{1,16}"#).unwrap()
    });
    static PAT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"["']?\bpattern["']?\s*:\s*["']([^"'\r\n]+)["']"#).unwrap());
    let mut paths = vec![];
    for cmd in commands(raw).values() {
        if cmd["type"] == "readfile"
            && let Some(file) = cmd["file"].as_str()
        {
            paths.push((
                file.to_owned(),
                cmd["start_line"].as_u64().zip(cmd["end_line"].as_u64()),
            ));
        }
    }
    for m in PATH.find_iter(raw).take(60) {
        for part in m.as_str().split("/codebase/").skip(1) {
            if let Some((stem, ext)) = part.rsplit_once('.') {
                let ext = ext
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .next()
                    .unwrap();
                paths.push((format!("/codebase/{stem}.{ext}"), None));
            }
        }
    }
    for c in PAT.captures_iter(raw).take(20) {
        if !patterns.iter().any(|p| p == &c[1]) {
            patterns.push(c[1].into());
        }
    }
    paths
}
