use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_config::{load_board_file, parse_board_toml, validate_board};
use microemu_core::CpuBackendRegistry;
use microemu_machine::Machine;
use microemu_server::{
    McpServer, McpServerConfig, SKILL_MD, UploadStorageMode, serve_http_on_listener,
    serve_mcp_http_on_listener, serve_mcp_http_on_listener_with_shutdown, serve_stdio_io,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn workspace_boards_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards")
}

fn build_offline_stopwatch() -> Machine {
    let cpus = CpuBackendRegistry::with_builtins();
    let cfg = load_board_file(&workspace_boards_dir().join("m5-stopwatch.toml"))
        .expect("load m5-stopwatch.toml");
    Machine::build_offline(cfg, &cpus).expect("build offline m5-stopwatch")
}

async fn run_stdio_exchange(server: Arc<McpServer>, requests: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for req in requests {
        input.push_str(&serde_json::to_string(req).unwrap());
        input.push('\n');
    }
    let reader = BufReader::new(input.as_bytes());
    let mut output = Vec::new();
    serve_stdio_io(server, reader, &mut output)
        .await
        .expect("serve_stdio_io");

    let text = String::from_utf8(output).expect("utf8 stdout");
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid json-rpc response line"))
        .collect()
}

#[tokio::test]
async fn stdio_protocol_tools_resources_prompts_and_offline_session() {
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));

    let attached_id = server
        .attach_offline_session(Some("offline-watch".to_string()), build_offline_stopwatch())
        .await
        .expect("attach offline-watch");
    assert_eq!(attached_id, "offline-watch");

    let tmp_dir = std::env::temp_dir().join(format!(
        "microemu-server-stdio-test-{}",
        std::process::id()
    ));
    let saved_board_path = tmp_dir.join("validated-board.toml");
    let saved_shot_path = tmp_dir.join("shots").join("watch.png");

    let valid_custom_toml = r#"
[board]
id = "custom-test"
name = "Custom Test Board"
manufacturer = "Test"
description = "Minimal valid test board"

[soc]
chip = "esp32s3"
flash_mb = 16
psram_mb = 8
psram_mode = "octal"

[buses.i2c.sys]
sda = 12
scl = 11

[[peripherals]]
id = "imu"
type = "bmi270"
i2c_bus = "sys"
address = 0x68

[[peripherals]]
id = "btn_main"
type = "button"
pin = 0
"#;

    let invalid_custom_toml = r#"
[board]
id = "bad-board"
name = "Bad Board"
manufacturer = "Test"

[soc]
chip = "esp32s3"

