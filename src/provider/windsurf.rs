use super::{ToolInvocation, TurnAction};
use crate::rpc;
use anyhow::Result;
use fast_context_mcp_rs::{ChatMessage, Metadata, StreamRequest, ToolCall};
use uuid::Uuid;

pub struct WindsurfSession {
    req: StreamRequest,
}

fn message(role: u32, content: String) -> ChatMessage {
    ChatMessage {
        role,
        content,
        ..Default::default()
    }
}

impl WindsurfSession {
    pub async fn init(
        system_prompt: String,
        user_prompt: String,
        max_commands: u64,
    ) -> Result<Self> {
        let metadata = rpc::login().await?;
        Ok(Self::from_metadata(
            metadata,
            system_prompt,
            user_prompt,
            max_commands,
        ))
    }

    pub(crate) fn from_metadata(
        metadata: Metadata,
        system_prompt: String,
        user_prompt: String,
        max_commands: u64,
    ) -> Self {
        Self {
            req: StreamRequest {
                metadata,
                messages: vec![message(5, system_prompt), message(1, user_prompt)],
                tools: crate::agent::definitions(max_commands),
            },
        }
    }

    pub async fn next_turn(&mut self, timeout_ms: u64) -> Result<TurnAction> {
        let raw = rpc::stream(&mut self.req, timeout_ms).await?;
        Ok(self.consume_reply(&raw))
    }

    pub(crate) fn consume_reply(&mut self, raw: &str) -> TurnAction {
        let text = raw.replace("</s>", "");
        let Some((thinking, name, args)) = crate::agent::parse_tool_call(&text) else {
            rpc::trace("unstructured response");
            return TurnAction::Unstructured(text);
        };
        if name == "answer" {
            rpc::trace("answer");
            let answer = args["answer"].as_str().unwrap_or_default().to_owned();
            return TurnAction::Answer(answer);
        }
        let id = Uuid::new_v4().to_string();
        if name == "restricted_exec" {
            self.req.messages.push(ChatMessage {
                call: Some(ToolCall {
                    id: id.clone(),
                    name: name.to_owned(),
                    arguments: crate::agent::serialize_tool_args(&args),
                }),
                ..message(2, thinking.to_owned())
            });
        }
        TurnAction::ToolCalls(vec![ToolInvocation {
            id,
            name: name.to_owned(),
            args,
        }])
    }

    pub fn push_tool_results(&mut self, results: Vec<(String, String)>) {
        for (id, output) in results {
            self.req.messages.push(ChatMessage {
                reference: Some(id),
                ..message(4, output)
            });
        }
    }

    pub fn push_user_notice(&mut self, notice: String) {
        self.req.messages.push(message(1, notice));
    }

    pub fn compact_history(&mut self) -> bool {
        if self.req.messages.len() <= 4 {
            return false;
        }
        let end = self.req.messages.len() - 2;
        self.req.messages.splice(
            2..end,
            [message(
                1,
                "[Prior search rounds omitted to reduce payload. Provide your best answer based on available context.]"
                    .into(),
            )],
        );
        true
    }

    pub fn history_text(&self) -> String {
        self.req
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
            .join("\n")
    }
}
