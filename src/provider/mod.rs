pub mod anthropic;
pub mod http;
pub mod openai;
pub mod windsurf;

use crate::config::{AppConfig, ProviderConfig, ProviderKind};
use anyhow::Result;
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub struct PromptVars {
    pub max_turns: u64,
    pub max_commands: u64,
    pub max_results: u64,
}

#[derive(Debug, Clone)]
pub struct ToolInvocation {
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug)]
pub enum TurnAction {
    ToolCalls(Vec<ToolInvocation>),
    Answer(String),
    Unstructured(String),
}

pub enum Session {
    Windsurf(windsurf::WindsurfSession),
    OpenAi(openai::OpenAiSession),
    Anthropic(anthropic::AnthropicSession),
}

impl Session {
    pub async fn init(config: &AppConfig, vars: &PromptVars, user_prompt: String) -> Result<Self> {
        match &config.provider {
            ProviderConfig::Windsurf { .. } => {
                let sys = build_windsurf_system_prompt(vars);
                let session =
                    windsurf::WindsurfSession::init(sys, user_prompt, vars.max_commands).await?;
                Ok(Self::Windsurf(session))
            }
            ProviderConfig::OpenAi(cfg) => {
                let sys = build_standard_system_prompt(vars);
                Ok(Self::OpenAi(openai::OpenAiSession::new(
                    cfg.clone(),
                    sys,
                    user_prompt,
                    vars.max_commands,
                )))
            }
            ProviderConfig::Anthropic(cfg) => {
                let sys = build_standard_system_prompt(vars);
                Ok(Self::Anthropic(anthropic::AnthropicSession::new(
                    cfg.clone(),
                    sys,
                    user_prompt,
                    vars.max_commands,
                )))
            }
        }
    }

    pub fn kind(&self) -> ProviderKind {
        match self {
            Self::Windsurf(_) => ProviderKind::Windsurf,
            Self::OpenAi(_) => ProviderKind::OpenAi,
            Self::Anthropic(_) => ProviderKind::Anthropic,
        }
    }

    pub async fn next_turn(&mut self, timeout_ms: u64, force_answer: bool) -> Result<TurnAction> {
        match self {
            Self::Windsurf(s) => s.next_turn(timeout_ms).await,
            Self::OpenAi(s) => s.next_turn(timeout_ms, force_answer).await,
            Self::Anthropic(s) => s.next_turn(timeout_ms, force_answer).await,
        }
    }

    pub fn push_tool_results(&mut self, results: Vec<(String, String)>) {
        match self {
            Self::Windsurf(s) => s.push_tool_results(results),
            Self::OpenAi(s) => s.push_tool_results(results),
            Self::Anthropic(s) => s.push_tool_results(results),
        }
    }

    pub fn push_empty_answer_retry(&mut self, notice: String) {
        match self {
            Self::Windsurf(s) => s.push_user_notice(notice),
            Self::OpenAi(s) => s.push_empty_answer_retry(notice),
            Self::Anthropic(s) => s.push_empty_answer_retry(notice),
        }
    }

    pub fn push_user_notice(&mut self, notice: String) {
        match self {
            Self::Windsurf(s) => s.push_user_notice(notice),
            Self::OpenAi(s) => s.push_user_notice(notice),
            Self::Anthropic(s) => s.push_user_notice(notice),
        }
    }

    pub fn compact_history(&mut self) -> bool {
        match self {
            Self::Windsurf(s) => s.compact_history(),
            Self::OpenAi(s) => s.compact_history(),
            Self::Anthropic(s) => s.compact_history(),
        }
    }

    pub fn history_text(&self) -> String {
        match self {
            Self::Windsurf(s) => s.history_text(),
            Self::OpenAi(s) => s.history_text(),
            Self::Anthropic(s) => s.history_text(),
        }
    }
}

pub fn build_windsurf_system_prompt(vars: &PromptVars) -> String {
    include_str!("../../assets/prompt.txt")
        .replace("{max_turns}", &vars.max_turns.to_string())
        .replace("{max_commands}", &vars.max_commands.to_string())
        .replace("{max_results}", &vars.max_results.to_string())
}

