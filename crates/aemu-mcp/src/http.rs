//! Streamable HTTP transport (stateless JSON responses) plus `/health` and a
//! minimal HTML dashboard for humans.
//!
//! Implemented directly on `tokio::net::TcpListener` so the crate has no
//! dependency on a web framework and stays easy to audit.

use crate::protocol::{McpServer, RpcError, err_response};
use aemu_core::{AemuError, AgentControl, ErrorPayload, InstanceStatus, Result};
use serde_json::Value;
use std::fmt::Write as _;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::debug;

/// Maximum size of the request line plus headers.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Maximum request body (base64 APK uploads are allowed up to ~128 MiB raw).
const MAX_BODY_BYTES: usize = 96 * 1024 * 1024;

const CORS_HEADERS: &[(&str, &str)] = &[
    ("Access-Control-Allow-Origin", "*"),
    ("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS"),
    (
        "Access-Control-Allow-Headers",
        "Content-Type, Accept, MCP-Protocol-Version, Mcp-Session-Id",
    ),
];

/// Serve MCP + dashboard on an already-bound tokio listener. Never returns
/// unless the listener errors.
pub async fn serve_listener(
    listener: TcpListener,
    control: Arc<dyn AgentControl>,
) -> std::io::Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let control = control.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, control).await {
                debug!(%peer, error = %e, "MCP HTTP connection ended");
            }
        });
    }
}

/// Blocking entry point used by the CLI: takes a bound `std::net::TcpListener`
/// and runs the HTTP server on a private multi-threaded runtime.
pub fn serve_http(listener: std::net::TcpListener, control: Arc<dyn AgentControl>) -> Result<()> {
    listener.set_nonblocking(true)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(AemuError::Io)?;
    rt.block_on(async move {
        let listener = TcpListener::from_std(listener).map_err(AemuError::Io)?;
        serve_listener(listener, control)
            .await
            .map_err(AemuError::Io)
    })
}

/// Result of handling one `POST /mcp` body, ready to be written by an HTTP
/// server. Exposed so embedders (the `aemu` CLI dashboard server) can host the
/// MCP endpoint on their own listener.
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

/// Parse and handle one JSON-RPC message from a `POST /mcp` body.
///
/// * `200` + JSON-RPC response for requests,
/// * `202` + empty body for notifications,
/// * `400` + JSON-RPC parse-error envelope for malformed/empty bodies.
pub async fn handle_mcp_body(control: Arc<dyn AgentControl>, body: &[u8]) -> HttpReply {
    if body.is_empty() {
        let body = err_response(Value::Null, RpcError::parse_error("empty request body"))
            .to_string()
            .into_bytes();
        return HttpReply {
            status: 400,
            content_type: "application/json",
            body,
        };
    }
    let message: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            let body = err_response(Value::Null, RpcError::parse_error(e.to_string()))
                .to_string()
                .into_bytes();
            return HttpReply {
                status: 400,
                content_type: "application/json",
                body,
            };
        }
    };
    let server = McpServer::new(control);
    match server.handle_value(message).await {
        Some(response) => HttpReply {
            status: 200,
            content_type: "application/json",
            body: serde_json::to_string(&response)
                .unwrap_or_else(|_| "{}".into())
                .into_bytes(),
        },
        None => HttpReply {
            status: 202,
            content_type: "application/json",
            body: Vec::new(),
        },
    }
}

