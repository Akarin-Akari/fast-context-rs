use fast_context_mcp_rs::{StreamRequest, encode};
use prost::Message;
use reqwest::Client;
use std::env;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let base = env::var("FC_TEST_BASE_URL")?;
    let request = StreamRequest::decode(include_bytes!("../tests/fixtures/stream.bin").as_slice())?;
    let body = encode(&request.encode_to_vec(), 1)?;
    let response = Client::builder()
        .no_proxy()
        .user_agent("connect-go/1.18.1 (go1.25.5)")
        .build()?
        .post(format!("{base}/exa.api_server_pb.ApiServerService/GetDevstralStream"))
        .header("Content-Type", "application/connect+proto")
        .header("Connect-Protocol-Version", "1")
        .header("Connect-Accept-Encoding", "gzip")
        .header("Connect-Content-Encoding", "gzip")
        .header("Connect-Timeout-Ms", "30000")
        .header("Accept-Encoding", "identity")
        .header("Baggage", "sentry-release=language-server-windsurf@1.9544.35,sentry-environment=stable,sentry-sampled=false,sentry-trace_id=fixture,sentry-public_key=b813f73488da69eedec534dba1029111")
        .header("Sentry-Trace", "fixture-0000000000000000-0")
        .body(body)
        .send()
        .await?;
    println!(
        "status={} body={}",
        response.status(),
        response.text().await?.len()
    );
    Ok(())
}