pub fn build_standard_system_prompt(vars: &PromptVars) -> String {
    let base = build_windsurf_system_prompt(vars);
    let marker_start = "- Example restricted_exec usage:";
    let marker_end = "- You have at most ";
    let replacement = format!(
        "- Call the `restricted_exec` tool using standard function/tool calling with a `commands` array containing up to {} commands (each object having a `type` of `rg`, `readfile`, `tree`, `ls`, or `glob`).\n\
         - When you have gathered enough evidence, call the `answer` tool with either the XML string in `answer` or the structured `files` array.\n",
        vars.max_commands
    );
    if let Some(s) = base.find(marker_start)
        && let Some(rel_e) = base[s..].find(marker_end)
    {
        let mut out = String::with_capacity(base.len());
        out.push_str(&base[..s]);
        out.push_str(&replacement);
        out.push_str(&base[s + rel_e..]);
        return out;
    }
    base
}

/// Flat JSON Schema (no `oneOf` / `const`) for `restricted_exec`, compatible with
/// OpenAI, Anthropic, DeepSeek, Qwen, Gemini OpenAI-compat, Ollama, llama.cpp, and vLLM.
pub fn restricted_exec_parameters(max_commands: u64) -> Value {
    json!({
        "type": "object",
        "properties": {
            "commands": {
                "type": "array",
                "description": format!("Up to {max_commands} read-only commands to run in parallel inside /codebase."),
                "items": {
                    "type": "object",
                    "properties": {
                        "type": {
                            "type": "string",
                            "enum": ["rg", "readfile", "tree", "ls", "glob"],
                            "description": "Command type."
                        },
                        "pattern": {
                            "type": "string",
                            "description": "Regex pattern (for rg) or glob pattern (for glob)."
                        },
                        "path": {
                            "type": "string",
                            "description": "Directory or file path under /codebase (for rg, tree, ls, glob)."
                        },
                        "file": {
                            "type": "string",
                            "description": "File path under /codebase (for readfile)."
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "1-indexed start line (for readfile)."
                        },
                        "end_line": {
                            "type": "integer",
                            "description": "1-indexed inclusive end line (for readfile)."
                        },
                        "levels": {
                            "type": "integer",
                            "description": "Maximum directory depth (for tree)."
                        },
                        "include": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Glob patterns to include (for rg)."
                        },
                        "exclude": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Glob patterns to exclude (for rg)."
                        },
                        "long_format": {
                            "type": "boolean",
                            "description": "Detailed listing (for ls)."
                        },
                        "all": {
                            "type": "boolean",
                            "description": "Include hidden files (for ls)."
                        },
                        "type_filter": {
                            "type": "string",
                            "enum": ["file", "directory", "all"],
                            "description": "Entry type filter (for glob)."
                        },
                        "case_sensitive": {
                            "type": "boolean",
                            "description": "Case-sensitive regex search (for rg)."
                        }
                    },
                    "required": ["type"]
                }
            }
        },
        "required": ["commands"]
    })
}

pub fn answer_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "answer": {
                "type": "string",
                "description": "Final answer in <ANSWER><file path=\"/codebase/...\"><range>start-end</range></file></ANSWER> XML format."
            },
            "files": {
                "type": "array",
                "description": "Alternative structured list of relevant files and inclusive line ranges.",
                "items": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File path under /codebase."
                        },
                        "ranges": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Inclusive line ranges formatted as \"start-end\", e.g. \"10-40\"."
                        }
                    },
                    "required": ["path"]
                }
            }
        }
    })
}

fn apply_default_path(mut cmd: Value) -> Value {
    let Some(obj) = cmd.as_object_mut() else {
        return cmd;
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or_else(|| {
        if obj.get("file").is_some_and(Value::is_string) {
            "readfile"
        } else if obj.get("pattern").is_some_and(Value::is_string) {
            "rg"
        } else {
            ""
        }
    });
    if matches!(kind, "rg" | "tree" | "ls" | "glob") {
        let missing_path = obj
            .get("path")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty());
        if missing_path {
            obj.insert("path".into(), Value::String("/codebase".into()));
        }
    }
    cmd
}

