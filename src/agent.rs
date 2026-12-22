use crate::rpc;
use anyhow::{Context, Result, ensure};
use fast_context_mcp_rs::*;
use regex::Regex;
use serde_json::Value;
use std::{env, path::PathBuf};
use uuid::Uuid;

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
fn message(role: u32, content: String) -> ChatMessage {
    ChatMessage {
        role,
        content,
        ..Default::default()
    }
}
fn definitions(n: u64) -> String {
    let mut tools: Value = serde_json::from_str(include_str!("../assets/commands.json")).unwrap();
    let properties = &mut tools[0]["function"]["parameters"]["properties"];
    for i in 2..=n {
        let mut command = properties["command1"].clone();
        command["description"] = command["description"]
            .as_str()
            .unwrap()
            .replace("Command 1", &format!("Command {i}"))
            .into();
        properties[format!("command{i}")] = command;
    }
    tools.to_string()
}
fn parse(text: &str) -> Option<(&str, &str, Value)> {
    let (thinking, call) = text.split_once("[TOOL_CALLS]")?;
    let (name, raw) = call.split_once("[ARGS]")?;
    let raw = raw.trim_start();
    let args = serde_json::Deserializer::from_str(raw)
        .into_iter::<Value>()
        .next()?
        .ok()
        .or_else(|| {
            let end = raw.rfind('}')?;
            let cleaned = raw[..=end].replace(",}", "}").replace(",]", "]");
            serde_json::from_str(&cleaned).ok()
        })?;
    Some((thinking.trim(), name.trim(), args))
}
fn format_files(t: &Tools, xml: &str, max: u64) -> String {
    let file = Regex::new(r#"(?s)<file\s+path=["']([^"']+)["']>(.*?)</file>"#).unwrap();
    let range = Regex::new(r"<range>(\d+)-(\d+)</range>").unwrap();
    let mut rows = vec![];
    for m in file.captures_iter(xml) {
        let Some(path) = t.answer_path(&m[1]) else {
            continue;
        };
        let spans = range
            .captures_iter(&m[2])
            .map(|r| format!("L{}-{}", &r[1], &r[2]))
            .collect::<Vec<_>>()
            .join(", ");
        rows.push(format!("{} ({spans})", path.display()));
        if rows.len() >= max as usize {
            break;
        }
    }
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
use std::time::{Duration, Instant};
fn perf(stage: &str, start: Instant) {
    if env::var("FC_PERF").as_deref() == Ok("1") {
        eprintln!(
            "[perf] {stage} {:.2}ms",
            start.elapsed().as_secs_f64() * 1000.
        );
    }
}
pub async fn search(a: Value) -> Result<String> {
    let start = Instant::now();
    let budget = Duration::from_millis(env_num("FC_TOTAL_TIMEOUT_MS", 90000, 1000, 600000));
    let result = tokio::time::timeout(budget, search_inner(a, start, budget)).await;
    perf("total", start);
    result.context("search time budget exhausted")?
}
async fn search_inner(a: Value, start: Instant, budget: Duration) -> Result<String> {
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
    let root = match a
        .get("project_path")
        .map(|v| v.as_str().context("invalid project_path"))
        .transpose()?
        .unwrap_or("")
    {
        "" => env::current_dir()?,
        s => PathBuf::from(s),
    };
    let enabled = crate::cache::enabled();
    let (tools, map, d, stamp) = tokio::task::spawn_blocking(move || -> Result<_> {
        let timer = Instant::now();
        let t = Tools::new(&root)?.with_exclusions(&exclude);
        let (map, d) = t.repo_map(depth, &[])?;
        perf("repo_map", timer);
        let timer = Instant::now();
        let stamp = enabled.then(|| t.fingerprint()).flatten();
        perf("fingerprint", timer);
        Ok((t, map, d, stamp))
    })
    .await??;
    let key = stamp.map(|s| (s, a.to_string()));
    if let Some(k) = &key
        && let Some(hit) = crate::cache::lookup(k)
    {
        return Ok(hit);
    }
    let kb = (map.len() as f64 / 1024. * 10.).round() / 10.;
    let prompt = include_str!("../assets/prompt.txt")
        .replace("{max_turns}", &turns.to_string())
        .replace("{max_commands}", &commands.to_string())
        .replace("{max_results}", &max.to_string());
    let user = format!(
        "Problem Statement: {query}\n\nRepo Map (tree -L {d} /codebase):\n\x60\x60\x60text\n{map}\n\x60\x60\x60"
    );
    let timer = Instant::now();
    let mut req = StreamRequest {
        metadata: rpc::login().await?,
        messages: vec![message(5, prompt), message(1, user)],
        tools: definitions(commands),
    };
    perf("login", timer);
    let mut patterns = Vec::<String>::new();
    let mut answer = String::new();
    let mut rounds = 0;
    let mut extra = 0;
    let mut retried_empty = false;
    while rounds <= turns {
        let timer = Instant::now();
        let text = match rpc::stream(&mut req,timeout).await {
            Err(e) if req.messages.len()>4 && (e.to_string().contains("413") || e.downcast_ref::<reqwest::Error>().is_some_and(|r|r.is_timeout()))=>{
                let end=req.messages.len()-2;
                req.messages.splice(2..end,[message(1,"[Prior search rounds omitted to reduce payload. Provide your best answer based on available context.]".into())]);
                rpc::stream(&mut req,timeout).await?
            },
            other=>other?
        }.replace("</s>", "");
        perf("rpc", timer);
        let Some((thinking, name, args)) = parse(&text) else {
            rpc::trace("unstructured response");
            answer = text;
            break;
        };
        if name == "answer" {
            rpc::trace("answer");
            answer = args["answer"].as_str().unwrap_or_default().into();
            if !answer.contains("<file ")
                && !retried_empty
                && rounds < turns
                && start.elapsed() < budget * 2 / 3
            {
                retried_empty = true;
                answer.clear();
                rounds += 1;
                req.messages.push(message(1,"No files were returned. Try an alternative search using file names, glob or narrower directories before answering.".into()));
                continue;
            }
            break;
        }
        ensure!(name == "restricted_exec", "unsupported remote tool");
        let obj = args.as_object().context("malformed command")?;
        let mut valid = 0;
        for (k, v) in obj {
            if !k.starts_with("command") {
                continue;
            }
            if v["type"].is_string() {
                valid += 1
            }
            if v["type"] == "rg"
                && let Some(p) = v["pattern"].as_str()
                && !patterns.iter().any(|s| s == p)
            {
                patterns.push(p.into())
            }
        }
        rpc::trace(&format!("restricted_exec: {valid} commands"));
        let id = Uuid::new_v4().to_string();
        let timer = Instant::now();
        let results = tools.batch(&args).await;
        perf("local_batch", timer);
        req.messages.push(ChatMessage {
            call: Some(ToolCall {
                id: id.clone(),
                name: name.into(),
                arguments: args.to_string(),
            }),
            ..message(2, thinking.into())
        });
        req.messages.push(ChatMessage {
            reference: Some(id),
            ..message(4, results)
        });
        // Reserve the final RPC when another exploration round risks the deadline.
        if rounds < turns
            && budget.saturating_sub(start.elapsed())
                <= Duration::from_millis(timeout).min(budget / 3)
        {
            rounds = turns;
        } else if valid == 0 && extra < 2 {
            extra += 1;
            continue;
        } else {
            rounds += 1;
        }
        if rounds == turns {
            req.messages
                .push(message(1, include_str!("../assets/final.txt").into()))
        }
    }
    let mut out = tokio::task::spawn_blocking(move || format_files(&tools, &answer, max)).await?;
    if !patterns.is_empty() {
        out.push_str(&format!("\n\ngrep keywords: {}", patterns.join(", ")))
    }
    out.push_str(&format!("\n\n[config] tree_depth={d}, tree_size={kb}KB, max_turns={turns}, max_results={max}, timeout_ms={timeout}"));
    if let Some(key) = key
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
        let (thought,tool,args)=parse(r#"plan[TOOL_CALLS]restricted_exec[ARGS]{"command1":{"type":"rg","pattern":"[{}]"}}trailing"#).unwrap();
        assert_eq!(thought, "plan");
        assert_eq!(tool, "restricted_exec");
        assert_eq!(args["command1"]["pattern"], "[{}]");
        assert!(parse("missing").is_none());
    }
    #[test]
    fn command_schema() {
        let v: Value = serde_json::from_str(&definitions(8)).unwrap();
        let props = &v[0]["function"]["parameters"]["properties"];
        assert_eq!(props.as_object().unwrap().len(), 8);
        assert_eq!(props["command8"]["oneOf"].as_array().unwrap().len(), 5);
    }
    #[test]
    fn valid_files_only() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "test").unwrap();
        let t = Tools::new(tmp.path()).unwrap();
        let s = format_files(
            &t,
            r#"<file path="/codebase/a.rs"><range>1-2</range></file><file path="../private"></file>"#,
            5,
        );
        assert!(s.contains("a.rs (L1-2)"));
        assert!(!s.contains("private"));
    }
}
