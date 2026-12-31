//! Protocol conformance and end-to-end transport tests for `aemu-mcp`.

mod common;

use aemu_core::{AemuError, AgentControl, ErrorPayload, VERSION};
use aemu_mcp::{McpServer, tool_definitions};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::FakeControl;
use serde_json::{Value, json};
use std::sync::Arc;

const EXPECTED_TOOLS: &[&str] = &[
    // lifecycle
    "health",
    "list_backends",
    "list_instances",
    "get_instance",
    "create_instance",
    "start_instance",
    "stop_instance",
    "delete_instance",
    // snapshots
    "snapshot_create",
    "snapshot_list",
    "snapshot_restore",
    "snapshot_delete",
    // device / apps
    "device_info",
    "install_apk",
    "uninstall_package",
    "list_packages",
    "launch_app",
    "stop_app",
    // observation
    "ui_hierarchy",
    "screenshot",
    "read_logs",
    "clear_logs",
    "observe_failures",
    "wait_for",
    "metrics",
    // input
    "tap",
    "swipe",
    "long_press",
    "drag",
    "type_text",
    "key_event",
    "multi_touch",
    // shell / files
    "shell",
    "push_file",
    "pull_file",
    // environment
    "set_location",
    "set_sensor",
    "set_battery",
    "set_network",
    "reset_network",
];

fn new_server() -> (McpServer, Arc<FakeControl>) {
    let fake = Arc::new(FakeControl::new());
    let control: Arc<dyn AgentControl> = fake.clone();
    (McpServer::new(control), fake)
}

async fn rpc(server: &McpServer, method: &str, params: Value) -> Value {
    server
        .handle_value(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await
        .expect("request must produce a response")
}

/// Invoke a tool and return the `tools/call` result object (checking the
/// JSON-RPC envelope is a success).
async fn call(server: &McpServer, name: &str, args: Value) -> Value {
    let resp = rpc(
        server,
        "tools/call",
        json!({"name": name, "arguments": args}),
    )
    .await;
    assert!(
        resp.get("error").is_none(),
        "unexpected JSON-RPC error for {name}: {resp}"
    );
    resp["result"].clone()
}

fn is_error(result: &Value) -> bool {
    result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn structured(result: &Value) -> &Value {
    &result["structuredContent"]
}

/// Full JSON payload of a tool result: `structuredContent` for objects, or
/// the parsed text block for arrays/scalars (MCP requires structuredContent to
/// be an object, so list results are delivered as a text block).
fn payload(result: &Value) -> Value {
    if let Some(sc) = result.get("structuredContent") {
        return sc.clone();
    }
    let text = result["content"][0]["text"].as_str().unwrap_or("null");
    serde_json::from_str(text).unwrap_or(Value::Null)
}

async fn call_ok(server: &McpServer, name: &str, args: Value) -> Value {
    let result = call(server, name, args).await;
    assert!(!is_error(&result), "{name} failed: {result}");
    result
}

async fn call_err(server: &McpServer, name: &str, args: Value) -> (String, String, bool) {
    let result = call(server, name, args).await;
    assert!(is_error(&result), "{name} unexpectedly succeeded: {result}");
    let sc = structured(&result);
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        text.starts_with(sc["code"].as_str().unwrap()),
        "text should start with the code: {text}"
    );
    (
        sc["code"].as_str().unwrap().to_string(),
        sc["message"].as_str().unwrap().to_string(),
        sc["retryable"].as_bool().unwrap(),
    )
}

async fn create(server: &McpServer, name: &str) -> Value {
    let result = call_ok(
        server,
        "create_instance",
        json!({
            "name": name,
            "backend": "android_avd",
            "system_image": "system-images;android-34;google_apis;x86_64",
        }),
    )
    .await;
    structured(&result).clone()
}

// ---------------------------------------------------------------------------
// Registry + protocol
// ---------------------------------------------------------------------------

#[test]
fn tool_registry_matches_the_design_surface() {
    let defs = tool_definitions();
    let names: Vec<&str> = defs.iter().map(|d| d.name).collect();
    assert_eq!(names.len(), 40);
    assert_eq!(
        names, EXPECTED_TOOLS,
        "tool names must match design §5.4 order"
    );
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), names.len(), "tool names must be unique");

    for d in &defs {
        let j = d.to_json();
        assert_eq!(j["name"], d.name);
        assert!(!d.description.is_empty(), "{} lacks a description", d.name);
        assert_eq!(
            j["inputSchema"]["type"], "object",
            "{} schema must be an object",
            d.name
        );
        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                j["annotations"][hint].is_boolean(),
                "{} missing {hint}",
                d.name
            );
        }
    }
    let by_name = |n: &str| defs.iter().find(|d| d.name == n).unwrap().to_json();
    assert_eq!(by_name("health")["annotations"]["readOnlyHint"], true);
    assert_eq!(
        by_name("delete_instance")["annotations"]["destructiveHint"],
        true
    );
    assert_eq!(by_name("screenshot")["annotations"]["readOnlyHint"], true);
    assert_eq!(
        by_name("set_location")["annotations"]["idempotentHint"],
        true
    );
    // Required fields are declared.
    let req = &by_name("tap")["inputSchema"]["required"];
    assert!(req.as_array().unwrap().contains(&json!("x")));
    assert!(req.as_array().unwrap().contains(&json!("y")));
}

