//! MCP transport adapters for the `aemu` CLI.
//!
//! The protocol itself lives in the `aemu-mcp` crate; this module only wires
//! it to stdin/stdout. HTTP transport (dashboard + JSON API + `POST /mcp`) is
//! handled by [`crate::http`].

use aemu_core::Result;
use aemu_runtime::AemuRuntime;
use std::sync::Arc;

/// Run the MCP server on stdin/stdout (newline-delimited JSON-RPC 2.0).
pub fn serve_stdio(runtime: AemuRuntime) -> Result<()> {
    aemu_mcp::serve_stdio(Arc::new(runtime))
}