[[peripherals]]
id = "imu"
type = "bmi270"
i2c_bus = "missing_bus"
address = 0x68
"#;

    let requests = vec![
        // 1. initialize
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.1.0" }
            }
        }),
        // notification (no response expected)
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
        // 2. ping
        json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        // 3. tools/list
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
        // 4. resources/list
        json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" }),
        // 5. resources/read SKILL.md
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "resources/read",
            "params": { "uri": "skill://microemu/SKILL.md" }
        }),
        // 6. resources/read active screenshot
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "resources/read",
            "params": { "uri": "microemu://session/active/screenshot.png" }
        }),
        // 7. prompts/list
        json!({ "jsonrpc": "2.0", "id": 7, "method": "prompts/list" }),
        // 8. prompts/get
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "prompts/get",
            "params": { "name": "microemu-skill", "arguments": { "topic": "debug" } }
        }),
        // 9. get_skill
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "get_skill", "arguments": { "section": "configure" } }
        }),
        // 10. list_boards
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "list_boards", "arguments": {} }
        }),
        // 11. list_cpus
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "list_cpus", "arguments": {} }
        }),
        // 12. inspect_board
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": { "name": "inspect_board", "arguments": { "board": "m5-stopwatch" } }
        }),
        // 13. validate_board_config (valid + save)
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "validate_board_config",
                "arguments": {
                    "toml_content": valid_custom_toml,
                    "save_path": saved_board_path.to_string_lossy()
                }
            }
        }),
        // 14. validate_board_config (invalid -> isError: true)
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "validate_board_config",
                "arguments": { "toml_content": invalid_custom_toml }
            }
        }),
        // 15. get_state
        json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": "get_state",
                "arguments": { "include_uart": true, "include_events": true }
            }
        }),
        // 16. screenshot (+ save_path)
        json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {
                "name": "screenshot",
                "arguments": {
                    "wait_idle": true,
                    "save_path": saved_shot_path.to_string_lossy()
                }
            }
        }),
        // 17. touch (auto-resolves primary_touch_id)
        json!({
            "jsonrpc": "2.0",
            "id": 17,
            "method": "tools/call",
            "params": {
                "name": "touch",
                "arguments": { "action": "tap", "x": 200, "y": 210, "duration_ms": 60 }
            }
        }),
        // 18. button
        json!({
            "jsonrpc": "2.0",
            "id": 18,
            "method": "tools/call",
            "params": {
                "name": "button",
                "arguments": { "peripheral_id": "btn_a", "action": "click", "duration_ms": 90 }
            }
        }),
        // 19. send_peripheral_command (IMU override)
        json!({
            "jsonrpc": "2.0",
            "id": 19,
            "method": "tools/call",
            "params": {
                "name": "send_peripheral_command",
                "arguments": {
                    "peripheral_id": "imu",
                    "command": {
                        "cmd": "set_imu",
                        "ax": 0.25, "ay": -0.5, "az": 0.9,
                        "gx": 1.0, "gy": 2.0, "gz": 3.0
                    }
                }
            }
        }),
        // 20. get_state filtered to imu
        json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "get_state",
                "arguments": { "peripheral_id": "imu" }
            }
        }),
        // 21. list_sessions
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": { "name": "list_sessions", "arguments": {} }
        }),
        // 22. stop_machine
        json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": { "name": "stop_machine", "arguments": {} }
        }),
        // 23. list_sessions after stop
        json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": { "name": "list_sessions", "arguments": {} }
        }),
        // 24. unknown method -> -32601
        json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "no/such/method"
        }),
    ];

    let responses = run_stdio_exchange(server, &requests).await;
    // 24 requests with IDs, 1 notification without ID => 24 responses.
    assert_eq!(responses.len(), 24);

    let by_id = |id: u64| -> &Value {
        responses
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("missing response for id {id}"))
    };

    // 1. initialize
    let init = &by_id(1)["result"];
    assert_eq!(init["protocolVersion"], "2025-03-26");
    assert_eq!(init["serverInfo"]["name"], "microemu");
    assert!(
        init["instructions"]
            .as_str()
            .unwrap()
            .contains("skill://microemu/SKILL.md")
    );

    // 2. ping
    assert_eq!(by_id(2)["result"], json!({}));

    // 3. tools/list
    let tools = by_id(3)["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for expected in [
        "get_skill",
        "list_boards",
        "list_cpus",
        "inspect_board",
        "validate_board_config",
        "start_machine",
        "list_sessions",
        "stop_machine",
        "reset_machine",
        "control_command",
        "screenshot",
        "get_state",
        "get_crash_report",
        "get_uart_logs",
        "get_event_logs",
        "wait_for_uart",
        "wait_for_display",
        "touch",
        "button",
        "send_peripheral_command",
        "sd_list_files",
        "sd_read_file",
        "sd_write_file",
        "sd_delete_file",
    ] {
        assert!(tool_names.contains(&expected), "missing tool {expected}");
    }

    // 4. resources/list
    let resources = by_id(4)["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 5);

    // 5. resources/read SKILL.md
    let skill_res = &by_id(5)["result"]["contents"][0];
    assert_eq!(skill_res["mimeType"], "text/markdown");
    assert_eq!(skill_res["text"].as_str().unwrap(), SKILL_MD);

    // 6. resources/read active screenshot.png
    let shot_res = &by_id(6)["result"]["contents"][0];
    assert_eq!(shot_res["mimeType"], "image/png");
    let shot_blob = BASE64_STANDARD
        .decode(shot_res["blob"].as_str().unwrap())
        .expect("decode base64 blob");
    assert!(shot_blob.starts_with(PNG_SIG));

    // 7. prompts/list & 8. prompts/get
    assert_eq!(by_id(7)["result"]["prompts"][0]["name"], "microemu-skill");
    let prompt_text = by_id(8)["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(prompt_text.contains("How to Debug ESP32 Programs"));

    // 9. get_skill section
    let cfg_skill = by_id(9)["result"]["content"][0]["text"].as_str().unwrap();
    assert!(cfg_skill.contains("How to Configure a Device (Board TOML)"));
    assert!(cfg_skill.contains("ed047tc1"));

    // 10. list_boards
    let boards_json: Value =
        serde_json::from_str(by_id(10)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(boards_json["count"].as_u64().unwrap() >= 6);

    // 11. list_cpus
    let cpus_json: Value =
        serde_json::from_str(by_id(11)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(
        cpus_json["cpus"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "esp32s3")
    );

    // 12. inspect_board
    let inspect_json: Value =
        serde_json::from_str(by_id(12)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(inspect_json["board"]["id"], "m5-stopwatch");

    // 13. validate_board_config valid + save_path
    let val_ok = &by_id(13)["result"];
    assert!(val_ok.get("isError").is_none());
    let val_ok_json: Value =
        serde_json::from_str(val_ok["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(val_ok_json["valid"], true);
    assert_eq!(val_ok_json["board_id"], "custom-test");
    assert!(saved_board_path.exists());

    // 14. validate_board_config invalid -> isError: true
    let val_err = &by_id(14)["result"];
    assert_eq!(val_err["isError"], true);

    // 15. get_state
    let state_json: Value =
        serde_json::from_str(by_id(15)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(state_json["session_id"], "offline-watch");
    assert_eq!(state_json["board"]["id"], "m5-stopwatch");
    assert!(state_json["uart_lines"].is_array());
    assert!(state_json["event_log"].is_array());

    // 16. screenshot -> text metadata + base64 PNG image + saved file
    let shot_content = by_id(16)["result"]["content"].as_array().unwrap();
    assert_eq!(shot_content.len(), 2);
    assert_eq!(shot_content[0]["type"], "text");
    assert_eq!(shot_content[1]["type"], "image");
    assert_eq!(shot_content[1]["mimeType"], "image/png");
    let shot_meta: Value =
        serde_json::from_str(shot_content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(shot_meta["peripheral_id"], "amoled");
    assert_eq!(shot_meta["width"], 468);
    assert_eq!(shot_meta["height"], 468);
    let shot_bytes = BASE64_STANDARD
        .decode(shot_content[1]["data"].as_str().unwrap())
        .expect("decode png");
    assert!(shot_bytes.starts_with(PNG_SIG));
    let disk_bytes = tokio::fs::read(&saved_shot_path)
        .await
        .expect("read saved screenshot");
    assert_eq!(disk_bytes, shot_bytes);

    // 17. touch & 18. button & 19. send_peripheral_command
    assert!(by_id(17)["result"].get("isError").is_none());
    let touch_json: Value =
        serde_json::from_str(by_id(17)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(touch_json["peripheral_id"], "touch");

    assert!(by_id(18)["result"].get("isError").is_none());
    assert!(by_id(19)["result"].get("isError").is_none());

    // 20. verify IMU state updated by offline apply_command_sync
    let imu_state: Value =
        serde_json::from_str(by_id(20)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(imu_state["peripherals"].as_array().unwrap().len(), 1);
    assert_eq!(imu_state["peripherals"][0]["id"], "imu");

    // 21. list_sessions
    let sess_before: Value =
        serde_json::from_str(by_id(21)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(sess_before["count"], 1);
    assert_eq!(sess_before["active_session"], "offline-watch");

    // 22. stop_machine & 23. list_sessions empty
    let stopped: Value =
        serde_json::from_str(by_id(22)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(stopped["stopped"], true);
    let sess_after: Value =
        serde_json::from_str(by_id(23)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(sess_after["count"], 0);

    // 24. unknown method -> -32601
    assert_eq!(by_id(24)["error"]["code"], -32601);

    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header separator");
    let header_str = std::str::from_utf8(&raw[..header_end]).unwrap();
    let mut lines = header_str.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body = raw[header_end + 4..].to_vec();
    HttpResponse {
        status,
        headers,
        body,
    }
}

#[tokio::test]
async fn http_streamable_health_and_skill_endpoints() {
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));
    server
        .attach_offline_session(Some("http-watch".to_string()), build_offline_stopwatch())
        .await
        .expect("attach http-watch");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = serve_http_on_listener(listener, server, "/mcp").await;
    });

    // 1. GET /health
    let health = http_request(addr, "GET", "/health", &[], b"").await;
    assert_eq!(health.status, 200);
    let hval: Value = serde_json::from_slice(&health.body).unwrap();
    assert_eq!(hval["status"], "ok");
    assert_eq!(hval["service"], "microemu-server");
    assert_eq!(hval["upload_storage"], "ram");
    assert_eq!(hval["active_ws_sessions"], 0);
    assert_eq!(hval["mcp_http_sessions"], 0);
    assert_eq!(hval["session_count"], 1);

    // 2. GET /skill and GET /SKILL.md
    for path in ["/skill", "/SKILL.md"] {
        let resp = http_request(addr, "GET", path, &[], b"").await;
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.headers.get("content-type").map(String::as_str),
            Some("text/markdown; charset=utf-8")
        );
        assert_eq!(std::str::from_utf8(&resp.body).unwrap(), SKILL_MD);
    }

    // 3. Streamable HTTP: initialize -> assigns Mcp-Session-Id
    let init_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26" }
    }))
    .unwrap();
    let init_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &init_body,
    )
    .await;
    assert_eq!(init_resp.status, 200);
    let mcp_sid = init_resp
        .headers
        .get("mcp-session-id")
        .expect("Mcp-Session-Id header")
        .clone();
    assert!(!mcp_sid.is_empty());
    let init_val: Value = serde_json::from_slice(&init_resp.body).unwrap();
    assert_eq!(init_val["result"]["protocolVersion"], "2025-03-26");

    // 4. Streamable HTTP: notification -> 202 Accepted
    let notif_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }))
    .unwrap();
    let notif_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &mcp_sid),
        ],
        &notif_body,
    )
    .await;
    assert_eq!(notif_resp.status, 202);

    // 5. Streamable HTTP: tools/call get_skill & screenshot
    let skill_call = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "get_skill", "arguments": { "section": "overview" } }
    }))
    .unwrap();
    let skill_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &mcp_sid),
        ],
        &skill_call,
    )
    .await;
    assert_eq!(skill_resp.status, 200);
    let skill_val: Value = serde_json::from_slice(&skill_resp.body).unwrap();
    assert!(
        skill_val["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Quick Workflow & MCP Tool Overview")
    );

    let shot_call = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "screenshot", "arguments": {} }
    }))
    .unwrap();
    // Stateless call (no Mcp-Session-Id) targets base_server owning http-watch.
    let shot_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &shot_call,
    )
    .await;
    assert_eq!(shot_resp.status, 200);
    let shot_val: Value = serde_json::from_slice(&shot_resp.body).unwrap();
    let img_b64 = shot_val["result"]["content"][1]["data"].as_str().unwrap();
    let img_bytes = BASE64_STANDARD.decode(img_b64).unwrap();
    assert!(img_bytes.starts_with(PNG_SIG));

    // 6. DELETE /mcp
    let del_resp = http_request(
        addr,
        "DELETE",
        "/mcp",
        &[("Mcp-Session-Id", &mcp_sid)],
        b"",
    )
    .await;
    assert_eq!(del_resp.status, 200);
    let del_val: Value = serde_json::from_slice(&del_resp.body).unwrap();
    assert_eq!(del_val["ok"], true);
    assert_eq!(del_val["deleted"], true);

    // 6b. POST /mcp with deleted Mcp-Session-Id -> 404 Not Found
    let stale_ping = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "ping"
    }))
    .unwrap();
    let stale_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &mcp_sid),
        ],
        &stale_ping,
    )
    .await;
    assert_eq!(stale_resp.status, 404);

    // 6c. POST /mcp with unknown Mcp-Session-Id -> 404 Not Found
    let unknown_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", "mcp-does-not-exist"),
        ],
        &stale_ping,
    )
    .await;
    assert_eq!(unknown_resp.status, 404);

    // 6d. Stateless POST /mcp without Mcp-Session-Id -> 200 OK without issuing a session header
    let stateless_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &stale_ping,
    )
    .await;
    assert_eq!(stateless_resp.status, 200);
    assert!(!stateless_resp.headers.contains_key("mcp-session-id"));

    // 7. SSE endpoints must not exist: /sse and /messages return 404, GET /mcp returns 405
    let sse_resp = http_request(addr, "GET", "/sse", &[], &[]).await;
    assert_eq!(sse_resp.status, 404);
    let msg_resp = http_request(addr, "POST", "/messages?sessionId=test", &[], &[]).await;
    assert_eq!(msg_resp.status, 404);
    let get_mcp = http_request(addr, "GET", "/mcp", &[], &[]).await;
    assert_eq!(get_mcp.status, 405);

    server_task.abort();
}


