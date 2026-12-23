use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_server::{McpServer, McpServerConfig, SKILL_MD, serve_http_on_listener_with_shutdown};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn workspace_boards_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards")
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "invalid JSON (status {}): {e}\nbody: {}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < raw.len() {
        let Some(rel_end) = raw[idx..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(&raw[idx..idx + rel_end])
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .trim();
        let size = usize::from_str_radix(size_str, 16).unwrap_or(0);
        idx += rel_end + 2;
        if size == 0 {
            break;
        }
        let end = (idx + size).min(raw.len());
        out.extend_from_slice(&raw[idx..end]);
        idx = (end + 2).min(raw.len());
    }
    out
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
    if !body.is_empty() || matches!(method, "POST" | "PUT") {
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
    let raw_body = &raw[header_end + 4..];
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };

    HttpResponse {
        status,
        headers,
        body,
    }
}

async fn ws_connect(addr: SocketAddr, path: &str) -> (TcpStream, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.expect("ws connect");
    let req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut buf = Vec::new();
    let header_end = loop {
        let mut tmp = [0u8; 4096];
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0, "EOF during WS handshake");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let hdr = String::from_utf8_lossy(&buf[..header_end]);
    assert!(
        hdr.starts_with("HTTP/1.1 101"),
        "unexpected WS status: {hdr}"
    );
    buf.drain(0..header_end + 4);
    (stream, buf)
}

async fn send_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) {
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x80 | (opcode & 0x0f));
    if payload.len() < 126 {
        frame.push(0x80 | (payload.len() as u8));
    } else if payload.len() <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream.write_all(&frame).await.unwrap();
    stream.flush().await.unwrap();
}

async fn send_ws_json(stream: &mut TcpStream, val: &Value) {
    let text = serde_json::to_vec(val).unwrap();
    send_ws_frame(stream, 0x1, &text).await;
}

