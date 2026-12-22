mod agent;
mod auth;
mod cache;
mod rpc;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt, model::*, service::RequestContext};
use serde_json::Value;

struct Server;
fn hidden() -> bool {
    matches!(
        std::env::var("FC_HIDE_EXTRACT_WINDSURF_KEY_TOOL")
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(include_str!("../assets/instructions.txt"))
            .with_server_info(Implementation::new("windsurf-fast-context", "1.3.2"))
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut v: Value = serde_json::from_str(include_str!("../assets/tools.json")).unwrap();
        v["tools"][0]["inputSchema"]["properties"]["max_turns"]["default"] =
            agent::env_num("FC_MAX_TURNS", 3, 1, 5).into();
        if hidden() {
            v["tools"].as_array_mut().unwrap().truncate(1)
        }
        Ok(serde_json::from_value(v).unwrap())
    }
    async fn call_tool(
        &self,
        r: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = Value::Object(r.arguments.unwrap_or_default());
        let result = match r.name.as_ref() {
            "fast_context_search" => agent::search(args).await,
            "extract_windsurf_key" if !hidden() => auth::load().await.map(|(k, path)| {
                format!(
                    "Windsurf API Key available\nLength: {}\nSource: {path}",
                    k.len()
                )
            }),
            _ => return Err(ErrorData::invalid_params("Unknown tool", None)),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(
            result.unwrap_or_else(|e| format!("Error: {e:#}")),
        )])
        .into())
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    Server
        .serve(rmcp::transport::stdio_pipes())
        .await?
        .waiting()
        .await?;
    Ok(())
}