#[test]
fn skill_md_custom_board_toml_is_valid_and_has_no_mcp_setup_noise() {
    // Must not teach MCP server startup/installation/transport setup.
    for forbidden in [
        "mcpServers",
        "--transport",
        "--print-skill",
        "--export-skill",
        "microemu mcp",
        "/api/screenshot",
    ] {
        assert!(
            !SKILL_MD.contains(forbidden),
            "SKILL_MD should not contain MCP server setup noise: {forbidden:?}"
        );
    }

    // m5-stopwatch resolution must match boards/m5-stopwatch.toml (468x468).
    assert!(SKILL_MD.contains("468×468") || SKILL_MD.contains("468x468"));
    assert!(!SKILL_MD.contains("466×466") && !SKILL_MD.contains("466x466"));

    // Extract the full custom board TOML block (containing `[board]`) from SKILL_MD and validate it.
    let mut toml_blocks = Vec::new();
    let mut rest = SKILL_MD;
    while let Some(start) = rest.find("```toml\n") {
        let after_fence = &rest[start + "```toml\n".len()..];
        let end = after_fence
            .find("\n```")
            .expect("closing fence for toml block in SKILL_MD");
        toml_blocks.push(&after_fence[..end]);
        rest = &after_fence[end + 4..];
    }

    let custom_board_toml = toml_blocks
        .into_iter()
        .find(|block| block.contains("[board]") && block.contains("[soc]"))
        .expect("SKILL_MD must include a complete custom board ```toml example");

    let cfg = parse_board_toml(custom_board_toml)
        .expect("SKILL_MD custom board TOML must parse cleanly");
    let cpus = CpuBackendRegistry::with_builtins();
    let backend = cpus
        .get(&cfg.soc.chip)
        .expect("SKILL_MD custom board chip must be a registered CPU backend");
    validate_board(&cfg, backend)
        .expect("SKILL_MD custom board TOML must pass validate_board");
    Machine::build_offline(cfg, &cpus)
        .expect("SKILL_MD custom board TOML must instantiate all peripherals offline");
}

