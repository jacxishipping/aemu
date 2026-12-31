//! Minimal blocking HTTP/1.1 server for the dashboard, JSON status API and the
//! MCP Streamable HTTP endpoint (`POST /mcp`).
//!
//! Implemented directly on `std::net::TcpListener`: one request per connection
//! (`Connection: close`), tight header and body limits, and JSON responses for
//! `/api/*` and `/mcp`. The MCP protocol handling itself lives in `aemu-mcp`
//! (`handle_mcp_body_sync`); this server only moves bytes and enforces the
//! optional bearer token.

use aemu_core::{AgentControl, InstanceId};
use aemu_runtime::AemuRuntime;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// Dashboard HTML embedded at compile time.
pub const DASHBOARD_HTML: &str = include_str!("../assets/dashboard.html");

/// Maximum request line + headers accepted.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
/// Maximum `POST /mcp` body accepted (base64 APK uploads are large).
const MAX_MCP_BODY_BYTES: usize = 128 * 1024 * 1024;

/// Serve HTTP on `listener` forever. Each connection is handled on its own
/// short-lived thread so slow clients cannot block the accept loop.
pub fn serve(listener: TcpListener, runtime: Arc<AemuRuntime>) {
    let token = std::env::var("AEMU_MCP_TOKEN")
        .ok()
        .filter(|v| !v.is_empty());
    serve_with_token(listener, runtime, token);
}

/// Like [`serve`] with an explicit MCP bearer token (None disables auth).
pub fn serve_with_token(listener: TcpListener, runtime: Arc<AemuRuntime>, token: Option<String>) {
    let token = Arc::new(token);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let runtime = runtime.clone();
                let token = token.clone();
                std::thread::spawn(move || {
                    let _ = handle_connection(stream, &runtime, token.as_deref());
                });
            }
            Err(err) => {
                tracing::warn!("http accept error: {err}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Bind a listener on `addr`.
pub fn bind(addr: &str) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr)
}

struct Request {
    method: String,
    path: String,
    content_length: usize,
    authorization: Option<String>,
}

fn handle_connection(
    mut stream: TcpStream,
    runtime: &Arc<AemuRuntime>,
    token: Option<&str>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let read_half = stream.try_clone()?;
    let mut reader = BufReader::new(read_half);
    let request = match read_request(&mut reader) {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err(status) => {
            return write_response(
                &mut stream,
                status,
                "application/json",
                json!({"error": status_text(status)}).to_string().as_bytes(),
                false,
            );
        }
    };
    let method = request.method.as_str();
    let path = request.path.as_str();
    if method == "POST" && path == "/mcp" {
        if let Some(expected) = token {
            let presented = request
                .authorization
                .as_deref()
                .and_then(|h| h.strip_prefix("Bearer "));
            if !presented.is_some_and(|token| constant_time_eq(token, expected)) {
                return write_response(
                    &mut stream,
                    401,
                    "application/json",
                    json!({"error": "unauthorized"}).to_string().as_bytes(),
                    false,
                );
            }
        }
        if request.content_length > MAX_MCP_BODY_BYTES {
            return write_response(
                &mut stream,
                413,
                "application/json",
                json!({"error": "request body too large"})
                    .to_string()
                    .as_bytes(),
                false,
            );
        }
        let mut body = vec![0u8; request.content_length];
        if reader.read_exact(&mut body).is_err() {
            return write_response(
                &mut stream,
                400,
                "application/json",
                json!({"error": "truncated request body"})
                    .to_string()
                    .as_bytes(),
                false,
            );
        }
        let control: Arc<dyn AgentControl> = runtime.clone();
        let reply = aemu_mcp::handle_mcp_body_sync(control, &body);
        return write_raw(
            &mut stream,
            reply.status,
            reply.content_type,
            &reply.body,
            false,
        );
    }
    if method == "OPTIONS" && (path == "/mcp" || path.starts_with("/api/")) {
        // CORS preflight for browser-based clients.
        let headers = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, HEAD, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, MCP-Protocol-Version, Mcp-Session-Id\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        return stream
            .write_all(headers.as_bytes())
            .and_then(|_| stream.flush());
    }
    if method != "GET" && method != "HEAD" {
        return write_response(
            &mut stream,
            405,
            "application/json",
            json!({"error": "method not allowed"})
                .to_string()
                .as_bytes(),
            false,
        );
    }
    let head_only = method == "HEAD";
    let response = route(runtime, path);
    write_response(
        &mut stream,
        response.status,
        response.content_type,
        &response.body,
        head_only,
    )
}

