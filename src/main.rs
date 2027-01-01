mod agent;
mod auth;
mod cache;
mod config;
mod provider;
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
            "extract_windsurf_key" if !hidden() => auth::local_status().await,
            _ => return Err(ErrorData::invalid_params("Unknown tool", None)),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(
            result.unwrap_or_else(|e| format!("Error: {e:#}")),
        )])
        .into())
    }
}
enum CliCommand {
    Serve,
    ExtractKey,
    Help,
}

fn parse_cli<I, S>(args: I) -> anyhow::Result<CliCommand>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(CliCommand::Serve);
    };
    if iter.next().is_some() {
        anyhow::bail!("unexpected extra arguments. Run with --help for usage.");
    }
    match first.as_ref() {
        "extract-key" | "--extract-key" => Ok(CliCommand::ExtractKey),
        "-h" | "--help" | "help" => Ok(CliCommand::Help),
        other => anyhow::bail!("unknown argument '{other}'. Run with --help for usage."),
    }
}

#[cfg(windows)]
fn is_elevated() -> bool {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn IsUserAnAdmin() -> i32;
    }
    unsafe { IsUserAnAdmin() != 0 }
}

#[cfg(unix)]
fn is_elevated() -> bool {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() == 0 }
}

#[cfg(not(any(windows, unix)))]
fn is_elevated() -> bool {
    false
}

fn run_extract_key() -> anyhow::Result<()> {
    if !is_elevated() {
        #[cfg(windows)]
        anyhow::bail!(
            "Administrator privileges are required for 'extract-key'. Please re-run from an elevated (Run as Administrator) terminal."
        );
        #[cfg(not(windows))]
        anyhow::bail!("Root privileges are required for 'extract-key'. Please re-run with sudo.");
    }
    let (key, source) = auth::discover_local()?;
    eprintln!("Source: {source}");
    println!("{key}");
    Ok(())
}

fn print_help() {
    println!(
        "fast-context-mcp-rs\n\n\
         USAGE:\n  \
           fast-context-mcp-rs               Start the MCP stdio server (default)\n  \
           fast-context-mcp-rs extract-key   Print local Windsurf/Devin API key (requires Administrator/root)\n  \
           fast-context-mcp-rs --help        Show this help message"
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    match parse_cli(std::env::args().skip(1))? {
        CliCommand::Serve => {
            Server
                .serve(rmcp::transport::stdio_pipes())
                .await?
                .waiting()
                .await?;
            Ok(())
        }
        CliCommand::ExtractKey => run_extract_key(),
        CliCommand::Help => {
            print_help();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_variants() {
        assert!(matches!(
            parse_cli(Vec::<&str>::new()),
            Ok(CliCommand::Serve)
        ));
        assert!(matches!(
            parse_cli(["extract-key"]),
            Ok(CliCommand::ExtractKey)
        ));
        assert!(matches!(
            parse_cli(["--extract-key"]),
            Ok(CliCommand::ExtractKey)
        ));
        assert!(matches!(parse_cli(["--help"]), Ok(CliCommand::Help)));
        assert!(parse_cli(["--unknown"]).is_err());
        assert!(parse_cli(["extract-key", "extra"]).is_err());
    }
}