#[tokio::test]
async fn monotonic_uart_cursor_across_wrap_and_wait_for_uart_next_line() {
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));

    let machine = build_offline_stopwatch();
    let handle = machine.handle();
    server
        .attach_offline_session(Some("uart-wrap".to_string()), machine)
        .await
        .expect("attach uart-wrap");

    // Push 2050 lines so the 2000-line ring buffer wraps and drops the first 50 lines.
    for i in 0..2050u64 {
        handle.push_uart_line(format!("boot-line-{i}"));
    }

    // 1. Reading from cursor 0 reports monotonic total=2050, dropped=50, next_line=2050.
    let resp1 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_uart_logs",
                "arguments": { "session_id": "uart-wrap", "since_line": 0 }
            }
        }))
        .await
        .expect("get_uart_logs reply");
    let body1: Value =
        serde_json::from_str(resp1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body1["total_lines"], 2050);
    assert_eq!(body1["dropped_lines"], 50);
    assert_eq!(body1["next_line"], 2050);
    assert_eq!(body1["matched_count"], 2000);
    let lines1 = body1["lines"].as_array().unwrap();
    assert_eq!(lines1.first().unwrap(), "boot-line-50");
    assert_eq!(lines1.last().unwrap(), "boot-line-2049");

    // 2. Push 3 more lines (indices 2050, 2051, 2052) and read from previous next_line=2050.
    handle.push_uart_line("MILESTONE_A");
    handle.push_uart_line("after-a-1");
    handle.push_uart_line("MILESTONE_B");

    let resp2 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_uart_logs",
                "arguments": { "session_id": "uart-wrap", "since_line": 2050 }
            }
        }))
        .await
        .expect("incremental get_uart_logs reply");
    let body2: Value =
        serde_json::from_str(resp2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body2["total_lines"], 2053);
    assert_eq!(body2["dropped_lines"], 53);
    assert_eq!(body2["next_line"], 2053);
    assert_eq!(
        body2["lines"],
        json!(["MILESTONE_A", "after-a-1", "MILESTONE_B"])
    );

    // 3. wait_for_uart matching MILESTONE_A (index 2050) must return matched_line_index=2050
    //    and next_line=2051 (never skipping after-a-1 or MILESTONE_B!).
    let wait1 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "wait_for_uart",
                "arguments": {
                    "session_id": "uart-wrap",
                    "pattern": "MILESTONE_A",
                    "since_line": 2040,
                    "timeout_ms": 500
                }
            }
        }))
        .await
        .expect("wait_for_uart MILESTONE_A reply");
    let wbody1: Value =
        serde_json::from_str(wait1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wbody1["matched"], true);
    assert_eq!(wbody1["matched_line"], "MILESTONE_A");
    assert_eq!(wbody1["matched_line_index"], 2050);
    assert_eq!(wbody1["next_line"], 2051);
    assert_eq!(wbody1["total_lines"], 2053);
    assert_eq!(wbody1["dropped_lines"], 53);

    // 4. Subsequent wait_for_uart using next_line=2051 immediately finds MILESTONE_B at index 2052.
    let wait2 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "wait_for_uart",
                "arguments": {
                    "session_id": "uart-wrap",
                    "pattern": "MILESTONE_B",
                    "since_line": wbody1["next_line"],
                    "timeout_ms": 500
                }
            }
        }))
        .await
        .expect("wait_for_uart MILESTONE_B reply");
    let wbody2: Value =
        serde_json::from_str(wait2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wbody2["matched"], true);
    assert_eq!(wbody2["matched_line"], "MILESTONE_B");
    assert_eq!(wbody2["matched_line_index"], 2052);
    assert_eq!(wbody2["next_line"], 2053);
}

