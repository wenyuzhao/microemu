use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_config::load_board_file;
use microemu_core::CpuBackendRegistry;
use microemu_machine::Machine;
use microemu_ui::serve_ui_on_listener;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect test server");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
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
        .expect("HTTP header separator");
    let header_str = std::str::from_utf8(&raw[..header_end]).expect("utf8 headers");
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");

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

async fn start_test_server(board_filename: &str) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let cpus = CpuBackendRegistry::with_builtins();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../boards")
        .join(board_filename);
    let board = load_board_file(&path).expect("load board toml");
    let machine = Machine::build_offline(board, &cpus).expect("build offline machine");
    let handle = machine.handle();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let task = tokio::spawn(async move {
        let _keep_machine = machine;
        let _ = serve_ui_on_listener(listener, handle).await;
    });
    (addr, task)
}

#[tokio::test]
async fn screenshot_endpoints_and_ui_button() {
    let (addr, server_task) = start_test_server("m5-stopwatch.toml").await;

    // 1. GET /api/screenshot -> raw PNG + headers
    let resp = http_request(addr, "GET", "/api/screenshot", None, b"").await;
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.headers.get("content-type").map(String::as_str),
        Some("image/png")
    );
    assert_eq!(
        resp.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(resp.headers.get("etag").map(String::as_str), Some("\"0\""));
    assert_eq!(
        resp.headers.get("content-disposition").map(String::as_str),
        Some("inline; filename=\"m5-stopwatch-amoled-gen0.png\"")
    );
    assert_eq!(
        resp.headers.get("x-board-id").map(String::as_str),
        Some("m5-stopwatch")
    );
    assert_eq!(
        resp.headers.get("x-display-id").map(String::as_str),
        Some("amoled")
    );
    assert_eq!(
        resp.headers.get("x-display-width").map(String::as_str),
        Some("468")
    );
    assert_eq!(
        resp.headers.get("x-display-height").map(String::as_str),
        Some("468")
    );
    assert_eq!(
        resp.headers.get("x-display-generation").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        resp.headers
            .get("x-display-refresh-count")
            .map(String::as_str),
        Some("0")
    );
    assert_eq!(
        resp.headers.get("x-display-busy").map(String::as_str),
        Some("false")
    );
    assert_eq!(
        resp.headers.get("x-sim-time-ns").map(String::as_str),
        Some("0")
    );
    assert!(resp.body.starts_with(PNG_SIG));

    // 2. GET /api/screenshot?download=1 -> attachment disposition
    let dl = http_request(addr, "GET", "/api/screenshot?download=1", None, b"").await;
    assert_eq!(dl.status, 200);
    assert_eq!(
        dl.headers.get("content-disposition").map(String::as_str),
        Some("attachment; filename=\"m5-stopwatch-amoled-gen0.png\"")
    );
    assert!(dl.body.starts_with(PNG_SIG));

    // 3. GET /api/screenshot?format=json -> JSON with decodable base64 PNG
    let json_resp = http_request(addr, "GET", "/api/screenshot?format=json", None, b"").await;
    assert_eq!(json_resp.status, 200);
    let val: serde_json::Value = serde_json::from_slice(&json_resp.body).expect("valid json");
    assert_eq!(val["ok"], true);
    assert_eq!(val["board_id"], "m5-stopwatch");
    assert_eq!(val["peripheral_id"], "amoled");
    assert_eq!(val["width"], 468);
    assert_eq!(val["height"], 468);
    assert_eq!(val["mime_type"], "image/png");
    let b64 = val["data_base64"].as_str().expect("data_base64 string");
    let decoded = BASE64_STANDARD.decode(b64).expect("valid base64");
    assert!(decoded.starts_with(PNG_SIG));
    assert_eq!(decoded.len() as u64, val["size_bytes"].as_u64().unwrap());

    // 4. GET /api/screenshot?format=invalid -> 400
    let bad_fmt = http_request(addr, "GET", "/api/screenshot?format=bmp", None, b"").await;
    assert_eq!(bad_fmt.status, 400);
    let bad_val: serde_json::Value = serde_json::from_slice(&bad_fmt.body).expect("json error");
    assert_eq!(bad_val["ok"], false);

    // 5. GET /api/screenshot?display=nonexistent -> 404
    let missing = http_request(
        addr,
        "GET",
        "/api/screenshot?display=nonexistent",
        None,
        b"",
    )
    .await;
    assert_eq!(missing.status, 404);
    let miss_val: serde_json::Value = serde_json::from_slice(&missing.body).expect("json error");
    assert_eq!(miss_val["ok"], false);
    assert_eq!(miss_val["error"], "display peripheral not found");

    // 6. POST /api/screenshot with empty body -> 200 JSON with base64
    let post_empty = http_request(addr, "POST", "/api/screenshot", None, b"").await;
    assert_eq!(post_empty.status, 200);
    let empty_val: serde_json::Value =
        serde_json::from_slice(&post_empty.body).expect("valid json");
    assert_eq!(empty_val["ok"], true);
    assert!(empty_val["data_base64"].is_string());
    assert!(empty_val.get("saved_path").is_none());

    // 7. POST /api/screenshot with save_path and include_base64=false -> writes PNG to disk
    let tmp_dir = std::env::temp_dir().join(format!(
        "microemu-ui-screenshot-test-{}",
        std::process::id()
    ));
    let save_file = tmp_dir.join("nested").join("capture.png");
    let payload = serde_json::json!({
        "save_path": save_file.to_string_lossy(),
        "include_base64": false,
        "wait_idle": true,
        "timeout_ms": 1000
    })
    .to_string();
    let post_save = http_request(
        addr,
        "POST",
        "/api/screenshot",
        Some("application/json"),
        payload.as_bytes(),
    )
    .await;
    assert_eq!(post_save.status, 200);
    let save_val: serde_json::Value = serde_json::from_slice(&post_save.body).expect("valid json");
    assert_eq!(save_val["ok"], true);
    assert_eq!(
        save_val["saved_path"].as_str(),
        Some(save_file.to_string_lossy().as_ref())
    );
    assert!(save_val.get("data_base64").is_none());

    let disk_bytes = tokio::fs::read(&save_file).await.expect("read saved png");
    assert!(disk_bytes.starts_with(PNG_SIG));
    assert_eq!(
        disk_bytes.len() as u64,
        save_val["size_bytes"].as_u64().unwrap()
    );
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

    // 7b. POST /api/screenshot with non-JSON Content-Type (CSRF defense) -> 415
    let csrf_resp = http_request(
        addr,
        "POST",
        "/api/screenshot",
        Some("text/plain"),
        br#"{"wait_idle": false}"#,
    )
    .await;
    assert_eq!(csrf_resp.status, 415);
    let csrf_val: serde_json::Value =
        serde_json::from_slice(&csrf_resp.body).expect("json error for 415");
    assert_eq!(csrf_val["ok"], false);
    assert_eq!(csrf_val["error"], "Content-Type must be application/json");

    // 7c. POST /api/screenshot with application/json; charset=utf-8 -> 200
    let charset_resp = http_request(
        addr,
        "POST",
        "/api/screenshot",
        Some("application/json; charset=utf-8"),
        br#"{"include_base64": false}"#,
    )
    .await;
    assert_eq!(charset_resp.status, 200);

    // 8. Index page contains Screenshot button and takeScreenshot handler
    let idx = http_request(addr, "GET", "/", None, b"").await;
    assert_eq!(idx.status, 200);
    let html = String::from_utf8(idx.body).expect("utf8 html");
    assert!(html.contains("<button onclick=\"takeScreenshot()\">Screenshot</button>"));
    assert!(html.contains("async function takeScreenshot()"));

    server_task.abort();
}