pub fn is_direct_subcommand(name: &str) -> bool {
    matches!(name, "rg" | "readfile" | "tree" | "ls" | "glob")
}

/// Wrap a direct sub-command tool call (e.g. `name = "readfile"`, `args = {"file": "..."}`)
/// into the `{ "command1": { "type": "readfile", ... } }` map expected by `Tools::batch_observed`.
pub fn wrap_direct_subcommand(name: &str, args: &Value) -> Value {
    let mut cmd = args.as_object().cloned().unwrap_or_default();
    cmd.entry("type".to_owned())
        .or_insert_with(|| Value::String(name.to_owned()));
    let mut out = Map::new();
    out.insert(
        "command1".to_owned(),
        apply_default_path(Value::Object(cmd)),
    );
    Value::Object(out)
}

/// Normalize `restricted_exec` arguments from either `{ "commands": [...] }`,
/// `{ "command1": {...}, ... }`, or a bare single command object into the
/// `{ "command1": {...}, ... }` map expected by `Tools::batch_observed`.
pub fn normalize_exec_args(args: &Value, max_commands: u64) -> Value {
    let limit = max_commands.clamp(1, 20) as usize;
    let Some(obj) = args.as_object() else {
        return args.clone();
    };
    if let Some(arr) = obj.get("commands").and_then(Value::as_array) {
        let mut out = Map::new();
        for (idx, cmd) in arr.iter().take(limit).enumerate() {
            out.insert(
                format!("command{}", idx + 1),
                apply_default_path(cmd.clone()),
            );
        }
        return Value::Object(out);
    }
    if obj.keys().any(|k| k.starts_with("command")) {
        let mut entries: Vec<(&String, &Value)> = obj
            .iter()
            .filter(|(k, _)| k.starts_with("command"))
            .collect();
        entries.sort_by_key(|(k, _)| {
            k.strip_prefix("command")
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(u32::MAX)
        });
        let mut out = Map::new();
        for (k, v) in entries.into_iter().take(limit) {
            out.insert(k.clone(), apply_default_path(v.clone()));
        }
        return Value::Object(out);
    }
    if obj.get("type").is_some_and(Value::is_string)
        || obj.get("file").is_some_and(Value::is_string)
        || obj.get("pattern").is_some_and(Value::is_string)
    {
        let mut out = Map::new();
        out.insert(
            "command1".into(),
            apply_default_path(Value::Object(obj.clone())),
        );
        return Value::Object(out);
    }
    args.clone()
}

fn parse_range_spec(item: &Value) -> Option<(u64, u64)> {
    if let Some(s) = item.as_str() {
        let clean = s.trim().trim_start_matches(['L', 'l']);
        if let Some((a, b)) = clean.split_once('-') {
            let start = a
                .trim()
                .trim_start_matches(['L', 'l'])
                .parse::<u64>()
                .ok()?;
            let end = b
                .trim()
                .trim_start_matches(['L', 'l'])
                .parse::<u64>()
                .ok()?;
            if start > 0 && end >= start {
                return Some((start, end));
            }
        } else if let Ok(line) = clean.parse::<u64>()
            && line > 0
        {
            return Some((line, line));
        }
        return None;
    }
    if let Some(obj) = item.as_object() {
        let start = obj
            .get("start_line")
            .or_else(|| obj.get("start"))
            .and_then(Value::as_u64)?;
        let end = obj
            .get("end_line")
            .or_else(|| obj.get("end"))
            .and_then(Value::as_u64)
            .unwrap_or(start);
        if start > 0 && end >= start {
            return Some((start, end));
        }
    }
    None
}