#[tokio::test]
async fn jsonrpc_missing_method_and_response_objects_and_duplicate_session_id() {
    let server = McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    });

    // Empty object `{}` -> JSON-RPC -32600 Invalid Request with id=null.
    let empty_reply = server
        .handle_value(json!({}))
        .await
        .expect("empty object must return Invalid Request error");
    assert_eq!(empty_reply["id"], Value::Null);
    assert_eq!(empty_reply["error"]["code"], -32600);

    // Object with id but missing method -> JSON-RPC -32600 echoing id.
    let no_method_reply = server
        .handle_value(json!({ "jsonrpc": "2.0", "id": 7 }))
        .await
        .expect("request without method must return Invalid Request error");
    assert_eq!(no_method_reply["id"], 7);
    assert_eq!(no_method_reply["error"]["code"], -32600);

    // JSON-RPC 2.0 response objects (having `result` or `error` without `method`) -> ignored (None).
    assert!(
        server
            .handle_value(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }))
            .await
            .is_none()
    );
    assert!(
        server
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "error": { "code": -32000, "message": "peer error" }
            }))
            .await
            .is_none()
    );

    // Duplicate session_id rejected in attach_offline_session.
    let sid = server
        .attach_offline_session(Some("dup-session".to_string()), build_offline_stopwatch())
        .await
        .expect("first attach succeeds");
    assert_eq!(sid, "dup-session");

    let dup_err = server
        .attach_offline_session(Some("dup-session".to_string()), build_offline_stopwatch())
        .await
        .unwrap_err();
    assert!(
        dup_err.to_string().contains("already exists"),
        "unexpected duplicate session error: {dup_err}"
    );
}

#[inline(never)]
fn mcp_crash_symbolize_target(v: u64) -> u64 {
    std::hint::black_box(v.wrapping_add(42))
}

fn mcp_runtime_addr_to_elf_vma(exe: &Path, runtime_addr: u64) -> u64 {
    let header = std::fs::read(exe).expect("read current_exe");
    let e_type = u16::from_le_bytes([header[16], header[17]]);
    if e_type != 3 {
        return runtime_addr;
    }
    let canon = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let canon_str = canon.to_string_lossy();
    let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let Some(range) = parts.next() else { continue };
        let _perms = parts.next();
        let Some(offset_hex) = parts.next() else { continue };
        let _dev = parts.next();
        let _inode = parts.next();
        let path = parts.collect::<Vec<_>>().join(" ");
        if offset_hex == "00000000" && path == canon_str {
            let start_hex = range.split('-').next().unwrap();
            let base = u64::from_str_radix(start_hex, 16).expect("parse map base");
            return runtime_addr.checked_sub(base).expect("addr >= pie base");
        }
    }
    panic!("could not find PIE base in /proc/self/maps");
}