#[tokio::test]
async fn tools_list_over_protocol_lists_every_tool() {
    let (server, _) = new_server();
    let resp = rpc(&server, "tools/list", json!({})).await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, EXPECTED_TOOLS);
}

#[tokio::test]
async fn initialize_negotiates_protocol_and_notifications_are_silent() {
    let (server, _) = new_server();
    let resp = rpc(
        &server,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "test-agent", "version": "1.0"},
        }),
    )
    .await;
    let result = &resp["result"];
    assert_eq!(result["protocolVersion"], "2025-03-26");
    assert_eq!(result["serverInfo"]["name"], "aemu");
    assert_eq!(result["serverInfo"]["version"], VERSION);
    assert!(result["capabilities"]["tools"].is_object());
    assert!(result["capabilities"]["resources"].is_object());
    assert!(
        result["instructions"]
            .as_str()
            .unwrap()
            .contains("ui_hierarchy")
    );

    // Unknown client version falls back to our newest supported revision.
    let resp = rpc(
        &server,
        "initialize",
        json!({"protocolVersion": "1999-01-01"}),
    )
    .await;
    assert_eq!(
        resp["result"]["protocolVersion"],
        aemu_mcp::LATEST_PROTOCOL_VERSION
    );

    // Notifications get no response at all.
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert!(server.handle_value(note).await.is_none());
    let unknown = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}});
    assert!(server.handle_value(unknown).await.is_none());

    // ping
    let pong = rpc(&server, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));
}

#[tokio::test]
async fn protocol_level_errors_are_jsonrpc_errors() {
    let (server, _) = new_server();

    let resp = server.handle_value(json!("not an object")).await.unwrap();
    assert_eq!(resp["error"]["code"], -32600);
    assert!(resp["id"].is_null());

    let resp = server
        .handle_value(json!({"jsonrpc": "1.0", "id": 7, "method": "ping"}))
        .await
        .unwrap();
    assert_eq!(resp["error"]["code"], -32600);
    assert_eq!(resp["id"], 7);

    let resp = rpc(&server, "does/not/exist", json!({})).await;
    assert_eq!(resp["error"]["code"], -32601);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does/not/exist")
    );

    // Unknown tool is an invalid-params protocol error, not a tool error.
    let resp = rpc(
        &server,
        "tools/call",
        json!({"name": "no_such_tool", "arguments": {}}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32602);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unknown tool")
    );

    // Missing tool name
    let resp = rpc(&server, "tools/call", json!({})).await;
    assert_eq!(resp["error"]["code"], -32602);

    // Batch: two requests → two responses; empty batch → invalid request.
    let resp = server
        .handle_value(json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}
        ]))
        .await
        .unwrap();
    assert_eq!(resp.as_array().unwrap().len(), 2);
    let resp = server.handle_value(json!([])).await.unwrap();
    assert_eq!(resp["error"]["code"], -32600);
}

