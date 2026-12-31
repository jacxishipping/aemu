//! MCP (Model Context Protocol) server for AEMU — the primary control plane
//! agents use to drive headless Android emulator instances.
//!
//! # Entry points
//!
//! * [`serve_stdio`] — blocking stdio transport (newline-delimited JSON-RPC).
//! * [`http::serve_http`] — blocking Streamable HTTP transport on a bound
//!   `std::net::TcpListener` (also serves `/health` and an HTML dashboard).
//! * [`http::serve_listener`] — async tokio variant.
//! * [`tool_definitions`] — typed tool registry (40 tools, JSON Schema).
//! * [`protocol::McpServer`] — transport-agnostic protocol handler
//!   (`initialize`, `ping`, `tools/list`, `tools/call`, `resources/*`).
//!
//! # Protocol
//!
//! The server speaks JSON-RPC 2.0 as defined by MCP revision `2025-06-18`
//! (and negotiates `2025-03-26` / `2024-11-05`). Successful tool calls return
//! `content` (text or image blocks) and `structuredContent`. Backend failures
//! are tool-level errors (`isError: true`) carrying a stable
//! `ErrorPayload { code, message, retryable }` so agents can branch without
//! parsing prose: `not_found`, `invalid_input`, `conflict`, `unavailable`,
//! `timeout`, `unsupported`, `backend_error`, `io_error`, `serialization_error`.
//!
//! Resources: `aemu://instances/{id}/screenshot` returns the latest PNG.

pub mod http;
pub mod protocol;
pub mod schema;
pub mod stdio;
pub mod tools;

pub use http::{HttpReply, handle_mcp_body, handle_mcp_body_sync, serve_http, serve_listener};
pub use protocol::{
    INSTRUCTIONS, LATEST_PROTOCOL_VERSION, McpServer, SERVER_NAME, SUPPORTED_PROTOCOL_VERSIONS,
    parse_screenshot_uri, screenshot_uri,
};
pub use stdio::{serve_stdio, serve_stdio_async, serve_stream};
pub use tools::{Hints, ToolDef, ToolOutput, call_tool, is_known_tool, tool_definitions};

use aemu_core::AgentControl;
use std::sync::Arc;

/// Convenience: wrap any `AgentControl` implementation in the `Arc` the
/// transports expect.
pub fn shared(control: impl AgentControl + 'static) -> Arc<dyn AgentControl> {
    Arc::new(control)
}