#[tokio::test]
async fn get_crash_report_resymbolize_and_session_summary_crash_fields() {
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));

    let machine = build_offline_stopwatch();
    let handle = machine.handle();
    server
        .attach_offline_session(Some("crash-watch".to_string()), machine)
        .await
        .expect("attach crash-watch");

    // 1. Before crash -> crashed=false, crash=null
    let r0 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_crash_report",
                "arguments": { "session_id": "crash-watch" }
            }
        }))
        .await
        .expect("reply 1");
    let b0: Value = serde_json::from_str(r0["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b0["crashed"], false);
    assert!(b0["crash"].is_null());

    // 2. Push Guru Meditation + Backtrace pointing to real function in current_exe + stderr line
    assert_eq!(mcp_crash_symbolize_target(8), 50);
    let exe = std::env::current_exe().expect("current_exe");
    let vma = mcp_runtime_addr_to_elf_vma(&exe, mcp_crash_symbolize_target as *const () as usize as u64);

    handle.push_uart_line(
        "Guru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled.",
    );
    handle.push_uart_line(format!("PC      : 0x{vma:x}  EXCVADDR: 0x00000000"));
    handle.push_uart_line(format!("Backtrace: 0x{vma:x}:0x3fc91000"));
    handle.push_stderr_line("esp-emu: panic intercepted on core 0");

    // 3. get_crash_report without ELF -> detects crash, unsymbolized, includes logs
    let r1 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_crash_report",
                "arguments": { "session_id": "crash-watch" }
            }
        }))
        .await
        .expect("reply 2");
    let b1: Value = serde_json::from_str(r1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b1["crashed"], true);
    assert_eq!(b1["crash"]["symbolized"], false);
    assert!(b1["crash"]["reason"].as_str().unwrap().contains("LoadProhibited"));
    assert!(!b1["crash"]["uart_tail"].as_array().unwrap().is_empty());
    assert!(!b1["crash"]["stderr_tail"].as_array().unwrap().is_empty());

    // 4. get_crash_report with elf override & include_logs=false -> symbolized with real file:line and empty tails
    let r2 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "get_crash_report",
                "arguments": {
                    "session_id": "crash-watch",
                    "elf": exe.to_string_lossy(),
                    "include_logs": false
                }
            }
        }))
        .await
        .expect("reply 3");
    let b2: Value = serde_json::from_str(r2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b2["crashed"], true);
    assert_eq!(b2["crash"]["symbolized"], true);
    assert!(b2["crash"]["uart_tail"].as_array().unwrap().is_empty());
    assert!(b2["crash"]["stderr_tail"].as_array().unwrap().is_empty());
    let formatted = b2["crash"]["formatted"].as_str().unwrap();
    assert!(
        formatted.contains("mcp_crash_symbolize_target"),
        "expected symbolized function in formatted trace:\n{formatted}"
    );
    assert!(
        formatted.contains("mcp_server.rs:"),
        "expected source file:line in formatted trace:\n{formatted}"
    );

    // 5. list_sessions includes crashed, crash_reason, crash_summary
    let r3 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "list_sessions", "arguments": {} }
        }))
        .await
        .expect("reply 4");
    let b3: Value = serde_json::from_str(r3["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let sess = &b3["sessions"][0];
    assert_eq!(sess["crashed"], true);
    assert!(sess["crash_reason"].as_str().unwrap().contains("LoadProhibited"));
    assert!(sess["crash_summary"].as_str().unwrap().contains("=== CRASH REPORT ==="));

    // 6. get_state with include_stderr=true includes stderr_lines and last_crash
    let r4 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "get_state",
                "arguments": {
                    "session_id": "crash-watch",
                    "include_stderr": true,
                    "stderr_tail": 10
                }
            }
        }))
        .await
        .expect("reply 5");
    let b4: Value = serde_json::from_str(r4["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b4["stderr_total_lines"], 1);
    assert_eq!(
        b4["stderr_lines"].as_array().unwrap()[0],
        "esp-emu: panic intercepted on core 0"
    );
    assert!(b4["last_crash"].is_object());
}


#[tokio::test]
async fn mcp_sd_card_tools_on_offline_session() {
    let tmp_uploads = std::env::temp_dir().join(format!(
        "microemu-server-sd-tools-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_uploads);

    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Disk,
        uploads_dir: Some(tmp_uploads.clone()),
    }));

    server
        .attach_offline_session(Some("sd-watch".to_string()), build_offline_stopwatch())
        .await
        .expect("attach offline stopwatch");

    // 1. Before any write, sd_list_files reports attached: false cleanly.
    let r1 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "sd_list_files",
                "arguments": { "session_id": "sd-watch" }
            }
        }))
        .await
        .expect("reply 1");
    assert!(r1["result"]["isError"].is_null());
    let b1: Value = serde_json::from_str(r1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b1["attached"], false);
    assert_eq!(b1["entries"].as_array().unwrap().len(), 0);

    // 2. sd_write_file auto-creates & attaches a 64 MiB FAT32 SD image and writes UTF-8 text.
    let r2 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "sd_write_file",
                "arguments": {
                    "path": "/notes/hello.txt",
                    "content": "hello microemu sd!"
                }
            }
        }))
        .await
        .expect("reply 2");
    assert!(r2["result"]["isError"].is_null(), "err: {r2}");
    let b2: Value = serde_json::from_str(r2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b2["ok"], true);
    assert_eq!(b2["size"], 18);
    assert!(b2["sd_image"].as_str().is_some());
    assert!(b2["sd_upload_id"].as_str().is_some());

    // 3. sd_write_file with base64 binary payload.
    let raw_bin = [0x00u8, 0xff, 0x80, 0xfe, 0x42];
    let r3 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "sd_write_file",
                "arguments": {
                    "path": "/bin/raw.dat",
                    "content": BASE64_STANDARD.encode(raw_bin),
                    "encoding": "base64"
                }
            }
        }))
        .await
        .expect("reply 3");
    assert!(r3["result"]["isError"].is_null(), "err: {r3}");

    // 4. sd_list_files recursive lists directories and both files.
    let r4 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "sd_list_files",
                "arguments": { "path": "/", "recursive": true }
            }
        }))
        .await
        .expect("reply 4");
    let b4: Value = serde_json::from_str(r4["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b4["attached"], true);
    let paths: Vec<&str> = b4["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"/notes/hello.txt"), "entries: {paths:?}");
    assert!(paths.contains(&"/bin/raw.dat"), "entries: {paths:?}");

    // 5. sd_read_file auto-detects utf8 vs base64.
    let r5 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "sd_read_file",
                "arguments": { "path": "/notes/hello.txt" }
            }
        }))
        .await
        .expect("reply 5");
    let b5: Value = serde_json::from_str(r5["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b5["encoding"], "utf8");
    assert_eq!(b5["content"], "hello microemu sd!");

    let r6 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "sd_read_file",
                "arguments": { "path": "/bin/raw.dat" }
            }
        }))
        .await
        .expect("reply 6");
    let b6: Value = serde_json::from_str(r6["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b6["encoding"], "base64");
    assert_eq!(
        BASE64_STANDARD.decode(b6["content"].as_str().unwrap()).unwrap(),
        raw_bin
    );

    // 6. sd_delete_file removes /notes/hello.txt.
    let r7 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "sd_delete_file",
                "arguments": { "path": "/notes/hello.txt" }
            }
        }))
        .await
        .expect("reply 7");
    assert!(r7["result"]["isError"].is_null(), "err: {r7}");

    let r8 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "sd_list_files",
                "arguments": { "path": "/notes" }
            }
        }))
        .await
        .expect("reply 8");
    let b8: Value = serde_json::from_str(r8["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(b8["entries"].as_array().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&tmp_uploads);
}


#[tokio::test]
async fn mcp_only_http_router_omits_webui_and_rest_api() {
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");

    let srv = Arc::clone(&server);
    let task = tokio::spawn(async move {
        let _ = serve_mcp_http_on_listener(listener, srv, "/mcp").await;
    });

    // /health returns mode == "mcp"
    let health = http_request(addr, "GET", "/health", &[], &[]).await;
    assert_eq!(health.status, 200);
    let hval: Value = serde_json::from_slice(&health.body).expect("health json");
    assert_eq!(hval["mode"], "mcp");
    assert_eq!(hval["service"], "microemu-server");

    // /skill and /mcp work
    let skill = http_request(addr, "GET", "/skill", &[], &[]).await;
    assert_eq!(skill.status, 200);
    assert_eq!(String::from_utf8(skill.body).unwrap(), SKILL_MD);

    let init_req = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "mcp-only-test", "version": "1.0" }
        }
    }))
    .unwrap();
    let mcp_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &init_req,
    )
    .await;
    assert_eq!(mcp_resp.status, 200);
    let resp: Value = serde_json::from_slice(&mcp_resp.body).unwrap();
    assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");

    // Web UI and REST API endpoints MUST NOT exist on MCP-only router (404)
    for forbidden in [
        "/",
        "/static/esp_flasher.js",
        "/api/boards",
        "/api/sessions",
        "/api/uploads",
        "/api/skill",
    ] {
        let r = http_request(addr, "GET", forbidden, &[], &[]).await;
        assert_eq!(
            r.status, 404,
            "expected 404 on MCP-only router for {forbidden}, got {}",
            r.status
        );
    }

    task.abort();
}


