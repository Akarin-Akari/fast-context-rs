use super::{
    ToolInvocation, TurnAction, answer_parameters, extract_answer_xml, http, parse_text_fallback,
    restricted_exec_parameters,
};
use crate::{
    config::AnthropicConfig,
    rpc::{RemoteError, trace},
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub struct AnthropicSession {
    config: AnthropicConfig,
    system: String,
    messages: Vec<Value>,
    tools: Value,
    answer_only_tools: Value,
    pending_answer_tool_ids: Vec<String>,
    text_fallback_tool: bool,
}

impl AnthropicSession {
    pub fn new(
        config: AnthropicConfig,
        system_prompt: String,
        user_prompt: String,
        max_commands: u64,
    ) -> Self {
        let answer_tool = json!({
            "name": "answer",
            "description": "Submit the final list of relevant files and inclusive line ranges.",
            "input_schema": answer_parameters()
        });
        let tools = json!([
            {
                "name": "restricted_exec",
                "description": "Execute read-only commands (rg, readfile, tree, ls, glob) in parallel inside /codebase.",
                "input_schema": restricted_exec_parameters(max_commands)
            },
            answer_tool.clone()
        ]);
        let answer_only_tools = json!([answer_tool]);
        Self {
            config,
            system: system_prompt,
            messages: vec![json!({
                "role": "user",
                "content": [{ "type": "text", "text": user_prompt }]
            })],
            tools,
            answer_only_tools,
            pending_answer_tool_ids: Vec::new(),
            text_fallback_tool: false,
        }
    }

    fn build_headers(&self) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if let Some(key) = &self.config.api_key
            && !key.is_empty()
        {
            headers.push(("x-api-key".into(), key.clone()));
        }
        headers.push((
            "anthropic-version".into(),
            self.config.anthropic_version.clone(),
        ));
        for (k, v) in &self.config.extra_headers {
            headers.push((k.clone(), v.clone()));
        }
        headers
    }

    /// Push blocks into a `user` turn while maintaining strict `user`/`assistant` alternation.
    fn push_user_blocks(&mut self, blocks: Vec<Value>) {
        if let Some(last) = self.messages.last_mut()
            && last.get("role").and_then(Value::as_str) == Some("user")
            && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            arr.extend(blocks);
            return;
        }
        self.messages.push(json!({
            "role": "user",
            "content": blocks
        }));
    }

    pub async fn next_turn(&mut self, timeout_ms: u64, force_answer: bool) -> Result<TurnAction> {
        self.pending_answer_tool_ids.clear();
        self.text_fallback_tool = false;
        let headers = self.build_headers();
        let mut secrets = Vec::new();
        if let Some(key) = self.config.api_key.as_deref() {
            secrets.push(key);
        }
        let resp = if force_answer {
            let forced = json!({
                "model": self.config.model,
                "system": self.system,
                "messages": self.messages,
                "tools": self.answer_only_tools,
                "tool_choice": { "type": "tool", "name": "answer" },
                "max_tokens": self.config.max_tokens,
                "temperature": self.config.temperature
            });
            match http::post_json(
                "Anthropic.Messages",
                &self.config.endpoint_url,
                &headers,
                &forced,
                timeout_ms,
                &secrets,
            )
            .await
            {
                Err(e)
                    if e.downcast_ref::<RemoteError>()
                        .is_some_and(|r| matches!(r.status, 400 | 422)) =>
                {
                    trace(
                        "anthropic: forced tool_choice rejected, retrying with answer-only tools",
                    );
                    let fallback = json!({
                        "model": self.config.model,
                        "system": self.system,
                        "messages": self.messages,
                        "tools": self.answer_only_tools,
                        "max_tokens": self.config.max_tokens,
                        "temperature": self.config.temperature
                    });
                    http::post_json(
                        "Anthropic.Messages",
                        &self.config.endpoint_url,
                        &headers,
                        &fallback,
                        timeout_ms,
                        &secrets,
                    )
                    .await?
                }
                other => other?,
            }
        } else {
            let payload = json!({
                "model": self.config.model,
                "system": self.system,
                "messages": self.messages,
                "tools": self.tools,
                "max_tokens": self.config.max_tokens,
                "temperature": self.config.temperature
            });
            http::post_json(
                "Anthropic.Messages",
                &self.config.endpoint_url,
                &headers,
                &payload,
                timeout_ms,
                &secrets,
            )
            .await?
        };

        let blocks = resp
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .context("Anthropic response missing content array")?;

        let mut text_parts = Vec::new();
        let mut invocations = Vec::new();
        for block in &blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str)
                        && !t.is_empty()
                    {
                        text_parts.push(t.to_owned());
                    }
                }
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("toolu_{}", Uuid::new_v4().simple()));
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let args = match block.get("input") {
                        Some(Value::Object(m)) => Value::Object(m.clone()),
                        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                            .ok()
                            .filter(Value::is_object)
                            .or_else(|| crate::agent::repair_arguments(&name, s))
                            .unwrap_or_else(|| json!({})),
                        _ => json!({}),
                    };
                    invocations.push(ToolInvocation { id, name, args });
                }
                _ => {}
            }
        }

        if !blocks.is_empty() {
            self.messages.push(json!({
                "role": "assistant",
                "content": blocks
            }));
        }

        if !invocations.is_empty() {
            if let Some(ans) = invocations
                .iter()
                .find(|c| c.name == "answer" && extract_answer_xml(&c.args).contains("<file "))
            {
                trace("anthropic: answer tool");
                return Ok(TurnAction::Answer(extract_answer_xml(&ans.args)));
            }
            if invocations.iter().all(|c| c.name == "answer")
                && let Some(ans) = invocations.first()
            {
                trace("anthropic: empty answer tool");
                self.pending_answer_tool_ids = invocations.iter().map(|c| c.id.clone()).collect();
                return Ok(TurnAction::Answer(extract_answer_xml(&ans.args)));
            }
            return Ok(TurnAction::ToolCalls(invocations));
        }

        let combined = text_parts.join("\n");
        let (action, used_text_tool_fallback) = parse_text_fallback(&combined);
        self.text_fallback_tool = used_text_tool_fallback;
        Ok(action)
    }

    pub fn push_tool_results(&mut self, results: Vec<(String, String)>) {
        if self.text_fallback_tool {
            let combined = results
                .into_iter()
                .map(|(_, out)| out)
                .collect::<Vec<_>>()
                .join("\n");
            self.push_user_notice(combined);
            self.text_fallback_tool = false;
            return;
        }
        let blocks = results
            .into_iter()
            .map(|(tool_use_id, content)| {
                json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": content
                })
            })
            .collect();
        self.push_user_blocks(blocks);
    }

    pub fn push_empty_answer_retry(&mut self, notice: String) {
        let ids = std::mem::take(&mut self.pending_answer_tool_ids);
        if !ids.is_empty() {
            let blocks = ids
                .into_iter()
                .map(|tool_use_id| {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": notice
                    })
                })
                .collect();
            self.push_user_blocks(blocks);
        } else {
            self.push_user_notice(notice);
        }
    }

    pub fn push_user_notice(&mut self, notice: String) {
        self.push_user_blocks(vec![json!({
            "type": "text",
            "text": notice
        })]);
    }

    /// Compact intermediate rounds while keeping strict `user` -> `assistant` -> `user` alternation.
    pub fn compact_history(&mut self) -> bool {
        let Some(last_assistant) = self
            .messages
            .iter()
            .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        else {
            return false;
        };
        if last_assistant <= 1 {
            return false;
        }
        self.messages.drain(1..last_assistant);
        if let Some(first_user) = self.messages.first_mut()
            && let Some(arr) = first_user.get_mut("content").and_then(Value::as_array_mut)
        {
            arr.push(json!({
                "type": "text",
                "text": "[Prior search rounds omitted to reduce payload. Provide your best answer based on available context.]"
            }));
        }
        true
    }

    pub fn history_text(&self) -> String {
        let mut parts = Vec::new();
        for msg in self.messages.iter().skip(1) {
            if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for block in arr {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        parts.push(t.to_owned());
                    } else if let Some(c) = block.get("content").and_then(Value::as_str) {
                        parts.push(c.to_owned());
                    } else if let Some(inp) = block.get("input") {
                        parts.push(inp.to_string());
                    }
                }
            }
        }
        parts.join("\n")
    }
}