// ---------------------------------------------------------------------------
// Lifecycle + apps
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lifecycle_and_app_flow() {
    let (server, fake) = new_server();

    let h = call_ok(&server, "health", json!({})).await;
    assert_eq!(structured(&h)["ok"], true);
    assert_eq!(structured(&h)["instances"], 0);

    let backends = call_ok(&server, "list_backends", json!({})).await;
    let caps = payload(&backends);
    let caps = caps.as_array().unwrap();
    assert!(
        caps.iter()
            .any(|b| b["backend"] == "android_avd" && b["software_gpu"] == true)
    );

    assert_eq!(
        payload(&call_ok(&server, "list_instances", json!({})).await),
        json!([])
    );

    let created = create(&server, "agent1").await;
    assert_eq!(created["id"], "agent1");
    assert_eq!(created["state"], "created");
    assert_eq!(created["gpu_mode"], "software");
    assert_eq!(created["display_width"], 1080);
    assert_eq!(created["booted"], false);

    // Duplicate names conflict.
    let (code, msg, _) = call_err(
        &server,
        "create_instance",
        json!({"name": "agent1", "backend": "android_avd"}),
    )
    .await;
    assert_eq!(code, "conflict");
    assert!(msg.contains("agent1"));

    let listed = call_ok(&server, "list_instances", json!({})).await;
    assert_eq!(payload(&listed).as_array().unwrap().len(), 1);

    let got = call_ok(&server, "get_instance", json!({"id": "agent1"})).await;
    assert_eq!(structured(&got)["name"], "agent1");

    let started = call_ok(&server, "start_instance", json!({"id": "agent1"})).await;
    assert_eq!(structured(&started)["status"]["state"], "running");
    assert_eq!(structured(&started)["status"]["booted"], true);
    assert_eq!(structured(&started)["quick_boot_used"], false);
    assert_eq!(structured(&started)["boot_ms"], 1200);
    // Default quick_boot is true.
    assert_eq!(
        fake.with_state(|s| s.records.quick_boot_flags.last().copied()),
        Some(true)
    );

    let info = call_ok(&server, "device_info", json!({"id": "agent1"})).await;
    assert_eq!(structured(&info)["android_version"], "14");
    assert_eq!(structured(&info)["sdk_level"], 34);
    assert_eq!(structured(&info)["boot_completed"], true);
    assert_eq!(structured(&info)["width"], 1080);

    // Install from base64 → appears in list_packages → launch → stop.
    let apk = STANDARD.encode(b"PK\x03\x04fake-apk-bytes");
    let installed = call_ok(
        &server,
        "install_apk",
        json!({"id": "agent1", "apk_base64": apk, "replace": true}),
    )
    .await;
    assert_eq!(structured(&installed)["package"], "com.example.app");
    assert_eq!(structured(&installed)["success"], true);

    let packages = call_ok(&server, "list_packages", json!({"id": "agent1"})).await;
    assert_eq!(payload(&packages)[0]["package"], "com.example.app");

    let launched = call_ok(
        &server,
        "launch_app",
        json!({"id": "agent1", "package": "com.example.app", "activity": ".MainActivity"}),
    )
    .await;
    assert_eq!(structured(&launched)["resumed"], true);
    assert_eq!(structured(&launched)["waited_for_activity"], true);
    assert_eq!(structured(&launched)["activity"], ".MainActivity");

    // The hierarchy carries the nodes an agent needs to find tappable targets.
    let ui = call_ok(&server, "ui_hierarchy", json!({"id": "agent1"})).await;
    let nodes = structured(&ui)["nodes"].as_array().unwrap();
    let button = &nodes[0]["children"][0];
    assert_eq!(button["text"], "Sign in");
    assert_eq!(button["resource_id"], "com.example:id/sign_in");
    assert_eq!(button["bounds"]["left"], 100);

    // Tap the button's center from the hierarchy bounds.
    let ok = call_ok(
        &server,
        "tap",
        json!({"id": "agent1", "x": 540.0, "y": 860.0}),
    )
    .await;
    assert_eq!(structured(&ok)["ok"], true);
    fake.with_state(|s| {
        let (id, tap) = &s.records.taps[0];
        assert_eq!(id, "agent1");
        assert_eq!(tap.x, 540.0);
        assert_eq!(tap.y, 860.0);
        assert!(tap.duration_ms.is_none());
    });

    let ok = call_ok(
        &server,
        "stop_app",
        json!({"id": "agent1", "package": "com.example.app"}),
    )
    .await;
    assert_eq!(structured(&ok)["ok"], true);

    let ok = call_ok(
        &server,
        "uninstall_package",
        json!({"id": "agent1", "package": "com.example.app", "keep_data": true}),
    )
    .await;
    assert_eq!(structured(&ok)["ok"], true);
    let packages = call_ok(&server, "list_packages", json!({"id": "agent1"})).await;
    assert_eq!(payload(&packages), json!([]));

    let stopped = call_ok(
        &server,
        "stop_instance",
        json!({"id": "agent1", "force": true}),
    )
    .await;
    assert_eq!(structured(&stopped)["status"]["state"], "stopped");
    assert_eq!(structured(&stopped)["forced"], true);

    let ok = call_ok(&server, "delete_instance", json!({"id": "agent1"})).await;
    assert_eq!(structured(&ok)["ok"], true);
    assert_eq!(
        payload(&call_ok(&server, "list_instances", json!({})).await),
        json!([])
    );

    // After deletion everything about the instance is not_found.
    let (code, _, retryable) = call_err(&server, "get_instance", json!({"id": "agent1"})).await;
    assert_eq!(code, "not_found");
    assert!(!retryable);
}

#[tokio::test]
async fn snapshot_flow_enables_quick_boot() {
    let (server, _) = new_server();
    create(&server, "snapme").await;
    call_ok(&server, "start_instance", json!({"id": "snapme"})).await;

    let created = call_ok(
        &server,
        "snapshot_create",
        json!({"id": "snapme", "name": "logged-in", "description": "after login"}),
    )
    .await;
    assert_eq!(structured(&created)["name"], "logged-in");
    assert_eq!(structured(&created)["bootable"], true);
    assert_eq!(structured(&created)["description"], "after login");

    // Auto-named snapshot works too.
    let auto = call_ok(&server, "snapshot_create", json!({"id": "snapme"})).await;
    assert_eq!(structured(&auto)["name"], "snap-2");

    let list = call_ok(&server, "snapshot_list", json!({"id": "snapme"})).await;
    assert_eq!(payload(&list).as_array().unwrap().len(), 2);

    let restored = call_ok(
        &server,
        "snapshot_restore",
        json!({"id": "snapme", "name": "logged-in"}),
    )
    .await;
    assert_eq!(structured(&restored)["quick_boot_used"], true);
    assert_eq!(structured(&restored)["boot_ms"], 25);
    assert_eq!(structured(&restored)["status"]["booted"], true);

    // Next start prefers the newest snapshot → quick boot.
    let started = call_ok(
        &server,
        "start_instance",
        json!({"id": "snapme", "quick_boot": true}),
    )
    .await;
    assert_eq!(structured(&started)["quick_boot_used"], true);
    assert_eq!(structured(&started)["boot_ms"], 25);

    // quick_boot=false forces a cold boot.
    let cold = call_ok(
        &server,
        "start_instance",
        json!({"id": "snapme", "quick_boot": false}),
    )
    .await;
    assert_eq!(structured(&cold)["quick_boot_used"], false);
    assert_eq!(structured(&cold)["boot_ms"], 1200);

    let ok = call_ok(
        &server,
        "snapshot_delete",
        json!({"id": "snapme", "name": "snap-2"}),
    )
    .await;
    assert_eq!(structured(&ok)["ok"], true);
    let list = call_ok(&server, "snapshot_list", json!({"id": "snapme"})).await;
    assert_eq!(payload(&list).as_array().unwrap().len(), 1);

    let (code, _, _) = call_err(
        &server,
        "snapshot_restore",
        json!({"id": "snapme", "name": "ghost"}),
    )
    .await;
    assert_eq!(code, "not_found");
}