/// Extract XML answer from `answer` tool arguments. Supports both raw XML in `answer`
/// and structured `files: [{ path, ranges }]` payloads.
pub fn extract_answer_xml(args: &Value) -> String {
    if let Some(xml) = args.get("answer").and_then(Value::as_str)
        && xml.contains("<file ")
    {
        return xml.to_owned();
    }
    if let Some(files) = args.get("files").and_then(Value::as_array) {
        let mut xml = String::from("<ANSWER>");
        for entry in files {
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            let escaped = path.replace('"', "&quot;");
            xml.push_str(&format!("<file path=\"{escaped}\">"));
            if let Some(ranges) = entry.get("ranges").and_then(Value::as_array) {
                for r in ranges {
                    if let Some((a, b)) = parse_range_spec(r) {
                        xml.push_str(&format!("<range>{a}-{b}</range>"));
                    }
                }
            }
            xml.push_str("</file>");
        }
        xml.push_str("</ANSWER>");
        return xml;
    }
    args.get("answer")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Parse plain-text model output when no structured tool call was returned:
/// recognizes `<ANSWER>...</ANSWER>` / `<file path=...>` as an Answer,
/// or legacy `[TOOL_CALLS]name[ARGS]...` as a fallback tool invocation.
pub fn parse_text_fallback(text: &str) -> (TurnAction, bool) {
    if let Some((_, name, args)) = crate::agent::parse_tool_call(text) {
        if name == "answer" {
            return (TurnAction::Answer(extract_answer_xml(&args)), false);
        }
        return (
            TurnAction::ToolCalls(vec![ToolInvocation {
                id: Uuid::new_v4().to_string(),
                name: name.to_owned(),
                args,
            }]),
            true,
        );
    }
    if text.contains("<ANSWER>") || text.contains("<file ") {
        return (TurnAction::Answer(text.to_owned()), false);
    }
    (TurnAction::Unstructured(text.to_owned()), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_exec_arg_shapes() {
        let from_arr = normalize_exec_args(
            &json!({
                "commands": [
                    {"type": "rg", "pattern": "foo", "path": "/codebase"},
                    {"type": "readfile", "file": "/codebase/a.rs", "start_line": 1, "end_line": 10}
                ]
            }),
            8,
        );
        assert_eq!(from_arr["command1"]["type"], "rg");
        assert_eq!(from_arr["command2"]["type"], "readfile");

        let from_single = normalize_exec_args(&json!({"type": "ls", "path": "/codebase"}), 8);
        assert_eq!(from_single["command1"]["type"], "ls");

        assert!(is_direct_subcommand("readfile"));
        assert!(is_direct_subcommand("rg"));
        assert!(!is_direct_subcommand("unknown"));
        let wrapped = wrap_direct_subcommand("readfile", &json!({"file": "/codebase/a.rs"}));
        assert_eq!(wrapped["command1"]["type"], "readfile");
        assert_eq!(wrapped["command1"]["file"], "/codebase/a.rs");
        assert!(wrapped["command1"].get("path").is_none());

        let missing_path_rg = wrap_direct_subcommand("rg", &json!({"pattern": "retry_after"}));
        assert_eq!(missing_path_rg["command1"]["path"], "/codebase");

        let missing_path_batch = normalize_exec_args(
            &json!({
                "commands": [
                    {"type": "rg", "pattern": "foo"},
                    {"type": "tree", "path": ""},
                    {"type": "ls"},
                    {"type": "glob", "pattern": "*.rs"}
                ]
            }),
            8,
        );
        for i in 1..=4 {
            assert_eq!(
                missing_path_batch[format!("command{i}")]["path"],
                "/codebase"
            );
        }
    }

    #[test]
    fn extracts_structured_files_into_xml() {
        let xml = extract_answer_xml(&json!({
            "files": [
                {"path": "/codebase/src/lib.rs", "ranges": ["L1-4", "10-20", {"start": 30, "end": 40}]}
            ]
        }));
        assert_eq!(
            xml,
            r#"<ANSWER><file path="/codebase/src/lib.rs"><range>1-4</range><range>10-20</range><range>30-40</range></file></ANSWER>"#
        );
    }
}
