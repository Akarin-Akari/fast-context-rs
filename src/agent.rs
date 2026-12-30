mod evidence;
mod repair;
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
    let args = repair::arguments(name.trim(), raw)?;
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
    render(rows)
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
    let budget = env::var("FC_TOTAL_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(|n| Duration::from_millis(n.clamp(1000, 600000)));
    let result = search_inner(a, start, budget, rpc::login(), rpc::stream).await;
    perf("total", start);
    result.map_err(diagnostic)
}
fn diagnostic(err: anyhow::Error) -> anyhow::Error {
    let message = format!("{err:#}");
    let (code, hint) = if let Some(remote) = err.downcast_ref::<rpc::RemoteError>() {
        remote.diagnostic()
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
        ("NETWORK_ERROR", "Check connectivity to Windsurf.")
    } else {
        return err;
    };
    anyhow::anyhow!("{message}\n\n[diagnostic] error_type={code}\n[hint] {hint}")
}

async fn search_inner(
    a: Value,
    start: Instant,
    budget: Option<Duration>,
    login: impl Future<Output = Result<Metadata>>,
    mut stream: impl AsyncFnMut(&mut StreamRequest, u64) -> Result<String>,
) -> Result<String> {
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
    let exclude_note = if exclude.is_empty() {
        String::new()
    } else {
        format!(", exclude_paths=[{}]", exclude.join(", "))
    };
    let mut normalized_exclude = exclude.clone();
    normalized_exclude.sort();
    normalized_exclude.dedup();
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
                env::var("WS_MODEL").ok()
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
    let prompt = include_str!("../assets/prompt.txt")
        .replace("{max_turns}", &turns.to_string())
        .replace("{max_commands}", &commands.to_string())
        .replace("{max_results}", &max.to_string());
    let user = format!(
        "Problem Statement: {query}\n\nRepo Map (tree -L {d} /codebase):\n\x60\x60\x60text\n{map}\n\x60\x60\x60"
    );
    let timer = Instant::now();
    let mut req = StreamRequest {
        metadata: login.await?,
        messages: vec![message(5, prompt), message(1, user)],
        tools: definitions(commands),
    };
    perf("login", timer);
    let mut patterns = Vec::<String>::new();
    let mut answer = String::new();
    let mut evidence = evidence::Evidence::default();
    let mut rounds = 0;
    let mut extra = 0;
    let mut retried_empty = false;
    let retry_empty_enabled = matches!(
        env::var("FC_RETRY_EMPTY")
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "on" | "yes"
    );
    let mut stream_err: Option<anyhow::Error> = None;
    while rounds <= turns {
        let timer = Instant::now();
        let remaining = budget.map(|b| b.saturating_sub(start.elapsed()));
        if remaining.is_some_and(|r| r.is_zero()) {
            stream_err = Some(anyhow::anyhow!("TIMEOUT: search time budget exhausted"));
            break;
        }
        let call_fut = async {
            match stream(&mut req, timeout).await {
                Err(e)
                    if req.messages.len() > 4
                        && (e
                            .downcast_ref::<rpc::RemoteError>()
                            .is_some_and(|e| e.status == 413)
                            || e.downcast_ref::<reqwest::Error>()
                                .is_some_and(|r| r.is_timeout())) =>
                {
                    let end = req.messages.len() - 2;
                    req.messages.splice(2..end, [message(
                        1,
                        "[Prior search rounds omitted to reduce payload. Provide your best answer based on available context.]".into(),
                    )]);
                    stream(&mut req, timeout).await
                }
                other => other,
            }
        };
        let text = match remaining {
            Some(rem) => match tokio::time::timeout(rem, call_fut).await {
                Ok(Ok(s)) => s.replace("</s>", ""),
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
                Ok(s) => s.replace("</s>", ""),
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            },
        };
        perf("rpc", timer);
        let Some((thinking, name, args)) = parse(&text) else {
            rpc::trace("unstructured response");
            answer = text;
            break;
        };
        if name == "answer" {
            rpc::trace("answer");
            answer = args["answer"].as_str().unwrap_or_default().into();
            let within_retry_budget =
                budget.is_none_or(|b| start.elapsed() < b * 2 / 3);
            if retry_empty_enabled
                && !answer.contains("<file ")
                && !retried_empty
                && rounds < turns
                && within_retry_budget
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
        let results = tools
            .batch_observed(&args, |cmd, text| evidence.record(cmd, text))
            .await;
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
            req.messages
                .push(message(1, include_str!("../assets/final.txt").into()))
        }
    }
    let history = req
        .messages
        .iter()
        .skip(2)
        .flat_map(|m| {
            [
                Some(m.content.as_str()),
                m.call.as_ref().map(|c| c.arguments.as_str()),
            ]
        })
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    let (mut out, mut patterns, salvaged) = tokio::task::spawn_blocking(move || {
        let normal = format_files(&tools, &answer, max);
        if !normal.starts_with("Found ")
            && let Some(recovered) =
                evidence.recover_with_history(&tools, &answer, &history, &mut patterns, max)
        {
            return (recovered, patterns, true);
        }
        (normal, patterns, false)
    })
    .await?;
    if let Some(err) = stream_err {
        if !salvaged {
            return Err(err);
        }
    }
    patterns.retain(|p| p.encode_utf16().count() >= 3);
    if !patterns.is_empty() {
        if out == "No relevant files found." {
            out = "No files found.".into();
        }
        out.push_str(&format!("\n\ngrep keywords: {}", patterns.join(", ")))
    }
    out.push_str(&format!("\n\n[config] tree_depth={d}, tree_size={kb}KB, max_turns={turns}, max_results={max}, timeout_ms={timeout}{exclude_note}"));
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

#[test]
fn node_response_repair() {
    let data: Value = serde_json::from_str(include_str!("../tests/fixtures/repair.json")).unwrap();
    for row in data["calls"].as_array().unwrap() {
        let actual = parse(row[0].as_str().unwrap());
        assert_eq!(serde_json::json!(actual), row[1], "{}", row[0]);
    }
}

#[cfg(test)]
mod replay {
    use super::*;
    use serde_json::json;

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
        let result = search_inner(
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
        }
        let ok=run(r#"[TOOL_CALLS]answer[ARGS]{"answer":"<file path='/codebase/other.py'><range>1-1</range></file>"}"#,q).await;
        assert!(ok.contains("other.py (L1-1)") && !ok.contains("salvaged_response"));
        assert!(!ok.contains("orchestrator.py"));
    }
}
