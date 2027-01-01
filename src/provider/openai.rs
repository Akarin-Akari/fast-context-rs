use super::{
    ToolInvocation, TurnAction, answer_parameters, extract_answer_xml, http, parse_text_fallback,
    restricted_exec_parameters,
};
use crate::{
    config::OpenAiConfig,
    rpc::{RemoteError, trace},
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub struct OpenAiSession {
    config: OpenAiConfig,
    messages: Vec<Value>,
    tools: Value,
    answer_only_tools: Value,
    pending_answer_tool_ids: Vec<String>,
    text_fallback_tool: bool,
}

impl OpenAiSession {
    pub fn new(
        config: OpenAiConfig,
        system_prompt: String,
        user_prompt: String,
        max_commands: u64,
    ) -> Self {
        let answer_tool = json!({
            "type": "function",
            "function": {
                "name": "answer",
                "description": "Submit the final list of relevant files and inclusive line ranges.",
                "parameters": answer_parameters()
            }
        });
        let tools = json!([
            {
                "type": "function",
                "function": {
                    "name": "restricted_exec",
                    "description": "Execute read-only commands (rg, readfile, tree, ls, glob) in parallel inside /codebase.",
                    "parameters": restricted_exec_parameters(max_commands)
                }
            },
            answer_tool.clone()
        ]);
        let answer_only_tools = json!([answer_tool]);
        Self {
            config,
            messages: vec![
                json!({ "role": "system", "content": system_prompt }),
                json!({ "role": "user", "content": user_prompt }),
            ],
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
            headers.push(("Authorization".into(), format!("Bearer {key}")));
        }
        for (k, v) in &self.config.extra_headers {
            headers.push((k.clone(), v.clone()));
        }
        headers
    }

    fn extract_content_text(message: &Value) -> String {
        match message.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    fn parse_call_args(name: &str, raw: Option<&Value>) -> Value {
        match raw {
            Some(Value::Object(map)) => Value::Object(map.clone()),
            Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                .ok()
                .filter(Value::is_object)
                .or_else(|| crate::agent::repair_arguments(name, s))
                .unwrap_or_else(|| json!({})),
            _ => json!({}),
        }
    }

    pub async fn next_turn(&mut self, timeout_ms: u64, force_answer: bool) -> Result<TurnAction> {
        self.pending_answer_tool_ids.clear();
        self.text_fallback_tool = false;
        let headers = self.build_headers();
        let mut secrets = Vec::new();
        if let Some(key) = self.config.api_key.as_deref() {
            secrets.push(key);
        }
        let build_payload = |tools: &Value, tool_choice: Value| {
            json!({
                "model": self.config.model,
                "messages": self.messages,
                "tools": tools,
                "tool_choice": tool_choice,
                "max_tokens": self.config.max_tokens,
                "temperature": self.config.temperature
            })
        };
        let resp = if force_answer {
            let forced = build_payload(
                &self.answer_only_tools,
                json!({"type": "function", "function": {"name": "answer"}}),
            );
            match http::post_json(
                "OpenAI.ChatCompletions",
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
                    trace("openai: forced tool_choice rejected, retrying with answer-only auto");
                    let fallback = build_payload(&self.answer_only_tools, json!("auto"));
                    http::post_json(
                        "OpenAI.ChatCompletions",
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
            let payload = build_payload(&self.tools, json!("auto"));
            http::post_json(
                "OpenAI.ChatCompletions",
                &self.config.endpoint_url,
                &headers,
                &payload,
                timeout_ms,
                &secrets,
            )
            .await?
        };

        let message = resp
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("message"))
            .context("OpenAI response missing choices[0].message")?;
        let content_text = Self::extract_content_text(message);
        let raw_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if !raw_calls.is_empty() {
            let mut normalized_calls = Vec::with_capacity(raw_calls.len());
            let mut invocations = Vec::with_capacity(raw_calls.len());
            for call in raw_calls {
                let id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));
                let func = call.get("function").unwrap_or(&Value::Null);
                let name = func
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let raw_args = func.get("arguments");
                let args = Self::parse_call_args(&name, raw_args);
                let args_str = match raw_args {
                    Some(Value::String(s)) => s.clone(),
                    _ => args.to_string(),
                };
                normalized_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args_str
                    }
                }));
                invocations.push(ToolInvocation { id, name, args });
            }
            self.messages.push(json!({
                "role": "assistant",
                "content": if content_text.is_empty() { Value::Null } else { Value::String(content_text) },
                "tool_calls": normalized_calls
            }));

            // Prefer an answer tool call that has files, or when all tool calls are `answer`.
            if let Some(ans) = invocations
                .iter()
                .find(|c| c.name == "answer" && extract_answer_xml(&c.args).contains("<file "))
            {
                trace("openai: answer tool");
                return Ok(TurnAction::Answer(extract_answer_xml(&ans.args)));
            }
            if invocations.iter().all(|c| c.name == "answer")
                && let Some(ans) = invocations.first()
            {
                trace("openai: empty answer tool");
                self.pending_answer_tool_ids = invocations.iter().map(|c| c.id.clone()).collect();
                return Ok(TurnAction::Answer(extract_answer_xml(&ans.args)));
            }
            return Ok(TurnAction::ToolCalls(invocations));
        }

        if !content_text.is_empty() {
            self.messages.push(json!({
                "role": "assistant",
                "content": content_text
            }));
        }
        let (action, used_text_tool_fallback) = parse_text_fallback(&content_text);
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
            self.messages.push(json!({
                "role": "user",
                "content": combined
            }));
            self.text_fallback_tool = false;
            return;
        }
        for (call_id, content) in results {
            self.messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": content
            }));
        }
    }

    pub fn push_empty_answer_retry(&mut self, notice: String) {
        let ids = std::mem::take(&mut self.pending_answer_tool_ids);
        if !ids.is_empty() {
            for call_id in ids {
                self.messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": notice
                }));
            }
        } else {
            self.push_user_notice(notice);
        }
    }

    pub fn push_user_notice(&mut self, notice: String) {
        self.messages.push(json!({
            "role": "user",
            "content": notice
        }));
    }

    /// Compact intermediate rounds while preserving assistant/tool message pairing.
    pub fn compact_history(&mut self) -> bool {
        let Some(last_assistant) = self
            .messages
            .iter()
            .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        else {
            return false;
        };
        if last_assistant <= 2 {
            return false;
        }
        self.messages.splice(
            2..last_assistant,
            [json!({
                "role": "user",
                "content": "[Prior search rounds omitted to reduce payload. Provide your best answer based on available context.]"
            })],
        );
        true
    }

    pub fn history_text(&self) -> String {
        let mut parts = Vec::new();
        for msg in self.messages.iter().skip(2) {
            if let Some(s) = msg.get("content").and_then(Value::as_str)
                && !s.is_empty()
            {
                parts.push(s.to_owned());
            }
            if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    if let Some(a) = call
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                    {
                        parts.push(a.to_owned());
                    }
                }
            }
        }
        parts.join("\n")
    }
}
