//! MCP stdio transport: newline-delimited JSON-RPC on stdin/stdout.

use crate::protocol::{McpServer, RpcError, err_response};
use aemu_core::{AemuError, AgentControl, Result};
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

/// Transport-agnostic stdio loop, generic over reader/writer so tests can use
/// in-memory duplex streams.
pub async fn serve_stream<R, W>(
    control: Arc<dyn AgentControl>,
    reader: R,
    mut writer: W,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let server = McpServer::new(control);
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(line) {
            Ok(message) => server.handle_value(message).await,
            Err(e) => Some(err_response(
                Value::Null,
                RpcError::parse_error(e.to_string()),
            )),
        };
        if let Some(resp) = response {
            let mut text = serde_json::to_string(&resp)?;
            text.push('\n');
            writer.write_all(text.as_bytes()).await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

/// Run the MCP server on the process's stdin/stdout, blocking until EOF.
///
/// Safe to call from a synchronous `main`; creates a private current-thread
/// runtime. Call [`serve_stream`] from async code instead.
pub fn serve_stdio(control: Arc<dyn AgentControl>) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(AemuError::Io)?;
    rt.block_on(async move { serve_stream(control, tokio::io::stdin(), tokio::io::stdout()).await })
}

/// Async variant of [`serve_stdio`] for callers that already own a runtime.
pub async fn serve_stdio_async(control: Arc<dyn AgentControl>) -> Result<()> {
    serve_stream(control, tokio::io::stdin(), tokio::io::stdout()).await
}