#[tokio::test]
async fn http_mcp_delete_cleans_up_workspace_disk_and_ram() {
    // 1. Disk mode: DELETE /mcp removes the session's ephemeral workspace dir under uploads_dir.
    let disk_base = std::env::temp_dir().join(format!(
        "microemu-mcp-http-disk-cleanup-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&disk_base);
    std::fs::create_dir_all(&disk_base).unwrap();

    let server_disk = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Disk,
        uploads_dir: Some(disk_base.clone()),
    }));
    let base_dir_disk = server_disk.sessions().workspace_dir().to_path_buf();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let srv_clone = Arc::clone(&server_disk);
    let task = tokio::spawn(async move {
        let _ = serve_mcp_http_on_listener_with_shutdown(listener, srv_clone, "/mcp", async {
            let _ = rx.await;
        })
        .await;
    });

    let init_req = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26" }
    }))
    .unwrap();
    let init_resp = http_request(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &init_req,
    )
    .await;
    assert_eq!(init_resp.status, 200);
    let sid = init_resp.headers.get("mcp-session-id").unwrap().clone();

    let session_dirs: Vec<PathBuf> = std::fs::read_dir(&disk_base)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p != &base_dir_disk)
        .collect();
    assert_eq!(session_dirs.len(), 1, "expected 1 session workspace dir: {session_dirs:?}");
    let session_dir = session_dirs[0].clone();
    // Drop a sentinel file inside the session workspace to verify recursive deletion.
    let sentinel = session_dir.join("sentinel.img");
    std::fs::write(&sentinel, b"sd-image-data").unwrap();

    let health = http_request(addr, "GET", "/health", &[], b"").await;
    let hval: Value = serde_json::from_slice(&health.body).unwrap();
    assert_eq!(hval["upload_storage"], "disk");
    assert_eq!(hval["mcp_http_sessions"], 1);

    // DELETE /mcp must remove the session workspace and sentinel file.
    let del = http_request(addr, "DELETE", "/mcp", &[("Mcp-Session-Id", &sid)], b"").await;
    assert_eq!(del.status, 200);
    assert!(!session_dir.exists(), "disk session dir still exists after DELETE /mcp");
    assert!(!sentinel.exists(), "sentinel file still exists after DELETE /mcp");

    let health_after = http_request(addr, "GET", "/health", &[], b"").await;
    let hval_after: Value = serde_json::from_slice(&health_after.body).unwrap();
    assert_eq!(hval_after["mcp_http_sessions"], 0);

    // Graceful shutdown must also delete a second still-open session workspace AND base workspace.
    let init2 = http_request(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &init_req,
    )
    .await;
    assert_eq!(init2.status, 200);
    let session_dirs_2: Vec<PathBuf> = std::fs::read_dir(&disk_base)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p != &base_dir_disk)
        .collect();
    assert_eq!(session_dirs_2.len(), 1);
    let session_dir_2 = session_dirs_2[0].clone();

    let _ = tx.send(());
    task.await.unwrap();
    assert!(!session_dir_2.exists(), "active session dir survived graceful shutdown");
    assert!(!base_dir_disk.exists(), "base server dir survived graceful shutdown");
    let _ = std::fs::remove_dir_all(&disk_base);

    // 2. RAM mode: verify base server workspace is under /dev/shm and deleted on shutdown,
    //    and DELETE /mcp removes the session (exact RAM per-session dir deletion is also
    //    verified deterministically by transport::tests::delete_mcp_cleans_exact_ram_workspace).
    let ram_base = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    let server_ram = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));
    let base_ram_dir = server_ram.sessions().workspace_dir().to_path_buf();
    assert!(
        base_ram_dir.starts_with(&ram_base),
        "expected RAM base dir {} under {}",
        base_ram_dir.display(),
        ram_base.display()
    );

    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let (tx2, rx2) = tokio::sync::oneshot::channel::<()>();
    let srv_ram = Arc::clone(&server_ram);
    let task2 = tokio::spawn(async move {
        let _ = serve_mcp_http_on_listener_with_shutdown(listener2, srv_ram, "/mcp", async {
            let _ = rx2.await;
        })
        .await;
    });

    let init_ram = http_request(
        addr2,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &init_req,
    )
    .await;
    assert_eq!(init_ram.status, 200);
    let sid_ram = init_ram.headers.get("mcp-session-id").unwrap().clone();

    let h_ram = http_request(addr2, "GET", "/health", &[], b"").await;
    let hv_ram: Value = serde_json::from_slice(&h_ram.body).unwrap();
    assert_eq!(hv_ram["upload_storage"], "ram");
    assert_eq!(hv_ram["mcp_http_sessions"], 1);

    let del_ram = http_request(addr2, "DELETE", "/mcp", &[("Mcp-Session-Id", &sid_ram)], b"").await;
    assert_eq!(del_ram.status, 200);

    let h_ram_after = http_request(addr2, "GET", "/health", &[], b"").await;
    let hv_ram_after: Value = serde_json::from_slice(&h_ram_after.body).unwrap();
    assert_eq!(hv_ram_after["mcp_http_sessions"], 0);

    let _ = tx2.send(());
    task2.await.unwrap();
    assert!(!base_ram_dir.exists(), "RAM base workspace dir survived graceful shutdown");
}

