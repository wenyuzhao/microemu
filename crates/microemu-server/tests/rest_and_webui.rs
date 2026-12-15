use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_config::load_board_file;
use microemu_core::CpuBackendRegistry;
use microemu_machine::Machine;
use microemu_server::{McpServer, McpServerConfig, SKILL_MD, serve_http_on_listener};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn workspace_boards_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards")
}

fn build_offline_stopwatch() -> Machine {
    let cfg = load_board_file(&workspace_boards_dir().join("m5stopwatch.toml"))
        .expect("load m5stopwatch.toml");
    let cpus = CpuBackendRegistry::with_builtins();
    Machine::build_offline(cfg, &cpus).expect("build offline m5stopwatch")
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
async fn rest_webui_uploads_boards_sd_sessions_ws_and_crash_analyze() {
    let tmp_uploads = std::env::temp_dir().join(format!(
        "microemu-rest-webui-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_uploads);

    let server = Arc::new(McpServer::new(McpServerConfig {
        boards_dir: workspace_boards_dir(),
        esp_emu_bin: PathBuf::from("esp-emu"),
        default_ui_addr: None,
        uploads_dir: Some(tmp_uploads.clone()),
    }));

    let machine = build_offline_stopwatch();
    let handle = machine.handle();
    let session_id = server
        .attach_offline_session(Some("rest-watch".to_string()), machine)
        .await
        .expect("attach offline stopwatch");
    assert_eq!(session_id, "rest-watch");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        let _ = serve_http_on_listener(listener, srv_clone, "/mcp").await;
    });

    // 1. Web UI & static JS & /api/skill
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
    assert!(js_res.text().contains("EspSerialClient"));

    let skill_res = http_request(addr, "GET", "/api/skill", &[], &[]).await;
    assert_eq!(skill_res.status, 200);
    assert_eq!(skill_res.text(), SKILL_MD);

    // 2. CPUs & Boards & Board inspection with TOML & Validation (valid, invalid, save_name)
    let cpus_res = http_request(addr, "GET", "/api/cpus", &[], &[]).await;
    assert_eq!(cpus_res.status, 200);
    assert!(
        cpus_res.json()["cpus"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "esp32s3")
    );

    let boards_res = http_request(addr, "GET", "/api/boards", &[], &[]).await;
    assert_eq!(boards_res.status, 200);
    let boards_json = boards_res.json();
    assert!(boards_json["boards_dir"].as_str().is_some());
    assert!(
        boards_json["boards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "m5stopwatch" && b["peripheral_count"].as_u64().unwrap() > 0)
    );

    let watch_detail = http_request(addr, "GET", "/api/boards/m5stopwatch", &[], &[]).await;
    assert_eq!(watch_detail.status, 200);
    let watch_json = watch_detail.json();
    assert_eq!(watch_json["board"]["id"], "m5stopwatch");
    assert!(
        watch_json["toml"]
            .as_str()
            .unwrap()
            .contains("id = \"m5stopwatch\"")
    );
    assert!(watch_json["path"].as_str().unwrap().ends_with(".toml"));

    // Invalid board TOML
    let bad_val = http_request(
        addr,
        "POST",
        "/api/boards/validate",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "toml_content": "this is not valid toml = = =" }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(bad_val.status, 200);
    assert_eq!(bad_val.json()["valid"], false);

    // Valid board TOML + save_name
    let custom_toml = r#"
[board]
id = "rest-custom-board"
name = "REST Custom Board"
manufacturer = "TestLab"

[soc]
chip = "esp32s3"
"#;
    let valid_res = http_request(
        addr,
        "POST",
        "/api/boards/validate",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({
            "toml_content": custom_toml,
            "save_name": "rest-custom"
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(valid_res.status, 200);
    let valid_json = valid_res.json();
    assert_eq!(valid_json["valid"], true);
    let saved_path = valid_json["saved_path"].as_str().unwrap();
    assert!(saved_path.ends_with("rest-custom.toml"), "saved_path={saved_path}");
    assert!(Path::new(saved_path).exists());
    assert_eq!(valid_json["artifact"]["kind"], "board");

    // Saved custom board is immediately visible in GET /api/boards and GET /api/boards/rest-custom-board
    let boards_after = http_request(addr, "GET", "/api/boards", &[], &[]).await;
    assert!(
        boards_after.json()["boards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "rest-custom-board")
    );
    let custom_detail = http_request(addr, "GET", "/api/boards/rest-custom-board", &[], &[]).await;
    assert_eq!(custom_detail.status, 200);
    assert!(
        custom_detail.json()["toml"]
            .as_str()
            .unwrap()
            .contains("REST Custom Board")
    );

    // 3. Uploads (raw binary + base64 JSON), GET list, GET bytes, DELETE
    let fw_bytes: Vec<u8> = (0u8..=255).cycle().take(2048).collect();
    let up_raw = http_request(
        addr,
        "POST",
        "/api/uploads?filename=app-merged.bin&kind=firmware",
        &[("Content-Type", "application/octet-stream")],
        &fw_bytes,
    )
    .await;
    assert_eq!(up_raw.status, 200);
    let up_raw_json = up_raw.json();
    let fw_id = up_raw_json["id"].as_str().unwrap().to_string();
    assert_eq!(up_raw_json["kind"], "firmware");
    assert_eq!(up_raw_json["size_bytes"], 2048);

    let json_bytes = b"efuse-binary-payload-1234";
    let up_json = http_request(
        addr,
        "POST",
        "/api/uploads",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({
            "filename": "chip.efuse",
            "kind": "efuse",
            "data_base64": BASE64_STANDARD.encode(json_bytes),
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(up_json.status, 200);
    let efuse_id = up_json.json()["id"].as_str().unwrap().to_string();

    let list_fw = http_request(addr, "GET", "/api/uploads?kind=firmware", &[], &[]).await;
    assert_eq!(list_fw.status, 200);
    assert!(
        list_fw.json()["uploads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"] == fw_id)
    );

    let dl_fw = http_request(addr, "GET", &format!("/api/uploads/{fw_id}"), &[], &[]).await;
    assert_eq!(dl_fw.status, 200);
    assert_eq!(dl_fw.body, fw_bytes);

    let dl_efuse = http_request(addr, "GET", &format!("/api/uploads/{efuse_id}"), &[], &[]).await;
    assert_eq!(dl_efuse.status, 200);
    assert_eq!(dl_efuse.body, json_bytes);

    let del_fw = http_request(addr, "DELETE", &format!("/api/uploads/{fw_id}"), &[], &[]).await;
    assert_eq!(del_fw.status, 200);
    assert_eq!(del_fw.json()["ok"], true);
    let dl_deleted = http_request(addr, "GET", &format!("/api/uploads/{fw_id}"), &[], &[]).await;
    assert_eq!(dl_deleted.status, 404);

    // 4. Pre-launch SD image: create -> mkdir -> PUT file -> GET files?recursive=true -> GET file -> DELETE file
    let sd_create = http_request(
        addr,
        "POST",
        "/api/sd/images",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "name": "prelaunch.img", "size_mb": 33 }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(sd_create.status, 200);
    let sd_id = sd_create.json()["id"].as_str().unwrap().to_string();

    let sd_mkdir = http_request(
        addr,
        "POST",
        &format!("/api/sd/images/{sd_id}/mkdir"),
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "path": "/assets/fonts" }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(sd_mkdir.status, 200);
    assert_eq!(sd_mkdir.json()["ok"], true);

    let font_payload = b"microemu-fat32-test-bytes-0123456789";
    let sd_put = http_request(
        addr,
        "PUT",
        &format!("/api/sd/images/{sd_id}/file?path=%2Fassets%2Ffonts%2Freadme.txt"),
        &[("Content-Type", "application/octet-stream")],
        font_payload,
    )
    .await;
    assert_eq!(sd_put.status, 200);
    assert_eq!(sd_put.json()["size"], font_payload.len());

    let sd_list = http_request(
        addr,
        "GET",
        &format!("/api/sd/images/{sd_id}/files?path=%2F&recursive=true"),
        &[],
        &[],
    )
    .await;
    assert_eq!(sd_list.status, 200);
    let sd_entries = sd_list.json()["entries"].as_array().unwrap().clone();
    assert!(
        sd_entries
            .iter()
            .any(|e| e["path"] == "/assets/fonts/readme.txt" && e["is_dir"] == false)
    );

    let sd_get = http_request(
        addr,
        "GET",
        &format!("/api/sd/images/{sd_id}/file?path=%2Fassets%2Ffonts%2Freadme.txt"),
        &[],
        &[],
    )
    .await;
    assert_eq!(sd_get.status, 200);
    assert_eq!(sd_get.body, font_payload);

    let sd_del = http_request(
        addr,
        "DELETE",
        &format!("/api/sd/images/{sd_id}/file?path=%2Fassets%2Ffonts%2Freadme.txt"),
        &[],
        &[],
    )
    .await;
    assert_eq!(sd_del.status, 200);
    assert_eq!(sd_del.json()["ok"], true);

    let sd_get_missing = http_request(
        addr,
        "GET",
        &format!("/api/sd/images/{sd_id}/file?path=%2Fassets%2Ffonts%2Freadme.txt"),
        &[],
        &[],
    )
    .await;
    assert_eq!(sd_get_missing.status, 404);

    // 5. Offline session REST endpoints (using "active" alias!)
    let sess_list = http_request(addr, "GET", "/api/sessions", &[], &[]).await;
    assert_eq!(sess_list.status, 200);
    assert_eq!(sess_list.json()["active_session"], "rest-watch");

    let state_res = http_request(addr, "GET", "/api/sessions/active/state", &[], &[]).await;
    assert_eq!(state_res.status, 200);
    assert_eq!(state_res.json()["board"]["id"], "m5stopwatch");

    // Screenshot GET PNG & GET JSON & POST JSON & POST 415 text/plain
    let shot_png = http_request(
        addr,
        "GET",
        "/api/sessions/active/screenshot?download=1",
        &[],
        &[],
    )
    .await;
    assert_eq!(shot_png.status, 200);
    assert_eq!(shot_png.headers.get("content-type").unwrap(), "image/png");
    assert!(shot_png.body.starts_with(b"\x89PNG\r\n\x1a\n"));

    let shot_json = http_request(
        addr,
        "GET",
        "/api/sessions/active/screenshot?format=json",
        &[],
        &[],
    )
    .await;
    assert_eq!(shot_json.status, 200);
    let sj = shot_json.json();
    assert_eq!(sj["width"], 468);
    assert_eq!(sj["height"], 468);
    assert!(sj["data_base64"].as_str().unwrap().len() > 32);

    let frame_png = http_request(addr, "GET", "/api/sessions/active/frame.png", &[], &[]).await;
    assert_eq!(frame_png.status, 200);
    assert!(frame_png.body.starts_with(b"\x89PNG\r\n\x1a\n"));

    let shot_post_415 = http_request(
        addr,
        "POST",
        "/api/sessions/active/screenshot",
        &[("Content-Type", "text/plain")],
        b"not json",
    )
    .await;
    assert_eq!(shot_post_415.status, 415);

    let saved_png = tmp_uploads.join("rest-shot.png");
    let shot_post_ok = http_request(
        addr,
        "POST",
        "/api/sessions/active/screenshot",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({
            "save_path": saved_png.display().to_string(),
            "include_base64": false
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(shot_post_ok.status, 200);
    assert!(saved_png.exists());
    assert!(shot_post_ok.json().get("data_base64").is_none());

    // WebSocket streaming on GET /api/sessions/active/ws
    {
        let mut ws = TcpStream::connect(addr).await.unwrap();
        let upgrade_req = "GET /api/sessions/active/ws HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n";
        ws.write_all(upgrade_req.as_bytes()).await.unwrap();
        ws.flush().await.unwrap();

        let mut ws_buf = Vec::new();
        let header_end = loop {
            let mut tmp = [0u8; 4096];
            let n = ws.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            ws_buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = ws_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let resp_hdr = std::str::from_utf8(&ws_buf[..header_end]).unwrap();
        assert!(
            resp_hdr.starts_with("HTTP/1.1 101"),
            "expected 101 Switching Protocols, got:\n{resp_hdr}"
        );
        ws_buf.drain(0..header_end + 4);

        let (op1, payload1) = read_ws_frame(&mut ws, &mut ws_buf).await;
        assert_eq!(op1, 1, "expected initial JSON text frame");
        let snap_ws: Value = serde_json::from_slice(&payload1).unwrap();
        assert_eq!(snap_ws["board"]["id"], "m5stopwatch");

        let (op2, payload2) = read_ws_frame(&mut ws, &mut ws_buf).await;
        assert_eq!(op2, 2, "expected initial PNG binary frame");
        assert!(payload2.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    // Touch, Button, Command
    let touch_res = http_request(
        addr,
        "POST",
        "/api/sessions/active/touch",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "action": "tap", "x": 120, "y": 140 }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(touch_res.status, 200);
    assert_eq!(touch_res.json()["ok"], true);

    let btn_res = http_request(
        addr,
        "POST",
        "/api/sessions/active/button",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "peripheral_id": "btn_a", "action": "click" }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(btn_res.status, 200);
    assert_eq!(btn_res.json()["ok"], true);

    let cmd_res = http_request(
        addr,
        "POST",
        "/api/sessions/active/command",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({
            "peripheral_id": "imu",
            "command": { "cmd": "set_imu", "ax": 0.1, "ay": -0.2, "az": 0.98, "gx": 0.0, "gy": 0.0, "gz": 0.0 }
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(cmd_res.status, 200);
    assert_eq!(cmd_res.json()["ok"], true);

    // UART & Events logs + Wait
    handle.push_uart_line("I (100) app: boot complete".to_string());
    let uart_res = http_request(
        addr,
        "GET",
        "/api/sessions/active/uart?filter=boot",
        &[],
        &[],
    )
    .await;
    assert_eq!(uart_res.status, 200);
    assert_eq!(uart_res.json()["lines"][0], "I (100) app: boot complete");

    let events_res = http_request(addr, "GET", "/api/sessions/active/events?tail=10", &[], &[]).await;
    assert_eq!(events_res.status, 200);
    assert!(events_res.json()["lines"].is_array());

    let wait_uart = http_request(
        addr,
        "POST",
        "/api/sessions/active/wait/uart",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "pattern": "boot complete", "timeout_ms": 500 }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(wait_uart.status, 200);
    assert_eq!(wait_uart.json()["matched"], true);

    let wait_disp = http_request(
        addr,
        "POST",
        "/api/sessions/active/wait/display",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "wait_idle": true, "timeout_ms": 500 }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(wait_disp.status, 200);
    assert_eq!(wait_disp.json()["satisfied"], true);

    // Live Session SD card: attach existing SD image -> PUT -> GET -> DELETE
    let sess_sd_attach = http_request(
        addr,
        "POST",
        "/api/sessions/active/sd/attach",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "upload_id": sd_id }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(sess_sd_attach.status, 200);
    assert_eq!(sess_sd_attach.json()["ok"], true);
    assert_eq!(sess_sd_attach.json()["sd_upload_id"], sd_id);

    let sess_sd_put = http_request(
        addr,
        "PUT",
        "/api/sessions/active/sd/file?path=%2Fconfig.json&remount=true",
        &[("Content-Type", "application/octet-stream")],
        br#"{"theme":"dark"}"#,
    )
    .await;
    assert_eq!(sess_sd_put.status, 200);
    assert_eq!(sess_sd_put.json()["ok"], true);

    let sess_sd_files = http_request(
        addr,
        "GET",
        "/api/sessions/active/sd/files?path=%2F&recursive=false",
        &[],
        &[],
    )
    .await;
    assert_eq!(sess_sd_files.status, 200);
    let ssf = sess_sd_files.json();
    assert_eq!(ssf["attached"], true);
    assert!(
        ssf["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "config.json")
    );

    let sess_sd_get = http_request(
        addr,
        "GET",
        "/api/sessions/active/sd/file?path=%2Fconfig.json",
        &[],
        &[],
    )
    .await;
    assert_eq!(sess_sd_get.status, 200);
    assert_eq!(sess_sd_get.text(), r#"{"theme":"dark"}"#);

    let sess_sd_del = http_request(
        addr,
        "DELETE",
        "/api/sessions/active/sd/file?path=%2Fconfig.json&remount=false",
        &[],
        &[],
    )
    .await;
    assert_eq!(sess_sd_del.status, 200);
    assert_eq!(sess_sd_del.json()["ok"], true);

    // 6. Session Crash GET/POST & Standalone POST /api/crash/analyze with REAL ELF symbolization!
    assert_eq!(rest_crash_symbolize_target(1), 1338);
    let current_exe = std::env::current_exe().expect("current_exe");
    let fn_runtime = rest_crash_symbolize_target as *const () as usize as u64;
    let fn_vma = rest_runtime_addr_to_elf_vma(&current_exe, fn_runtime);

    // Register current_exe in ArtifactStore as ELF to test elf_upload_id resolution too
    let elf_rec = server
        .sessions()
        .artifacts()
        .register_existing_file(
            "test-app.elf",
            microemu_server::ArtifactKind::Elf,
            current_exe.clone(),
        )
        .expect("register current_exe as ELF");

    let panic_lines = vec![
        "Guru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled."
            .to_string(),
        format!("PC      : 0x{fn_vma:08x}  PS      : 0x00060030"),
        format!("Backtrace: 0x{fn_vma:08x}:0x3fc9b100"),
    ];

    // Push crash into session UART and test GET / POST /api/sessions/active/crash
    for line in &panic_lines {
        handle.push_uart_line(line.clone());
    }
    let crash_get = http_request(addr, "GET", "/api/sessions/active/crash", &[], &[]).await;
    assert_eq!(crash_get.status, 200);
    assert_eq!(crash_get.json()["crashed"], true);

    let crash_post = http_request(
        addr,
        "POST",
        "/api/sessions/active/crash",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "elf_upload_id": elf_rec.id }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(crash_post.status, 200);
    let cp_json = crash_post.json();
    assert_eq!(cp_json["crashed"], true);
    assert_eq!(cp_json["crash"]["symbolized"], true);
    assert!(
        cp_json["crash"]["formatted"]
            .as_str()
            .unwrap()
            .contains("rest_crash_symbolize_target")
    );

    // Standalone POST /api/crash/analyze (Web Serial real hardware)
    let analyze_res = http_request(
        addr,
        "POST",
        "/api/crash/analyze",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({
            "uart_lines": panic_lines,
            "elf_upload_id": elf_rec.id,
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(analyze_res.status, 200);
    let an_json = analyze_res.json();
    assert_eq!(an_json["crashed"], true);
    assert_eq!(an_json["crash"]["symbolized"], true);
    assert!(
        an_json["crash"]["formatted"]
            .as_str()
            .unwrap()
            .contains("rest_crash_symbolize_target")
    );

    // Non-crash input to /api/crash/analyze
    let no_crash = http_request(
        addr,
        "POST",
        "/api/crash/analyze",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({
            "uart_lines": ["I (10) main: everything is fine"],
        }))
        .unwrap()
        .as_slice(),
    )
    .await;
    assert_eq!(no_crash.status, 200);
    assert_eq!(no_crash.json()["crashed"], false);
    assert!(no_crash.json()["crash"].is_null());

    // 7. Stop / Delete session
    let del_sess = http_request(addr, "DELETE", "/api/sessions/rest-watch", &[], &[]).await;
    assert_eq!(del_sess.status, 200);
    assert_eq!(del_sess.json()["stopped_session_id"], "rest-watch");

    let sess_after = http_request(addr, "GET", "/api/sessions", &[], &[]).await;
    assert!(sess_after.json()["sessions"].as_array().unwrap().is_empty());

    server_task.abort();
    let _ = std::fs::remove_dir_all(&tmp_uploads);
}
