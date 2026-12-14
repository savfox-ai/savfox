use std::time::Duration;

use mcp_test_support::McpProcess;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test]
async fn initialize_and_read_ping_replies_in_reverse_order() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut server = McpProcess::new(home.path()).await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        server.initialize().await?;
        let first = server.send_ping().await?;
        let second = server.send_ping().await?;
        for id in [second, first] {
            let reply = server
                .read_stream_until_response_message(id.clone())
                .await?;
            assert_eq!(reply.id, id);
            assert_eq!(reply.result, json!({}));
        }
        Ok(())
    })
    .await?
}
