//! JSON-RPC 2.0 / MCP protocol handling, independent of the transport.
//!
//! The same [`McpServer::handle_value`] is used by the stdio loop and the
//! Streamable HTTP endpoint, and can be fed directly by tests.

use crate::tools::{self, ToolOutput};
use aemu_core::{AemuError, AgentControl, ErrorPayload, InstanceId, ScreenshotRequest, VERSION};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::debug;

/// Newest protocol revision first. We negotiate by echoing the client's
/// version when we understand it, otherwise we answer with our newest.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";
pub const SERVER_NAME: &str = "aemu";

pub const INSTRUCTIONS: &str = "\
AEMU is a headless, software-rendered Android emulator designed for agents. Typical loop:
1. create_instance {name, backend:'android_avd', system_image, gpu:'software'} (or reuse an instance from list_instances).
2. start_instance {id} and wait_for {id, condition:{type:'boot_completed'}} if needed.
3. install_apk + launch_app, then observe with ui_hierarchy (preferred) or screenshot.
4. Interact with tap/swipe/long_press/drag/type_text/key_event at coordinates from ui_hierarchy bounds.
5. wait_for {condition:{type:'ui_text_contains'|'activity_resumed'|...}} instead of sleeping.
6. Inspect failures with observe_failures / read_logs, and use shell for anything else.
All tools return structuredContent plus a text block. Errors set isError=true and structuredContent {code,message,retryable}.";

/// MCP server bound to one control plane.
pub struct McpServer {
    control: Arc<dyn AgentControl>,
}