#[tokio::test]
async fn stdio_mcp_eof_and_stop_session_delete_ephemeral_files() {
    // 1. Verify stop_session removes the session's virtual SD image file.
    let server_stop = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));
    server_stop
        .attach_offline_session(Some("sd-stop".to_string()), build_offline_stopwatch())
        .await
        .unwrap();
    let wr = server_stop
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "sd_write_file",
                "arguments": {
                    "session_id": "sd-stop",
                    "path": "/hello.txt",
                    "content": "cleanup-me"
                }
            }
        }))
        .await
        .unwrap();
    let wr_body: Value = serde_json::from_str(wr["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let sd_path = PathBuf::from(wr_body["sd_image"].as_str().unwrap());
    assert!(sd_path.exists());

    server_stop
        .sessions()
        .stop_session(Some("sd-stop"))
        .await
        .unwrap();
    assert!(!sd_path.exists(), "SD image must be deleted when stop_session finishes");
    server_stop.shutdown().await;

    // 2. Verify stdio EOF shuts down sessions and deletes the entire workspace dir.
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        upload_storage: UploadStorageMode::Ram,
        uploads_dir: None,
    }));
    let ws_dir = server.sessions().workspace_dir().to_path_buf();
    assert!(ws_dir.exists());

    server
        .attach_offline_session(Some("stdio-sd".to_string()), build_offline_stopwatch())
        .await
        .unwrap();
    let wr2 = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "sd_write_file",
                "arguments": {
                    "session_id": "stdio-sd",
                    "path": "/eof.txt",
                    "content": "delete-on-eof"
                }
            }
        }))
        .await
        .unwrap();
    let wr2_body: Value =
        serde_json::from_str(wr2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let eof_sd_path = PathBuf::from(wr2_body["sd_image"].as_str().unwrap());
    assert!(eof_sd_path.exists());

    let replies = run_stdio_exchange(
        Arc::clone(&server),
        &[json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" })],
    )
    .await;
    assert_eq!(replies.len(), 1);
    assert!(!eof_sd_path.exists(), "SD image must be deleted on stdio EOF");
    assert!(!ws_dir.exists(), "workspace dir must be deleted on stdio EOF");
}