#[tokio::test]
async fn error_codes_and_retryability_are_stable() {
    let (server, _) = new_server();

    let (code, message, retryable) =
        call_err(&server, "get_instance", json!({"id": "ghost"})).await;
    assert_eq!(code, "not_found");
    assert!(message.contains("ghost"));
    assert!(!retryable);

    // Operation on an instance that does not exist.
    let (code, _, _) = call_err(&server, "tap", json!({"id": "ghost", "x": 1.0, "y": 2.0})).await;
    assert_eq!(code, "not_found");

    // Backend errors outside the tool layer keep their code and retryable flag.
    let payload = ErrorPayload::from(&AemuError::Timeout("boot timed out".into()));
    assert_eq!(payload.code, "timeout");
    assert!(payload.retryable);
    assert_eq!(
        ErrorPayload::from(&AemuError::InvalidInput("x".into())).code,
        "invalid_input"
    );
    assert!(!ErrorPayload::from(&AemuError::Unsupported("x".into())).retryable);
    assert!(ErrorPayload::from(&AemuError::Unavailable("x".into())).retryable);
    assert_eq!(
        ErrorPayload::from(&AemuError::Conflict("x".into())).code,
        "conflict"
    );
    assert_eq!(
        ErrorPayload::from(&AemuError::Backend("x".into())).code,
        "backend_error"
    );
}