/// Blocking bridge for synchronous HTTP servers: runs [`handle_mcp_body`] on a
/// private current-thread runtime.
pub fn handle_mcp_body_sync(control: Arc<dyn AgentControl>, body: &[u8]) -> HttpReply {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(handle_mcp_body(control, body)),
        Err(e) => HttpReply {
            status: 500,
            content_type: "application/json",
            body: json_error(&format!("runtime error: {e}")).into_bytes(),
        },
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        401 => "Unauthorized",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

struct HttpRequest {
    method: String,
    target: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

/// When `AEMU_MCP_TOKEN` is set, `/mcp` requests must carry it as a bearer
/// token. Unset/empty token means the endpoint is open (bind to localhost).
fn authorized(authorization: Option<&str>) -> bool {
    match std::env::var("AEMU_MCP_TOKEN") {
        Ok(token) if !token.is_empty() => authorization
            .and_then(|h| {
                h.strip_prefix("Bearer ")
                    .or_else(|| h.strip_prefix("bearer "))
            })
            .map(|got| constant_time_eq(got.trim(), token.trim()))
            .unwrap_or(false),
        _ => true,
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

impl HttpRequest {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or(&self.target)
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    control: Arc<dyn AgentControl>,
) -> std::io::Result<()> {
    let req = match read_request(&mut stream).await? {
        ReadOutcome::Request(req) => req,
        ReadOutcome::TooLarge => {
            return write_response(
                &mut stream,
                413,
                "Payload Too Large",
                "application/json",
                br#"{"error":"request too large"}"#,
                &[],
            )
            .await;
        }
        ReadOutcome::BadRequest(msg) => {
            let body = err_response(Value::Null, RpcError::new(-32600, msg)).to_string();
            return write_response(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                body.as_bytes(),
                &[],
            )
            .await;
        }
        ReadOutcome::Eof => return Ok(()),
    };

    debug!(method = %req.method, path = req.path(), "MCP HTTP request");

    // Preflight for browser-based dashboards / clients.
    if req.method == "OPTIONS" {
        let mut headers = CORS_HEADERS.to_vec();
        headers.push(("Allow", "GET, POST, DELETE, OPTIONS"));
        let mut raw = String::from("HTTP/1.1 204 No Content\r\n");
        for (k, v) in headers {
            let _ = write!(raw, "{k}: {v}\r\n");
        }
        raw.push_str("Connection: close\r\n\r\n");
        stream.write_all(raw.as_bytes()).await?;
        return stream.flush().await;
    }

    match (req.method.as_str(), req.path()) {
        ("GET", "/health") => match control.health().await {
            Ok(health) => {
                let body = serde_json::to_string(&health).unwrap_or_else(|_| "{}".into());
                write_response(
                    &mut stream,
                    200,
                    "OK",
                    "application/json",
                    body.as_bytes(),
                    CORS_HEADERS,
                )
                .await
            }
            Err(e) => {
                let payload = ErrorPayload::from(&e);
                let body = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
                write_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "application/json",
                    body.as_bytes(),
                    CORS_HEADERS,
                )
                .await
            }
        },
        ("POST", "/mcp") => {
            if !authorized(req.authorization.as_deref()) {
                let body = json_error("unauthorized: send Authorization: Bearer <AEMU_MCP_TOKEN>");
                return write_response(
                    &mut stream,
                    401,
                    "Unauthorized",
                    "application/json",
                    body.as_bytes(),
                    CORS_HEADERS,
                )
                .await;
            }
            let reply = handle_mcp_body(control.clone(), &req.body).await;
            write_response(
                &mut stream,
                reply.status,
                reason_phrase(reply.status),
                reply.content_type,
                &reply.body,
                CORS_HEADERS,
            )
            .await
        }
        ("GET", "/mcp") => {
            let body =
                json_error("use POST /mcp with Streamable HTTP; SSE streaming is not enabled");
            write_response_with_extra(
                &mut stream,
                405,
                "Method Not Allowed",
                "application/json",
                body.as_bytes(),
                &[("Allow", "POST, DELETE")],
            )
            .await
        }
        ("DELETE", "/mcp") => {
            write_response(
                &mut stream,
                200,
                "OK",
                "application/json",
                br#"{"ok":true}"#,
                CORS_HEADERS,
            )
            .await
        }
        ("GET", "/") | ("GET", "/index.html") | ("GET", "/dashboard") => {
            let html = dashboard_html(control.as_ref()).await;
            write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                CORS_HEADERS,
            )
            .await
        }
        _ => {
            let body = json_error("not found");
            write_response(
                &mut stream,
                404,
                "Not Found",
                "application/json",
                body.as_bytes(),
                CORS_HEADERS,
            )
            .await
        }
    }
}

fn json_error(message: &str) -> String {
    serde_json::json!({"error": message}).to_string()
}

enum ReadOutcome {
    Request(HttpRequest),
    TooLarge,
    BadRequest(String),
    Eof,
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<ReadOutcome> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Ok(ReadOutcome::TooLarge);
        }
        let mut chunk = [0u8; 8192];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(ReadOutcome::Eof);
            }
            return Ok(ReadOutcome::BadRequest("incomplete HTTP request".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Ok(ReadOutcome::BadRequest("missing request line".into()));
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(ReadOutcome::BadRequest("malformed request line".into()));
    };
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Ok(ReadOutcome::BadRequest("malformed header".into()));
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    let authorization = headers
        .iter()
        .find(|(k, _)| k == "authorization")
        .map(|(_, v)| v.clone());

    let content_length = match headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .map(|(_, v)| v.parse::<usize>())
    {
        Some(Ok(n)) => n,
        Some(Err(_)) => return Ok(ReadOutcome::BadRequest("invalid Content-Length".into())),
        None => 0,
    };
    if content_length > MAX_BODY_BYTES {
        return Ok(ReadOutcome::TooLarge);
    }

    let body_start = header_end + 4;
    if headers
        .iter()
        .any(|(k, v)| k == "expect" && v.to_ascii_lowercase().contains("100-continue"))
    {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        stream.flush().await?;
    }

    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let want = (content_length - body.len()).min(64 * 1024);
        let mut chunk = vec![0u8; want];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(ReadOutcome::BadRequest(
                "body shorter than Content-Length".into(),
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    Ok(ReadOutcome::Request(HttpRequest {
        method: method.to_string(),
        target: target.to_string(),
        authorization,
        body,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> std::io::Result<()> {
    write_response_with_extra(stream, status, reason, content_type, body, headers).await
}

async fn write_response_with_extra(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut raw = String::with_capacity(256 + body.len());
    let _ = write!(raw, "HTTP/1.1 {status} {reason}\r\n");
    let _ = write!(raw, "Content-Type: {content_type}\r\n");
    let _ = write!(raw, "Content-Length: {}\r\n", body.len());
    for (k, v) in extra {
        let _ = write!(raw, "{k}: {v}\r\n");
    }
    raw.push_str("Connection: close\r\n\r\n");
    stream.write_all(raw.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

// ---------------------------------------------------------------------------
// Human dashboard
// ---------------------------------------------------------------------------

async fn dashboard_html(control: &dyn AgentControl) -> String {
    let health = control.health().await;
    let instances = control.list_instances().await;

    let mut html = String::with_capacity(4096);
    html.push_str(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"refresh\" content=\"3\">\
         <title>AEMU dashboard</title><style>\
         body{font-family:system-ui,sans-serif;margin:2rem;background:#0f1115;color:#e6e6e6}\
         h1,h2{font-weight:600}table{border-collapse:collapse;width:100%;margin:1rem 0}\
         th,td{border:1px solid #2c313a;padding:.45rem .6rem;text-align:left;font-size:.9rem}\
         th{background:#1a1e25}code{color:#9ad}\
         .ok{color:#6f6}.bad{color:#f77}\
         </style></head><body><h1>AEMU dashboard</h1>",
    );

    match &health {
        Ok(h) => {
            let _ = write!(
                html,
                "<p>Version <code>{}</code> &middot; KVM <span class=\"{}\">{}</span> &middot; ADB <span class=\"{}\">{}</span> &middot; SDK emulator <span class=\"{}\">{}</span> &middot; software rendering <span class=\"{}\">{}</span></p>",
                esc(&h.version),
                yn(h.kvm_available),
                h.kvm_available,
                yn(h.adb_available),
                h.adb_available,
                yn(h.sdk_emulator_available),
                h.sdk_emulator_available,
                yn(h.software_rendering),
                h.software_rendering,
            );
            html.push_str("<h2>Backends</h2><table><tr><th>Backend</th><th>Available</th><th>Detail</th></tr>");
            for b in &h.backends {
                let _ = write!(
                    html,
                    "<tr><td>{}</td><td class=\"{}\">{}</td><td>{}</td></tr>",
                    esc(b.backend.as_str()),
                    yn(b.available),
                    b.available,
                    esc(&b.detail)
                );
            }
            html.push_str("</table>");
        }
        Err(e) => {
            let _ = write!(
                html,
                "<p class=\"bad\">Health check failed: {}</p>",
                esc(&e.to_string())
            );
        }
    }

    html.push_str("<h2>Instances</h2>");
    match instances {
        Ok(list) if list.is_empty() => html.push_str(
            "<p>No instances yet. Create one over MCP (<code>create_instance</code>).</p>",
        ),
        Ok(list) => {
            html.push_str(
                "<table><tr><th>ID</th><th>Name</th><th>Backend</th><th>State</th><th>Booted</th><th>Boot ms</th><th>ADB port</th><th>ADB</th><th>Last error</th></tr>",
            );
            for i in &list {
                html.push_str(&instance_row(i));
            }
            html.push_str("</table>");
        }
        Err(e) => {
            let _ = write!(
                html,
                "<p class=\"bad\">Could not list instances: {}</p>",
                esc(&e.to_string())
            );
        }
    }

    html.push_str(
        "<h2>Endpoints</h2><ul><li><code>POST /mcp</code> &mdash; MCP Streamable HTTP (JSON responses)</li>\
         <li><code>GET /health</code> &mdash; JSON health</li></ul>\
         <p>Agents drive this daemon over MCP; this page is read-only for humans and refreshes every 3 s.</p>\
         </body></html>",
    );
    html
}

fn instance_row(i: &InstanceStatus) -> String {
    let adb = i
        .adb_port
        .map(|p| format!("emulator-{p}"))
        .unwrap_or_default();
    format!(
        "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td class=\"{}\">{}</td><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td></tr>",
        esc(i.id.as_str()),
        esc(&i.name),
        esc(i.backend.as_str()),
        esc(&format!("{:?}", i.state).to_lowercase()),
        yn(i.booted),
        i.booted,
        i.boot_ms
            .map(|m| m.to_string())
            .unwrap_or_else(|| "-".into()),
        i.adb_port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".into()),
        esc(&adb),
        esc(i.last_error.as_deref().unwrap_or("")),
    )
}

fn yn(b: bool) -> &'static str {
    if b { "ok" } else { "bad" }
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}