#[tokio::test]
async fn crash_api_reports_no_crash_and_detected_crash() {
    let cpus = CpuBackendRegistry::with_builtins();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../boards")
        .join("m5-stopwatch.toml");
    let board = load_board_file(&path).expect("load board toml");
    let machine = Machine::build_offline(board, &cpus).expect("build offline machine");
    let handle = machine.handle();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let ui_handle = handle.clone();
    let server_task = tokio::spawn(async move {
        let _keep_machine = machine;
        let _ = serve_ui_on_listener(listener, ui_handle).await;
    });

    // 1. Before any crash -> crashed=false, crash=null
    let resp0 = http_request(addr, "GET", "/api/crash", None, b"").await;
    assert_eq!(resp0.status, 200);
    let val0: serde_json::Value = serde_json::from_slice(&resp0.body).expect("valid json");
    assert_eq!(val0["crashed"], false);
    assert!(val0["crash"].is_null());

    // 2. Inject Guru Meditation + Backtrace -> crashed=true, crash object populated
    handle.push_uart_line(
        "Guru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled.",
    );
    handle.push_uart_line("PC      : 0x42001234  EXCVADDR: 0x00000000");
    handle.push_uart_line("Backtrace: 0x42001234:0x3fc91000 0x42001300:0x3fc91020");

    let resp1 = http_request(addr, "GET", "/api/crash", None, b"").await;
    assert_eq!(resp1.status, 200);
    let val1: serde_json::Value = serde_json::from_slice(&resp1.body).expect("valid json");
    assert_eq!(val1["crashed"], true);
    assert!(
        val1["crash"]["reason"]
            .as_str()
            .unwrap()
            .contains("LoadProhibited")
    );
    assert_eq!(val1["crash"]["pc"], "0x42001234");
    assert_eq!(val1["crash"]["frames"].as_array().unwrap().len(), 2);

    server_task.abort();
}