async fn read_ws_frame(stream: &mut TcpStream, buf: &mut Vec<u8>) -> (u8, Vec<u8>) {
    loop {
        if buf.len() >= 2 {
            let opcode = buf[0] & 0x0f;
            let len_byte = buf[1] & 0x7f;
            let (payload_len, header_len) = if len_byte < 126 {
                (len_byte as usize, 2usize)
            } else if len_byte == 126 {
                if buf.len() < 4 {
                    let mut tmp = [0u8; 4096];
                    let n = stream.read(&mut tmp).await.unwrap();
                    assert!(n > 0, "ws EOF while reading len16");
                    buf.extend_from_slice(&tmp[..n]);
                    continue;
                }
                (u16::from_be_bytes([buf[2], buf[3]]) as usize, 4usize)
            } else {
                if buf.len() < 10 {
                    let mut tmp = [0u8; 4096];
                    let n = stream.read(&mut tmp).await.unwrap();
                    assert!(n > 0, "ws EOF while reading len64");
                    buf.extend_from_slice(&tmp[..n]);
                    continue;
                }
                (
                    u64::from_be_bytes([
                        buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
                    ]) as usize,
                    10usize,
                )
            };

            if buf.len() >= header_len + payload_len {
                let payload = buf[header_len..header_len + payload_len].to_vec();
                buf.drain(0..header_len + payload_len);
                return (opcode, payload);
            }
        }
        let mut tmp = [0u8; 8192];
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0, "unexpected WebSocket EOF");
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn read_ws_json(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Value {
    let (opcode, payload) = read_ws_frame(stream, buf).await;
    assert_eq!(opcode, 0x1, "expected text WS frame, got opcode {opcode}");
    serde_json::from_slice(&payload).unwrap_or_else(|e| {
        panic!(
            "invalid WS JSON: {e}\npayload: {}",
            String::from_utf8_lossy(&payload)
        )
    })
}

async fn wait_for_path_gone(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "workspace dir {} was not deleted after disconnect",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[inline(never)]
fn rest_crash_symbolize_target(v: u64) -> u64 {
    std::hint::black_box(v.wrapping_add(1337))
}

fn rest_runtime_addr_to_elf_vma(exe: &Path, runtime_addr: u64) -> u64 {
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
        let Some(offset_hex) = parts.next() else {
            continue;
        };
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
async fn stateless_rest_endpoints_and_removed_stateful_routes() {
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        temp_dir: None,
        allow_uploads: true,
    }));
    let temp_root = server.temp_root().to_path_buf();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        let _ = serve_http_on_listener_with_shutdown(listener, srv_clone, "/mcp", async {
            let _ = shutdown_rx.await;
        })
        .await;
    });

    // 1. Web UI, static JS, /api/skill
    let ui_res = http_request(addr, "GET", "/", &[], &[]).await;
    assert_eq!(ui_res.status, 200);
    assert!(
        ui_res
            .headers
            .get("content-type")
            .unwrap()
            .contains("text/html")
    );
    assert!(ui_res.text().contains("/static/esp_flasher.js"));

    let js_res = http_request(addr, "GET", "/static/esp_flasher.js", &[], &[]).await;
    assert_eq!(js_res.status, 200);
    assert!(
        js_res
            .headers
            .get("content-type")
            .unwrap()
            .contains("javascript")
    );

    let skill_res = http_request(addr, "GET", "/api/skill", &[], &[]).await;
    assert_eq!(skill_res.status, 200);
    assert_eq!(skill_res.text(), SKILL_MD);

    // 2. /api/cpus, /api/boards, /api/boards/m5-stopwatch
    let cpus_res = http_request(addr, "GET", "/api/cpus", &[], &[]).await;
    assert_eq!(cpus_res.status, 200);
    assert!(cpus_res.json()["cpus"].as_array().is_some());

    let boards_res = http_request(addr, "GET", "/api/boards", &[], &[]).await;
    assert_eq!(boards_res.status, 200);
    let boards_json = boards_res.json();
    assert!(
        boards_json["boards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "m5-stopwatch")
    );

    let detail_res = http_request(addr, "GET", "/api/boards/m5-stopwatch", &[], &[]).await;
    assert_eq!(detail_res.status, 200);
    let detail_json = detail_res.json();
    assert_eq!(detail_json["board"]["id"], "m5-stopwatch");
    assert!(detail_json["toml"].as_str().unwrap().contains("[board]"));

    // 3. Stateless POST /api/boards/validate (valid + invalid + missing)
    let custom_toml = r#"
[board]
id = "stateless-board"
name = "Stateless Board"
manufacturer = "Test"

[soc]
chip = "esp32s3"
"#;
    let val_body = serde_json::to_vec(&json!({ "toml_content": custom_toml })).unwrap();
    let val_res = http_request(
        addr,
        "POST",
        "/api/boards/validate",
        &[("Content-Type", "application/json")],
        &val_body,
    )
    .await;
    assert_eq!(val_res.status, 200);
    let val_json = val_res.json();
    assert_eq!(val_json["valid"], true);
    assert_eq!(val_json["board_id"], "stateless-board");
    assert!(val_json.get("saved_path").is_none());

    let bad_val = serde_json::to_vec(&json!({ "toml_content": "not valid toml = [" })).unwrap();
    let bad_res = http_request(
        addr,
        "POST",
        "/api/boards/validate",
        &[("Content-Type", "application/json")],
        &bad_val,
    )
    .await;
    assert_eq!(bad_res.status, 200);
    assert_eq!(bad_res.json()["valid"], false);

    // Confirm custom validated board was NOT persisted in /api/boards
    let boards_after = http_request(addr, "GET", "/api/boards", &[], &[]).await;
    assert!(
        !boards_after.json()["boards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "stateless-board")
    );

    // 4. Stateless POST /api/crash/analyze with inline elf_base64 (real DWARF symbolization!)
    let exe = std::env::current_exe().expect("current_exe");
    let target_fn_addr = rest_crash_symbolize_target as *const () as usize as u64;
    let vma = rest_runtime_addr_to_elf_vma(&exe, target_fn_addr);
    let elf_bytes = std::fs::read(&exe).expect("read current_exe ELF");
    let crash_req = serde_json::to_vec(&json!({
        "uart_lines": [
            "Guru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled.",
            format!("Backtrace: 0x{vma:x}:0x3ffb0000"),
        ],
        "exit_code": 1,
        "elf_base64": BASE64_STANDARD.encode(&elf_bytes),
    }))
    .unwrap();
    let crash_res = http_request(
        addr,
        "POST",
        "/api/crash/analyze",
        &[("Content-Type", "application/json")],
        &crash_req,
    )
    .await;
    assert_eq!(crash_res.status, 200);
    let crash_json = crash_res.json();
    assert_eq!(crash_json["crashed"], true);
    let formatted = crash_json["crash"]["formatted"].as_str().unwrap_or("");
    assert!(
        formatted.contains("rest_crash_symbolize_target"),
        "expected symbolized frame in crash report:\n{formatted}"
    );

    // 5. All old stateful REST routes MUST return 404
    for (method, path) in [
        ("GET", "/api/uploads"),
        ("POST", "/api/uploads"),
        ("POST", "/api/sd/images"),
        ("GET", "/api/sessions"),
        ("POST", "/api/sessions"),
        ("GET", "/api/sessions/active/state"),
    ] {
        let r = http_request(addr, method, path, &[], b"").await;
        assert_eq!(
            r.status, 404,
            "expected 404 for removed stateful route {method} {path}, got {}",
            r.status
        );
    }

    let _ = shutdown_tx.send(());
    server_task.await.unwrap();
    assert!(
        !temp_root.exists(),
        "server temp_root must be deleted on shutdown"
    );
}

async fn run_ws_session_roundtrip(temp_base: Option<PathBuf>) {
    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        temp_dir: temp_base.clone(),
        allow_uploads: true,
    }));
    let temp_root = server.temp_root().to_path_buf();
    let expected_base = temp_base.clone().unwrap_or_else(std::env::temp_dir);
    assert!(
        temp_root.starts_with(&expected_base),
        "expected temp_root {} under {}",
        temp_root.display(),
        expected_base.display()
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        let _ = serve_http_on_listener_with_shutdown(listener, srv_clone, "/mcp", async {
            let _ = shutdown_rx.await;
        })
        .await;
    });

    // Connect WebSocket
    let (mut ws, mut buf) = ws_connect(addr, "/api/session/ws").await;

    // 1. Verify welcome frame
    let welcome = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(welcome["type"], "welcome");
    let ws_dir = PathBuf::from(welcome["workspace_dir"].as_str().unwrap());
    assert!(
        ws_dir.exists(),
        "workspace_dir {} must exist while WS is open",
        ws_dir.display()
    );
    assert!(
        ws_dir.starts_with(&temp_root),
        "expected WS workspace {} under server temp_root {}",
        ws_dir.display(),
        temp_root.display()
    );

    // 2. /health shows active_ws_sessions == 1
    let health = http_request(addr, "GET", "/health", &[], b"").await.json();
    assert_eq!(health["active_ws_sessions"], 1);

    // 3. ping
    send_ws_json(&mut ws, &json!({ "id": "p1", "op": "ping" })).await;
    let pong = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(pong["type"], "reply");
    assert_eq!(pong["id"], "p1");
    assert_eq!(pong["ok"], true);
    assert_eq!(pong["result"]["pong"], true);

    // 4. Unexpected binary frame without upload_begin
    send_ws_frame(&mut ws, 0x2, b"orphan").await;
    let orphan_err = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(orphan_err["type"], "reply");
    assert_eq!(orphan_err["id"], Value::Null);
    assert_eq!(orphan_err["ok"], false);
    assert!(
        orphan_err["error"]
            .as_str()
            .unwrap()
            .contains("upload_begin")
    );

    // 5. Single-shot upload
    let fw_bytes = b"ESP32-FAKE-FIRMWARE-BYTES";
    send_ws_json(
        &mut ws,
        &json!({
            "id": 1,
            "op": "upload",
            "filename": "firmware.bin",
            "kind": "firmware",
            "data_base64": BASE64_STANDARD.encode(fw_bytes),
        }),
    )
    .await;
    let up_reply = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(up_reply["ok"], true, "upload failed: {up_reply}");
    let up_id = up_reply["result"]["id"].as_str().unwrap().to_string();
    let up_path = PathBuf::from(up_reply["result"]["path"].as_str().unwrap());
    assert_eq!(std::fs::read(&up_path).unwrap(), fw_bytes);

    // 6. Chunked streaming upload (upload_begin + binary frames + upload_finish)
    send_ws_json(
        &mut ws,
        &json!({
            "id": 2,
            "op": "upload_begin",
            "filename": "streamed.bin",
            "kind": "firmware",
        }),
    )
    .await;
    let begin_reply = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(
        begin_reply["ok"], true,
        "upload_begin failed: {begin_reply}"
    );
    let stream_id = begin_reply["result"]["upload_id"]
        .as_str()
        .unwrap()
        .to_string();

    let chunk1 = b"first-chunk-";
    let chunk2 = b"second-chunk!";
    send_ws_frame(&mut ws, 0x2, chunk1).await;
    send_ws_frame(&mut ws, 0x2, chunk2).await;

    send_ws_json(
        &mut ws,
        &json!({
            "id": 3,
            "op": "upload_finish",
            "upload_id": stream_id,
        }),
    )
    .await;
    let fin_reply = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(fin_reply["ok"], true, "upload_finish failed: {fin_reply}");
    let stream_path = PathBuf::from(fin_reply["result"]["path"].as_str().unwrap());
    assert_eq!(
        std::fs::read(&stream_path).unwrap(),
        [&chunk1[..], &chunk2[..]].concat()
    );
    assert_eq!(
        fin_reply["result"]["size_bytes"].as_u64().unwrap(),
        (chunk1.len() + chunk2.len()) as u64
    );

    // 7. list_uploads & delete_upload
    send_ws_json(&mut ws, &json!({ "id": 4, "op": "list_uploads" })).await;
    let list_reply = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(list_reply["ok"], true);
    assert_eq!(list_reply["result"]["uploads"].as_array().unwrap().len(), 2);

    send_ws_json(
        &mut ws,
        &json!({ "id": 5, "op": "delete_upload", "upload_id": up_id }),
    )
    .await;
    let del_reply = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(del_reply["ok"], true);
    assert!(!up_path.exists());

    // 8. SD operations: sd_create, sd_mkdir, sd_write, sd_list (recursive), sd_read, sd_delete
    send_ws_json(
        &mut ws,
        &json!({ "id": 10, "op": "sd_create", "name": "test.img", "size_mb": 33 }),
    )
    .await;
    let sd_create = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(sd_create["ok"], true, "sd_create failed: {sd_create}");
    let sd_id = sd_create["result"]["id"].as_str().unwrap().to_string();
    let sd_path = PathBuf::from(sd_create["result"]["path"].as_str().unwrap());
    assert!(sd_path.exists());

    send_ws_json(
        &mut ws,
        &json!({ "id": 11, "op": "sd_mkdir", "upload_id": sd_id, "path": "/logs" }),
    )
    .await;
    assert_eq!(read_ws_json(&mut ws, &mut buf).await["ok"], true);

    let sd_payload = b"hello ephemeral fat32";
    send_ws_json(
        &mut ws,
        &json!({
            "id": 12,
            "op": "sd_write",
            "upload_id": sd_id,
            "path": "/logs/boot.txt",
            "data_base64": BASE64_STANDARD.encode(sd_payload),
        }),
    )
    .await;
    let sd_wr = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(sd_wr["ok"], true, "sd_write failed: {sd_wr}");
    assert_eq!(sd_wr["result"]["size"], sd_payload.len());

    send_ws_json(
        &mut ws,
        &json!({
            "id": 13,
            "op": "sd_list",
            "upload_id": sd_id,
            "path": "/",
            "recursive": true,
        }),
    )
    .await;
    let sd_ls = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(sd_ls["ok"], true, "sd_list failed: {sd_ls}");
    assert_eq!(sd_ls["result"]["attached"], true);
    let paths: Vec<&str> = sd_ls["result"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"/logs/boot.txt"), "entries: {paths:?}");

    send_ws_json(
        &mut ws,
        &json!({ "id": 14, "op": "sd_read", "upload_id": sd_id, "path": "/logs/boot.txt" }),
    )
    .await;
    let sd_rd = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(sd_rd["ok"], true, "sd_read failed: {sd_rd}");
    assert_eq!(
        BASE64_STANDARD
            .decode(sd_rd["result"]["data_base64"].as_str().unwrap())
            .unwrap(),
        sd_payload
    );

    send_ws_json(
        &mut ws,
        &json!({ "id": 15, "op": "sd_delete", "upload_id": sd_id, "path": "/logs/boot.txt" }),
    )
    .await;
    assert_eq!(read_ws_json(&mut ws, &mut buf).await["ok"], true);

    // 9. Error handling on start with nonexistent board
    send_ws_json(
        &mut ws,
        &json!({ "id": 16, "op": "start", "board": "no-such-board-xyz" }),
    )
    .await;
    let start_err = read_ws_json(&mut ws, &mut buf).await;
    assert_eq!(start_err["ok"], false);

    // 10. Close WebSocket -> workspace directory MUST be deleted immediately AND active_ws_sessions == 0
    send_ws_frame(&mut ws, 0x8, &[]).await;
    drop(ws);

    wait_for_path_gone(&ws_dir).await;
    assert!(!stream_path.exists());
    assert!(!sd_path.exists());

    assert!(
        temp_root.exists(),
        "server temp_root must remain while server is running"
    );

    let health_after = http_request(addr, "GET", "/health", &[], b"").await.json();
    assert_eq!(health_after["active_ws_sessions"], 0);

    let _ = shutdown_tx.send(());
    server_task.await.unwrap();
    assert!(
        !temp_root.exists(),
        "server temp_root must be deleted on server shutdown"
    );
    if let Some(base) = temp_base {
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[tokio::test]
async fn ws_session_ephemeral_cleanup_default_temp_dir() {
    run_ws_session_roundtrip(None).await;
}

#[tokio::test]
async fn ws_session_ephemeral_cleanup_custom_temp_dir() {
    let temp_base =
        std::env::temp_dir().join(format!("microemu-ws-temp-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_base);
    std::fs::create_dir_all(&temp_base).unwrap();
    run_ws_session_roundtrip(Some(temp_base)).await;
}