fn read_request(reader: &mut impl BufRead) -> std::result::Result<Option<Request>, u16> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(|_| 400u16)?;
    if n == 0 {
        return Ok(None);
    }
    if n > MAX_REQUEST_BYTES {
        return Err(431);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("");
    if method.is_empty() || target.is_empty() || !version.starts_with("HTTP/1.") {
        return Err(400);
    }
    let mut consumed = n;
    let mut content_length = 0usize;
    let mut authorization = None;
    let mut mcp_body_seen = false;
    loop {
        let mut header = String::new();
        let read = reader.read_line(&mut header).map_err(|_| 400u16)?;
        if read == 0 {
            break;
        }
        consumed += read;
        if consumed > MAX_REQUEST_BYTES {
            return Err(431);
        }
        if header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => {
                    content_length = value.parse::<usize>().map_err(|_| 400u16)?;
                }
                "authorization" => authorization = Some(value.to_string()),
                // Reject request smuggling vectors outright.
                "transfer-encoding" => {
                    let _ = &value;
                    mcp_body_seen = true;
                }
                _ => {}
            }
        }
    }
    if mcp_body_seen {
        return Err(400);
    }
    let path = if target.starts_with("http://") || target.starts_with("https://") {
        target
            .splitn(4, '/')
            .nth(3)
            .map(|rest| format!("/{rest}"))
            .unwrap_or_else(|| "/".to_string())
    } else if target.starts_with('/') {
        target
    } else {
        return Err(400);
    };
    // Strip any query string and percent-decode; reject malformed escapes and
    // traversal attempts before routing.
    let path_only = path.split('?').next().unwrap_or("/").to_string();
    let path = percent_decode(&path_only).ok_or(400u16)?;
    if path.contains('\0') || path.contains("..") {
        return Err(400);
    }
    // Non-MCP requests never carry a body we read; refuse anything large.
    if content_length > 1024 * 1024 && !(method == "POST" && path == "/mcp") {
        return Err(413);
    }
    Ok(Some(Request {
        method,
        path,
        content_length,
        authorization,
    }))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

fn json_response(status: u16, value: Value) -> Response {
    Response {
        status,
        content_type: "application/json; charset=utf-8",
        body: serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
    }
}

fn route(runtime: &Arc<AemuRuntime>, path: &str) -> Response {
    match path {
        "/" | "/index.html" => Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: DASHBOARD_HTML.as_bytes().to_vec(),
        },
        "/health" | "/api/health" => match block_on(runtime.health()) {
            Ok(health) => json_response(200, serde_json::to_value(health).unwrap_or(Value::Null)),
            Err(err) => json_response(500, error_json(&err)),
        },
        "/api/capabilities" => match block_on(runtime.backend_capabilities()) {
            Ok(caps) => json_response(200, serde_json::to_value(caps).unwrap_or(Value::Null)),
            Err(err) => json_response(500, error_json(&err)),
        },
        "/api/instances" => match block_on(runtime.list_instances()) {
            Ok(list) => json_response(200, serde_json::to_value(list).unwrap_or(Value::Null)),
            Err(err) => json_response(500, error_json(&err)),
        },
        "/api/state" => {
            let health = block_on(runtime.health());
            let capabilities = block_on(runtime.backend_capabilities());
            let instances = block_on(runtime.list_instances());
            match (health, capabilities, instances) {
                (Ok(h), Ok(c), Ok(i)) => json_response(
                    200,
                    json!({
                        "health": serde_json::to_value(h).unwrap_or(Value::Null),
                        "capabilities": serde_json::to_value(c).unwrap_or(Value::Null),
                        "instances": serde_json::to_value(i).unwrap_or(Value::Null),
                    }),
                ),
                (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
                    json_response(500, error_json(&err))
                }
            }
        }
        other => {
            if let Some(rest) = other.strip_prefix("/api/instances/") {
                if let Some(id) = rest.strip_suffix("/metrics") {
                    let id = InstanceId::new(id);
                    return match block_on(runtime.metrics(&id)) {
                        Ok(m) => json_response(200, serde_json::to_value(m).unwrap_or(Value::Null)),
                        Err(err) => error_response_for(&err),
                    };
                }
                let id = InstanceId::new(rest);
                return match block_on(runtime.get_instance(&id)) {
                    Ok(status) => {
                        json_response(200, serde_json::to_value(status).unwrap_or(Value::Null))
                    }
                    Err(err) => error_response_for(&err),
                };
            }
            json_response(404, json!({"error": "not found"}))
        }
    }
}