#[tokio::test]
async fn invalid_arguments_are_rejected_before_reaching_the_backend() {
    let (server, fake) = new_server();
    create(&server, "val").await;

    let bad: Vec<(&str, Value)> = vec![
        ("get_instance", json!({"id": ""})),
        ("get_instance", json!({})),
        ("create_instance", json!({"name": ""})),
        ("create_instance", json!({"name": "x", "cpus": 999})),
        ("create_instance", json!({"name": "x", "memory_mb": 1})),
        ("create_instance", json!({"name": "x", "gpu": "vulkan"})),
        ("install_apk", json!({"id": "val"})),
        (
            "install_apk",
            json!({"id": "val", "apk_path": "/a.apk", "apk_base64": "AAAA"}),
        ),
        (
            "install_apk",
            json!({"id": "val", "apk_base64": "!!!not-base64!!!"}),
        ),
        ("install_apk", json!({"id": "val", "timeout_ms": 10})),
        ("tap", json!({"id": "val", "x": "abc", "y": 1})),
        ("tap", json!({"id": "val", "x": -5, "y": 1})),
        (
            "tap",
            json!({"id": "val", "x": 1, "y": 1, "duration_ms": 999999}),
        ),
        (
            "swipe",
            json!({"id": "val", "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2, "duration_ms": 0}),
        ),
        (
            "long_press",
            json!({"id": "val", "x": 1, "y": 1, "duration_ms": 5}),
        ),
        ("multi_touch", json!({"id": "val", "strokes": []})),
        (
            "multi_touch",
            json!({"id": "val", "strokes": [{"pointer_id": 0, "points": []}]}),
        ),
        ("type_text", json!({"id": "val", "text": ""})),
        ("key_event", json!({"id": "val", "key": "  "})),
        ("shell", json!({"id": "val", "command": ""})),
        (
            "shell",
            json!({"id": "val", "command": "ls", "timeout_ms": 1}),
        ),
        (
            "pull_file",
            json!({"id": "val", "remote_path": "/x", "max_bytes": 0}),
        ),
        ("pull_file", json!({"id": "val", "remote_path": ""})),
        (
            "push_file",
            json!({"id": "val", "remote_path": "/x", "content_base64": "%%%"}),
        ),
        (
            "set_location",
            json!({"id": "val", "latitude": 91, "longitude": 0}),
        ),
        (
            "set_location",
            json!({"id": "val", "latitude": 0, "longitude": -181}),
        ),
        ("set_battery", json!({"id": "val", "level": 150})),
        (
            "set_sensor",
            json!({"id": "val", "sensor": "accelerometer", "values": []}),
        ),
        (
            "set_sensor",
            json!({"id": "val", "sensor": "not-a-sensor", "values": [1]}),
        ),
        ("set_network", json!({"id": "val", "packet_loss_pct": 101})),
        (
            "wait_for",
            json!({"id": "val", "condition": {"type": "bogus"}}),
        ),
        (
            "wait_for",
            json!({"id": "val", "condition": {"type": "boot_completed"}, "timeout_ms": 0}),
        ),
        ("read_logs", json!({"id": "val", "lines": 0})),
        ("screenshot", json!({"id": "val", "max_dim": 0})),
        ("snapshot_create", json!({"id": "val", "name": " "})),
        ("stop_instance", json!({"id": ""})),
    ];

    for (name, args) in bad {
        let result = call(&server, name, args.clone()).await;
        assert!(is_error(&result), "{name} {args} should be rejected");
        assert_eq!(
            structured(&result)["code"],
            "invalid_input",
            "{name} {args} should be invalid_input, got {result}"
        );
        assert_eq!(structured(&result)["retryable"], false);
    }

    // Nothing invalid ever reached the backend.
    fake.with_state(|s| {
        assert!(s.records.taps.is_empty());
        assert!(s.records.swipes.is_empty());
        assert!(s.records.typed.is_empty());
        assert!(s.records.shells.is_empty());
        assert!(s.records.installed.is_empty());
        assert!(s.records.batteries.is_empty());
    });

    // Arguments may be omitted entirely for zero-argument tools.
    let resp = rpc(&server, "tools/call", json!({"name": "health"})).await;
    assert!(!is_error(&resp["result"]));

    // A non-object arguments value is rejected.
    let resp = rpc(
        &server,
        "tools/call",
        json!({"name": "health", "arguments": "nope"}),
    )
    .await;
    assert!(is_error(&resp["result"]));
}

// ---------------------------------------------------------------------------
// Observation, input, files, environment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn screenshot_returns_image_content_and_metadata() {
    let (server, _) = new_server();
    create(&server, "shots").await;

    let result = call_ok(&server, "screenshot", json!({"id": "shots"})).await;
    let content = result["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["mimeType"], "image/png");
    let bytes = STANDARD
        .decode(content[0]["data"].as_str().unwrap())
        .unwrap();
    assert!(bytes.starts_with(b"\x89PNG"));
    assert_eq!(content[1]["type"], "text");
    assert_eq!(structured(&result)["width"], 1080);
    assert_eq!(structured(&result)["height"], 2400);
    assert_eq!(structured(&result)["mime_type"], "image/png");
    assert!(structured(&result)["captured_at_ms"].is_u64());
    // The image bytes themselves are not duplicated in structuredContent.
    assert!(structured(&result).get("data").is_none());

    let result = call_ok(
        &server,
        "screenshot",
        json!({"id": "shots", "format": "jpeg", "max_dim": 540}),
    )
    .await;
    let content = result["content"].as_array().unwrap();
    assert_eq!(content[0]["mimeType"], "image/jpeg");
    let bytes = STANDARD
        .decode(content[0]["data"].as_str().unwrap())
        .unwrap();
    assert!(bytes.starts_with(&[0xff, 0xd8]));
    // max_dim bounds the longest edge: 2400 -> 540, width scales to 243.
    assert_eq!(structured(&result)["width"], 243);
    assert_eq!(structured(&result)["height"], 540);
}

#[tokio::test]
async fn wait_logs_failures_and_metrics() {
    let (server, fake) = new_server();
    create(&server, "obs").await;

    // wait_for satisfied
    let waited = call_ok(
        &server,
        "wait_for",
        json!({"id": "obs", "condition": {"type": "ui_text_contains", "text": "Sign in"}, "timeout_ms": 5000}),
    )
    .await;
    assert_eq!(structured(&waited)["satisfied"], true);

    // wait_for timeout is NOT an error: satisfied=false.
    let waited = call_ok(
        &server,
        "wait_for",
        json!({"id": "obs", "condition": {"type": "ui_text_contains", "text": "never"}, "timeout_ms": 100}),
    )
    .await;
    assert_eq!(structured(&waited)["satisfied"], false);
    assert!(!is_error(&waited));

    // boot_completed reflects actual state.
    let waited = call_ok(
        &server,
        "wait_for",
        json!({"id": "obs", "condition": {"type": "boot_completed"}, "timeout_ms": 100}),
    )
    .await;
    assert_eq!(structured(&waited)["satisfied"], false);
    call_ok(&server, "start_instance", json!({"id": "obs"})).await;
    let waited = call_ok(
        &server,
        "wait_for",
        json!({"id": "obs", "condition": {"type": "boot_completed"}, "timeout_ms": 100}),
    )
    .await;
    assert_eq!(structured(&waited)["satisfied"], true);

    // A satisfied UI wait may include the matched node and hierarchy.
    let waited = call_ok(
        &server,
        "wait_for",
        json!({"id": "obs", "condition": {"type": "ui_node_exists", "text": "Sign in"}}),
    )
    .await;
    assert_eq!(structured(&waited)["satisfied"], true);

    // read_logs / clear_logs
    // Fake starts with no log entries:
    let logs = call_ok(&server, "read_logs", json!({"id": "obs", "lines": 10})).await;
    assert_eq!(payload(&logs)["entries"], json!([]));
    let ok = call_ok(&server, "clear_logs", json!({"id": "obs"})).await;
    assert_eq!(structured(&ok)["ok"], true);
    assert_eq!(fake.with_state(|s| s.cleared_logs), 1);

    let failures = call_ok(
        &server,
        "observe_failures",
        json!({"id": "obs", "clear": false}),
    )
    .await;
    assert_eq!(payload(&failures), json!([]));

    let metrics = call_ok(&server, "metrics", json!({"id": "obs"})).await;
    assert_eq!(structured(&metrics)["instance_id"], "obs");
    assert_eq!(structured(&metrics)["boot_ms"], 1200);
    assert!(structured(&metrics)["rss_bytes"].is_u64());
    assert!(structured(&metrics)["host_cpus"].is_u64());
}

#[tokio::test]
async fn input_tools_reach_the_backend_with_defaults_applied() {
    let (server, fake) = new_server();
    create(&server, "input").await;

    call_ok(
        &server,
        "tap",
        json!({"id": "input", "x": 10.5, "y": 20.5, "duration_ms": 80}),
    )
    .await;
    call_ok(
        &server,
        "swipe",
        json!({
            "id": "input", "from_x": 500, "from_y": 1800, "to_x": 500, "to_y": 400,
            "waypoints": [{"x": 500, "y": 1100}]
        }),
    )
    .await;
    call_ok(
        &server,
        "long_press",
        json!({"id": "input", "x": 300, "y": 300}),
    )
    .await;
    call_ok(
        &server,
        "drag",
        json!({"id": "input", "from_x": 100, "from_y": 100, "to_x": 900, "to_y": 900}),
    )
    .await;
    call_ok(
        &server,
        "type_text",
        json!({"id": "input", "text": "héllo 世界", "submit": true}),
    )
    .await;
    call_ok(&server, "key_event", json!({"id": "input", "key": "home"})).await;
    call_ok(&server, "multi_touch", json!({
        "id": "input",
        "strokes": [
            {"pointer_id": 0, "points": [{"x": 400, "y": 1000}, {"x": 300, "y": 1100}]},
            {"pointer_id": 1, "points": [{"x": 600, "y": 1000}, {"x": 700, "y": 1100}], "start_delay_ms": 20, "duration_ms": 400}
        ]
    })).await;

    fake.with_state(|s| {
        let r = &s.records;
        assert_eq!(r.taps.len(), 1);
        assert_eq!(r.taps[0].1.duration_ms, Some(80));
        assert_eq!(r.swipes[0].1.duration_ms, 300); // default
        assert_eq!(r.swipes[0].1.waypoints.len(), 1);
        assert_eq!(r.swipes[0].1.waypoints[0].y, 1100.0);
        assert_eq!(r.long_presses[0].1.duration_ms, 800); // default
        assert_eq!(r.drags[0].1.hold_ms, 200);
        assert_eq!(r.drags[0].1.duration_ms, 600);
        assert_eq!(r.drags[0].1.release_hold_ms, 100);
        assert_eq!(r.typed[0].1.text, "héllo 世界");
        assert!(r.typed[0].1.submit);
        assert_eq!(r.keys[0].1.key, "home");
        let mt = &r.multi_touches[0].1;
        assert_eq!(mt.strokes.len(), 2);
        assert_eq!(mt.strokes[1].start_delay_ms, 20);
        assert_eq!(mt.strokes[1].duration_ms, 400);
        assert_eq!(mt.strokes[0].duration_ms, 300); // default
    });
}

#[tokio::test]
async fn shell_and_files_round_trip() {
    let (server, _) = new_server();
    create(&server, "files").await;

    let out = call_ok(
        &server,
        "shell",
        json!({"id": "files", "command": "getprop ro.build.version.sdk"}),
    )
    .await;
    assert_eq!(structured(&out)["exit_code"], 0);
    assert_eq!(
        structured(&out)["stdout"],
        "ok:getprop ro.build.version.sdk\n"
    );
    assert_eq!(structured(&out)["stderr"], "");
    assert_eq!(structured(&out)["truncated"], false);

    // Non-zero exit is a successful tool call with exit_code 1 + stderr.
    let out = call_ok(
        &server,
        "shell",
        json!({"id": "files", "command": "fail please"}),
    )
    .await;
    assert!(!is_error(&out));
    assert_eq!(structured(&out)["exit_code"], 1);
    assert_eq!(structured(&out)["stderr"], "boom\n");

    let payload = b"hello world";
    let pushed = call_ok(
        &server,
        "push_file",
        json!({"id": "files", "remote_path": "/sdcard/hello.txt", "content_base64": STANDARD.encode(payload), "mode": 420}),
    )
    .await;
    assert_eq!(structured(&pushed)["path"], "/sdcard/hello.txt");
    assert_eq!(structured(&pushed)["size"], 11);
    assert_eq!(structured(&pushed)["mode"], 420);

    let pulled = call_ok(
        &server,
        "pull_file",
        json!({"id": "files", "remote_path": "/sdcard/hello.txt"}),
    )
    .await;
    assert_eq!(structured(&pulled)["size"], 11);
    assert_eq!(structured(&pulled)["truncated"], false);
    assert_eq!(structured(&pulled)["encoding"], "base64");
    let data = STANDARD
        .decode(structured(&pulled)["data_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(data, payload);
    // Raw bytes are not emitted as a JSON array.
    assert!(structured(&pulled).get("data").is_none());

    // max_bytes truncates.
    let pulled = call_ok(
        &server,
        "pull_file",
        json!({"id": "files", "remote_path": "/sdcard/hello.txt", "max_bytes": 5}),
    )
    .await;
    assert_eq!(structured(&pulled)["truncated"], true);
    assert_eq!(structured(&pulled)["size"], 11);
    let data = STANDARD
        .decode(structured(&pulled)["data_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(data, b"hello");

    let (code, _, _) = call_err(
        &server,
        "pull_file",
        json!({"id": "files", "remote_path": "/nope"}),
    )
    .await;
    assert_eq!(code, "not_found");

    // Missing host APK path surfaces as not_found from the backend.
    let (code, _, _) = call_err(
        &server,
        "install_apk",
        json!({"id": "files", "apk_path": "/definitely/not/here.apk"}),
    )
    .await;
    assert_eq!(code, "not_found");
}

#[tokio::test]
async fn environment_tools_drive_sensors_battery_location_network() {
    let (server, fake) = new_server();
    create(&server, "env").await;

    call_ok(
        &server,
        "set_location",
        json!({
            "id": "env", "latitude": 37.422, "longitude": -122.084,
            "altitude_m": 10.0, "accuracy_m": 5.0, "speed_mps": 0.0, "bearing_deg": 90.0
        }),
    )
    .await;
    call_ok(
        &server,
        "set_sensor",
        json!({
            "id": "env", "sensor": "accelerometer", "values": [0.0, 9.81, 0.0]
        }),
    )
    .await;
    call_ok(
        &server,
        "set_sensor",
        json!({
            "id": "env", "sensor": "gyroscope", "values": [0.1, 0.2, 0.3], "enabled": false
        }),
    )
    .await;
    call_ok(
        &server,
        "set_battery",
        json!({"id": "env", "level": 55, "status": "discharging", "temperature_c": 30.5}),
    )
    .await;
    call_ok(
        &server,
        "set_network",
        json!({
            "id": "env", "profile": "lte", "latency_ms": 120, "throughput_kbps": 5000,
            "packet_loss_pct": 2, "wifi_enabled": false
        }),
    )
    .await;
    call_ok(&server, "reset_network", json!({"id": "env"})).await;

    fake.with_state(|s| {
        let r = &s.records;
        let loc = &r.locations[0].1;
        assert_eq!(loc.latitude, 37.422);
        assert_eq!(loc.longitude, -122.084);
        assert_eq!(loc.bearing_deg, Some(90.0));
        assert_eq!(r.sensors.len(), 2);
        assert_eq!(r.sensors[0].1.sensor, aemu_core::SensorKind::Accelerometer);
        assert_eq!(r.sensors[0].1.values, vec![0.0, 9.81, 0.0]);
        assert!(r.sensors[0].1.enabled);
        assert_eq!(r.sensors[1].1.sensor, aemu_core::SensorKind::Gyroscope);
        assert!(!r.sensors[1].1.enabled);
        let bat = &r.batteries[0].1;
        assert_eq!(bat.level, 55);
        assert_eq!(bat.status, aemu_core::ChargingState::Discharging);
        assert_eq!(bat.temperature_c, Some(30.5));
        let net = &r.networks[0].1;
        assert_eq!(net.profile, Some(aemu_core::NetworkProfile::Lte));
        assert_eq!(net.latency_ms, Some(120));
        assert_eq!(net.throughput_kbps, Some(5000));
        assert_eq!(net.packet_loss_pct, Some(2));
        assert_eq!(net.wifi_enabled, Some(false));
        assert_eq!(net.cellular_enabled, None);
        assert_eq!(r.network_resets, vec!["env".to_string()]);
    });
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

#[tokio::test]
async fn screenshot_resource_lists_and_reads_latest_png() {
    let (server, _) = new_server();
    create(&server, "res").await;

    let templates = rpc(&server, "resources/templates/list", json!({})).await;
    assert_eq!(
        templates["result"]["resourceTemplates"][0]["uriTemplate"],
        "aemu://instances/{id}/screenshot"
    );

    let listed = rpc(&server, "resources/list", json!({})).await;
    let resources = listed["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0]["uri"], "aemu://instances/res/screenshot");
    assert_eq!(resources[0]["mimeType"], "image/png");

    let read = rpc(
        &server,
        "resources/read",
        json!({"uri": "aemu://instances/res/screenshot"}),
    )
    .await;
    let content = &read["result"]["contents"][0];
    assert_eq!(content["uri"], "aemu://instances/res/screenshot");
    assert_eq!(content["mimeType"], "image/png");
    let blob = STANDARD.decode(content["blob"].as_str().unwrap()).unwrap();
    assert!(blob.starts_with(b"\x89PNG"));

    // Malformed or unknown resource URIs are -32002 resource-not-found errors.
    let bad = rpc(
        &server,
        "resources/read",
        json!({"uri": "aemu://instances/res/other"}),
    )
    .await;
    assert_eq!(bad["error"]["code"], -32002);
    let bad = rpc(
        &server,
        "resources/read",
        json!({"uri": "http://example.com/x"}),
    )
    .await;
    assert_eq!(bad["error"]["code"], -32002);
    let bad = rpc(
        &server,
        "resources/read",
        json!({"uri": "aemu://instances/ghost/screenshot"}),
    )
    .await;
    assert_eq!(bad["error"]["code"], -32002);
    let bad = rpc(&server, "resources/read", json!({})).await;
    assert_eq!(bad["error"]["code"], -32602);

    assert_eq!(
        aemu_mcp::screenshot_uri("abc"),
        "aemu://instances/abc/screenshot"
    );
    assert_eq!(
        aemu_mcp::parse_screenshot_uri("aemu://instances/abc/screenshot").as_deref(),
        Some("abc")
    );
    assert_eq!(
        aemu_mcp::parse_screenshot_uri("aemu://instances/a%20b/screenshot").as_deref(),
        Some("a b")
    );
    assert_eq!(
        aemu_mcp::parse_screenshot_uri("aemu://instances//screenshot"),
        None
    );
    assert_eq!(
        aemu_mcp::parse_screenshot_uri("aemu://instances/a/b/screenshot"),
        None
    );
}

// ---------------------------------------------------------------------------
// Transports
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_transport_end_to_end() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let fake = Arc::new(FakeControl::new());
    let control: Arc<dyn AgentControl> = fake;
    let (client, server_side) = tokio::io::duplex(512 * 1024);
    let (server_read, server_write) = tokio::io::split(server_side);
    let task = tokio::spawn(aemu_mcp::serve_stream(control, server_read, server_write));

    let (client_read, mut client_write) = tokio::io::split(client);
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "stdio-test", "version": "1"}}}).to_string(),
        // notification: no response expected
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        // blank line: ignored
        String::new(),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).to_string(),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "health", "arguments": {}}}).to_string(),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "create_instance", "arguments": {"name": "stdio-inst"}}}).to_string(),
        // invalid JSON → parse error with id null
        "{not json".to_string(),
    ];
    for r in &requests {
        client_write.write_all(r.as_bytes()).await.unwrap();
        client_write.write_all(b"\n").await.unwrap();
    }
    client_write.flush().await.unwrap();
    client_write.shutdown().await.unwrap(); // EOF ends the server loop
    drop(client_write);

    let mut lines = BufReader::new(client_read).lines();
    let mut responses = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        responses.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    task.await.unwrap().unwrap();

    // 5 responses: init, tools/list, health, create_instance, parse error.
    assert_eq!(responses.len(), 5, "responses: {responses:#?}");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "aemu");
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(
        responses[1]["result"]["tools"].as_array().unwrap().len(),
        40
    );
    assert_eq!(responses[2]["id"], 3);
    assert_eq!(responses[2]["result"]["structuredContent"]["ok"], true);
    assert_eq!(responses[3]["id"], 4);
    assert_eq!(
        responses[3]["result"]["structuredContent"]["id"],
        "stdio-inst"
    );
    assert_eq!(responses[4]["id"], Value::Null);
    assert_eq!(responses[4]["error"]["code"], -32700);
}