impl McpServer {
    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self { control }
    }

    pub fn control(&self) -> &Arc<dyn AgentControl> {
        &self.control
    }

    /// Handle one decoded JSON-RPC message (single or batch).
    /// Returns `None` when nothing should be sent back (notifications).
    pub async fn handle_value(&self, message: Value) -> Option<Value> {
        match message {
            Value::Array(items) => {
                if items.is_empty() {
                    return Some(err_response(
                        Value::Null,
                        RpcError::new(-32600, "Invalid Request: empty batch"),
                    ));
                }
                let mut out = Vec::new();
                for item in items {
                    if let Some(resp) = self.handle_single(item).await {
                        out.push(resp);
                    }
                }
                if out.is_empty() {
                    None
                } else {
                    Some(Value::Array(out))
                }
            }
            other => self.handle_single(other).await,
        }
    }

    async fn handle_single(&self, message: Value) -> Option<Value> {
        let Some(obj) = message.as_object() else {
            return Some(err_response(
                Value::Null,
                RpcError::new(-32600, "Invalid Request: expected a JSON object"),
            ));
        };
        let id = obj.get("id").cloned();

        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(err_response(
                id.unwrap_or(Value::Null),
                RpcError::new(-32600, "Invalid Request: jsonrpc must be \"2.0\""),
            ));
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(err_response(
                id.unwrap_or(Value::Null),
                RpcError::new(-32600, "Invalid Request: missing method"),
            ));
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);

        // Notifications never receive a response.
        let Some(id) = id else {
            debug!(method, "mcp notification");
            return None;
        };

        match self.dispatch(method, params).await {
            Ok(result) => Some(ok_response(id, result)),
            Err(err) => Some(err_response(id, err)),
        }
    }

    async fn dispatch(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => Ok(self.initialize_result(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": tools::tool_definitions().iter().map(|d| d.to_json()).collect::<Vec<_>>(),
            })),
            "tools/call" => self.call_tool(&params).await,
            "resources/list" => self.list_resources().await,
            "resources/templates/list" => Ok(json!({
                "resourceTemplates": [{
                    "uriTemplate": "aemu://instances/{id}/screenshot",
                    "name": "Instance screenshot",
                    "description": "Latest PNG screenshot of the runnable instance {id}",
                    "mimeType": "image/png",
                }]
            })),
            "resources/read" => self.read_resource(&params).await,
            "prompts/list" => Ok(json!({"prompts": []})),
            "logging/setLevel" => Ok(json!({})),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    fn initialize_result(&self, params: &Value) -> Value {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let version = match requested {
            Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
            _ => LATEST_PROTOCOL_VERSION,
        };
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": {"listChanged": false},
                "resources": {"subscribe": false, "listChanged": false},
            },
            "serverInfo": {"name": SERVER_NAME, "version": VERSION},
            "instructions": INSTRUCTIONS,
        })
    }

    async fn call_tool(&self, params: &Value) -> Result<Value, RpcError> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err(RpcError::invalid_params(
                "tools/call requires a string `name`",
            ));
        };
        if !tools::is_known_tool(name) {
            return Err(RpcError::invalid_params(format!("Unknown tool: {name}")));
        }
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        match tools::call_tool(&self.control, name, arguments).await {
            Ok(out) => Ok(tool_output_to_result(out)),
            Err(e) => {
                let payload = ErrorPayload::from(&e);
                Ok(json!({
                    "isError": true,
                    "content": [{"type": "text", "text": format!("{}: {}", payload.code, payload.message)}],
                    "structuredContent": payload,
                }))
            }
        }
    }

    async fn list_resources(&self) -> Result<Value, RpcError> {
        let mut resources = Vec::new();
        if let Ok(instances) = self.control.list_instances().await {
            for inst in instances {
                resources.push(json!({
                    "uri": screenshot_uri(inst.id.as_str()),
                    "name": format!("Screenshot of {}", inst.id),
                    "description": "Latest PNG screenshot on demand",
                    "mimeType": "image/png",
                }));
            }
        }
        Ok(json!({"resources": resources}))
    }

    async fn read_resource(&self, params: &Value) -> Result<Value, RpcError> {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return Err(RpcError::invalid_params(
                "resources/read requires a string `uri`",
            ));
        };
        let Some(raw_id) = parse_screenshot_uri(uri) else {
            return Err(RpcError::new(-32002, format!("Resource not found: {uri}")));
        };
        let id = InstanceId(raw_id);
        match self
            .control
            .screenshot(&id, ScreenshotRequest::default())
            .await
        {
            Ok(shot) => {
                let mime = shot.format.mime_type();
                Ok(json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": mime,
                        "blob": STANDARD.encode(&shot.data),
                    }]
                }))
            }
            Err(AemuError::NotFound(msg)) => Err(RpcError::new(
                -32002,
                format!("Resource not found: {uri} ({msg})"),
            )),
            Err(e) => Err(RpcError::new(-32603, e.to_string())),
        }
    }
}

fn tool_output_to_result(out: ToolOutput) -> Value {
    match out {
        ToolOutput::Json(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            let mut result = json!({
                "content": [{"type": "text", "text": text}],
            });
            if value.is_object() {
                result["structuredContent"] = value;
            }
            result
        }
        ToolOutput::Image { data, mime, meta } => json!({
            "content": [
                {"type": "image", "data": STANDARD.encode(&data), "mimeType": mime},
                {"type": "text", "text": serde_json::to_string(&meta).unwrap_or_default()},
            ],
            "structuredContent": meta,
        }),
    }
}

pub fn screenshot_uri(id: &str) -> String {
    format!("aemu://instances/{id}/screenshot")
}

/// Accept only `aemu://instances/{id}/screenshot` with a non-empty id.
pub fn parse_screenshot_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("aemu://instances/")?;
    let (id, tail) = rest.rsplit_once('/')?;
    if tail != "screenshot" || id.is_empty() || id.contains('/') {
        return None;
    }
    Some(percent_decode(id))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// JSON-RPC envelopes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("Method not found: {method}"))
    }

    pub fn parse_error(detail: impl Into<String>) -> Self {
        Self::new(-32700, format!("Parse error: {}", detail.into()))
    }

    pub fn to_json(&self) -> Value {
        let mut err = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            err["data"] = data.clone();
        }
        err
    }
}

pub fn ok_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn err_response(id: Value, err: RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": err.to_json()})
}