fn error_json(err: &aemu_core::AemuError) -> Value {
    json!({"error": err.to_string(), "code": err.code(), "retryable": err.retryable()})
}

fn error_response_for(err: &aemu_core::AemuError) -> Response {
    let status = match err.code() {
        "not_found" => 404,
        "invalid_input" => 400,
        "conflict" => 409,
        "unavailable" | "unsupported" => 503,
        "timeout" => 504,
        _ => 500,
    };
    json_response(status, error_json(err))
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio current-thread runtime")
        .block_on(future)
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    write_raw(stream, status, content_type, body, head_only)
}

fn write_raw(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        status,
        status_text(status),
        content_type,
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head_only && !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::SocketAddr;

    fn runtime() -> Arc<AemuRuntime> {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.keep();
        Arc::new(AemuRuntime::system(data).unwrap())
    }

    fn get(addr: SocketAddr, path: &str) -> (String, String) {
        let mut stream = TcpStream::connect(addr).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().to_string(), body.to_string())
    }

    #[test]
    fn serves_dashboard_and_state_api() {
        let listener = bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let rt = runtime();
        let server_rt = rt.clone();
        std::thread::spawn(move || serve(listener, server_rt));

        let (status, body) = get(addr, "/");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert!(body.contains("<title>AEMU dashboard</title>"));
        assert!(body.contains("fetch('/api/state'"));

        let (status, body) = get(addr, "/api/state");
        assert_eq!(status, "HTTP/1.1 200 OK");
        let value: Value = serde_json::from_str(&body).unwrap();
        assert!(value["health"]["ok"].as_bool().unwrap());
        assert!(value["capabilities"].as_array().unwrap().len() >= 2);
        assert!(value["instances"].as_array().unwrap().is_empty());

        let (status, body) = get(addr, "/api/instances/ghost");
        assert_eq!(status, "HTTP/1.1 404 Not Found");
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["code"], "not_found");

        let (status, _) = get(addr, "/api/instances/%2e%2e%2fetc");
        assert_eq!(status, "HTTP/1.1 400 Bad Request");

        let (status, body) = get(addr, "/nope");
        assert_eq!(status, "HTTP/1.1 404 Not Found");
        assert!(body.contains("not found"));
        assert!(!body.contains("<script"));
    }

    #[test]
    fn rejects_malformed_and_non_get_requests() {
        let listener = bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let rt = runtime();
        let server_rt = rt.clone();
        std::thread::spawn(move || serve(listener, server_rt));

        let mut stream = TcpStream::connect(addr).unwrap();
        write!(stream, "POST /api/instances HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 405"));

        let mut stream = TcpStream::connect(addr).unwrap();
        write!(stream, "BROKEN\r\n\r\n").unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 400"));

        // HEAD returns headers only with matching Content-Length.
        let mut stream = TcpStream::connect(addr).unwrap();
        write!(stream, "HEAD / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK"));
        assert!(body.is_empty());
        assert!(head.contains(&format!("Content-Length: {}", DASHBOARD_HTML.len())));
    }

    #[test]
    fn mcp_endpoint_answers_initialize_over_http() {
        let listener = bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let rt = runtime();
        let server_rt = rt.clone();
        std::thread::spawn(move || serve(listener, server_rt));

        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }
        })
        .to_string();
        let mut stream = TcpStream::connect(addr).unwrap();
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["id"], 1);
        assert!(value["result"]["protocolVersion"].is_string());
        assert!(value["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn mcp_bearer_token_is_enforced_when_set() {
        let token = "test-token-123";
        let listener = bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let rt = runtime();
        let server_rt = rt.clone();
        let server_token = token.to_string();
        std::thread::spawn(move || serve_with_token(listener, server_rt, Some(server_token)));
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        for (header, expect_ok) in [
            ("", false),
            ("Authorization: Bearer wrong\r\n", false),
            (&format!("Authorization: Bearer {token}\r\n"), true),
        ] {
            let mut stream = TcpStream::connect(addr).unwrap();
            write!(
                stream,
                "POST /mcp HTTP/1.1\r\nHost: x\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).unwrap();
            let ok = raw.starts_with("HTTP/1.1 200 OK");
            assert_eq!(ok, expect_ok, "header={header:?} response={raw}");
        }
    }

    #[test]
    fn percent_decode_handles_valid_and_invalid() {
        assert_eq!(percent_decode("/api/x%20y").as_deref(), Some("/api/x y"));
        assert!(percent_decode("%zz").is_none());
        assert!(percent_decode("%2").is_none());
        assert_eq!(percent_decode("/plain").as_deref(), Some("/plain"));
    }
}