async fn raw_http(addr: std::net::SocketAddr, request: &str) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

fn post_body(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
}

#[tokio::test]
async fn http_transport_end_to_end_with_dashboard() {
    let fake = Arc::new(FakeControl::new());
    let control: Arc<dyn AgentControl> = fake;
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_listener.local_addr().unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
    let server_task = tokio::spawn(aemu_mcp::serve_listener(listener, control));

    // initialize
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "http-test", "version": "1"}}}).to_string();
    let (status, head, resp_body) = raw_http(addr, &post_body("/mcp", &body)).await;
    assert_eq!(status, 200, "{head}\n{resp_body}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/json")
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("access-control-allow-origin: *")
    );
    let v: Value = serde_json::from_str(&resp_body).unwrap();
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"]["serverInfo"]["name"], "aemu");
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");

    // notification → 202 with empty body
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
    let (status, _, resp_body) = raw_http(addr, &post_body("/mcp", &note)).await;
    assert_eq!(status, 202);
    assert!(resp_body.is_empty());

    // create an instance whose name needs HTML escaping
    let body = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "create_instance", "arguments": {"name": "<script>alert(1)</script>"}}}).to_string();
    let (status, _, resp_body) = raw_http(addr, &post_body("/mcp", &body)).await;
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&resp_body).unwrap();
    assert_eq!(
        v["result"]["structuredContent"]["name"],
        "<script>alert(1)</script>"
    );

    // invalid JSON → 400 with parse-error envelope
    let (status, _, resp_body) = raw_http(addr, &post_body("/mcp", "{oops")).await;
    assert_eq!(status, 400);
    let v: Value = serde_json::from_str(&resp_body).unwrap();
    assert_eq!(v["error"]["code"], -32700);

    // empty body → 400
    let (status, _, _) = raw_http(addr, &post_body("/mcp", "")).await;
    assert_eq!(status, 400);

    // GET /mcp → 405 with Allow header; DELETE /mcp → 200
    let (status, head, _) = raw_http(addr, &get("/mcp")).await;
    assert_eq!(status, 405);
    assert!(head.to_ascii_lowercase().contains("allow: post, delete"));
    let (status, _, _) = raw_http(
        addr,
        "DELETE /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);

    // OPTIONS preflight → 204
    let (status, head, _) = raw_http(
        addr,
        "OPTIONS /mcp HTTP/1.1\r\nHost: localhost\r\nAccess-Control-Request-Method: POST\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 204);
    assert!(
        head.to_ascii_lowercase()
            .contains("access-control-allow-methods")
    );

    // GET /health
    let (status, _, resp_body) = raw_http(addr, &get("/health")).await;
    assert_eq!(status, 200);
    let h: Value = serde_json::from_str(&resp_body).unwrap();
    assert_eq!(h["ok"], true);
    assert_eq!(h["instances"], 1);

    // GET / dashboard renders instances with escaped names and a refresh
    let (status, head, html) = raw_http(addr, &get("/")).await;
    assert_eq!(status, 200);
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: text/html")
    );
    assert!(html.contains("AEMU dashboard"));
    assert!(html.contains("http-equiv=\"refresh\""));
    assert!(
        html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "name must be HTML-escaped"
    );
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("android_avd"));

    // 404
    let (status, _, resp_body) = raw_http(addr, &get("/nope")).await;
    assert_eq!(status, 404);
    assert!(resp_body.contains("not found"));

    // Oversized Content-Length is rejected before reading the body.
    let (status, _, _) = raw_http(
        addr,
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 999999999999\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 413);

    server_task.abort();
}
