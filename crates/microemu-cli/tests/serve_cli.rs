use microemu_server::SKILL_MD;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn microemu_bin() -> &'static str {
    env!("CARGO_BIN_EXE_microemu")
}

fn workspace_boards_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards")
}

fn free_addr() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    l.local_addr().expect("local_addr")
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn raw_http(addr: SocketAddr, method: &str, path: &str, body: Option<&[u8]>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect http");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(b) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if let Some(b) = body {
        stream.write_all(b).unwrap();
    }
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    (status, rest.to_string())
}

fn wait_for_health(addr: SocketAddr) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let req = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            if s.write_all(req.as_bytes()).is_ok() {
                let mut buf = Vec::new();
                let _ = s.read_to_end(&mut buf);
                let text = String::from_utf8_lossy(&buf);
                if let Some((_, body)) = text.split_once("\r\n\r\n")
                    && let Ok(v) = serde_json::from_str::<Value>(body)
                {
                    return v;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for HTTP server at {addr}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn cli_mcp_print_skill() {
    let output = Command::new(microemu_bin())
        .args(["mcp", "--print-skill"])
        .output()
        .expect("run microemu mcp --print-skill");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    assert!(stdout.starts_with("---\nname: microemu\n"));
    assert_eq!(stdout, SKILL_MD);
}

#[test]
fn cli_mcp_export_skill() {
    let tmp_dir =
        std::env::temp_dir().join(format!("microemu-cli-export-skill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);

    let output = Command::new(microemu_bin())
        .args(["mcp", "--export-skill"])
        .arg(&tmp_dir)
        .output()
        .expect("run microemu mcp --export-skill");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let exported = tmp_dir.join("SKILL.md");
    assert!(
        exported.exists(),
        "expected {} to exist",
        exported.display()
    );
    let content = std::fs::read_to_string(&exported).expect("read exported SKILL.md");
    assert_eq!(content, SKILL_MD);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cli_mcp_stdio_pure_jsonrpc_stdout() {
    let mut child = Command::new(microemu_bin())
        .arg("--boards-dir")
        .arg(workspace_boards_dir())
        .args(["mcp", "--transport", "stdio"])
        .env("RUST_LOG", "debug")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn microemu mcp --transport stdio");

    let mut stdin = child.stdin.take().expect("stdin");
    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "cli-test", "version": "1.0" }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "get_skill", "arguments": { "section": "run" } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "upload_artifact",
                "arguments": { "filename": "fw.bin", "data_base64": "AQID" }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "start_machine",
                "arguments": { "board": "m5-stopwatch", "firmware_upload_id": "up-1" }
            }
        }),
    ];

    for req in &requests {
        writeln!(stdin, "{}", serde_json::to_string(req).unwrap()).unwrap();
    }
    drop(stdin);

    let output = child.wait_with_output().expect("wait for microemu");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines.len(),
        5,
        "expected exactly 5 JSON-RPC response lines on stdout, got:\n{stdout}"
    );

    let responses: Vec<Value> = lines
        .iter()
        .map(|l| {
            serde_json::from_str::<Value>(l)
                .unwrap_or_else(|e| panic!("non-JSON leaked to stdout: '\''{l}'\'' ({e})"))
        })
        .collect();

    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(responses[1]["id"], 2);
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    assert!(
        !tools.iter().any(|t| t["name"] == "upload_artifact"),
        "stdio tools/list must not include upload_artifact"
    );
    let start_props =
        tools.iter().find(|t| t["name"] == "start_machine").unwrap()["inputSchema"]["properties"]
            .as_object()
            .unwrap();
    assert!(
        !start_props.contains_key("firmware_upload_id"),
        "stdio start_machine schema must not include firmware_upload_id"
    );
    assert_eq!(responses[2]["id"], 3);
    assert!(
        responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("How to Run ESP32 Firmware")
    );
    assert_eq!(responses[3]["id"], 4);
    assert_eq!(responses[3]["result"]["isError"], true);
    let up_err = responses[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        up_err.contains("stdio") && up_err.contains("local file paths"),
        "unexpected upload_artifact error: {up_err}"
    );
    assert_eq!(responses[4]["id"], 5);
    assert_eq!(responses[4]["result"]["isError"], true);
    let start_err = responses[4]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        start_err.contains("stdio") && start_err.contains("local file paths"),
        "unexpected start_machine firmware_upload_id error: {start_err}"
    );
}

#[test]
fn cli_serve_exposes_webui_api_and_mcp_while_mcp_http_exposes_mcp_only() {
    // 1. `microemu serve`: Web UI + REST API + HTTP MCP
    let serve_addr = free_addr();
    let _serve_guard = ChildGuard(
        Command::new(microemu_bin())
            .arg("--boards-dir")
            .arg(workspace_boards_dir())
            .args(["serve", "--bind", &serve_addr.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn microemu serve"),
    );

    let serve_health = wait_for_health(serve_addr);
    assert_eq!(serve_health["mode"], "serve");
    assert_eq!(serve_health["active_ws_sessions"], 0);
    assert_eq!(serve_health["mcp_http_sessions"], 0);

    let (status, body) = raw_http(serve_addr, "GET", "/", None);
    assert_eq!(status, 200);
    assert!(body.contains("<!DOCTYPE html>"));

    let (status, body) = raw_http(serve_addr, "GET", "/api/boards", None);
    assert_eq!(status, 200);
    assert!(body.contains("m5-stopwatch"));

    let init = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "serve-test", "version": "1.0" }
        }
    }))
    .unwrap();
    let (status, body) = raw_http(serve_addr, "POST", "/mcp", Some(&init));
    assert_eq!(status, 200);
    assert!(body.contains("2025-03-26"));

    // 2. `microemu mcp --transport http`: MCP-only (NO Web UI, NO REST API)
    let mcp_addr = free_addr();
    let _mcp_guard = ChildGuard(
        Command::new(microemu_bin())
            .arg("--boards-dir")
            .arg(workspace_boards_dir())
            .args([
                "mcp",
                "--transport",
                "http",
                "--bind",
                &mcp_addr.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn microemu mcp --transport http"),
    );

    let mcp_health = wait_for_health(mcp_addr);
    assert_eq!(mcp_health["mode"], "mcp");

    let (status, body) = raw_http(mcp_addr, "POST", "/mcp", Some(&init));
    assert_eq!(status, 200);
    assert!(body.contains("2025-03-26"));

    let (status, _) = raw_http(mcp_addr, "GET", "/", None);
    assert_eq!(status, 404, "mcp --transport http must not serve Web UI");

    let (status, _) = raw_http(mcp_addr, "GET", "/api/boards", None);
    assert_eq!(status, 404, "mcp --transport http must not serve REST API");
}

#[test]
fn cli_microemu_boards_dir_env_overrides_cwd_boards() {
    let tmp_dir =
        std::env::temp_dir().join(format!("microemu-cli-env-boards-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let custom_toml = r#"
[board]
id = "env-override-board"
name = "Env Override Board"
manufacturer = "Test"

[soc]
chip = "esp32s3"
"#;
    std::fs::write(tmp_dir.join("env-override-board.toml"), custom_toml).unwrap();

    // Run from workspace root where `./boards` exists; MICROEMU_BOARDS_DIR must win.
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(microemu_bin())
        .current_dir(&workspace_root)
        .env("MICROEMU_BOARDS_DIR", &tmp_dir)
        .arg("list-boards")
        .output()
        .expect("run microemu list-boards with MICROEMU_BOARDS_DIR");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    assert!(
        stdout.contains("env-override-board"),
        "expected env-override-board in stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("m5-stopwatch"),
        "did not expect default ./boards entries when MICROEMU_BOARDS_DIR is set:\n{stdout}"
    );

    // Explicit `--boards-dir` flag must override MICROEMU_BOARDS_DIR.
    let flag_output = Command::new(microemu_bin())
        .current_dir(&workspace_root)
        .env("MICROEMU_BOARDS_DIR", &tmp_dir)
        .arg("--boards-dir")
        .arg(workspace_boards_dir())
        .arg("list-boards")
        .output()
        .expect("run microemu --boards-dir list-boards");
    let _ = std::fs::remove_dir_all(&tmp_dir);

    assert!(flag_output.status.success());
    let flag_stdout = String::from_utf8(flag_output.stdout).expect("utf8 stdout");
    assert!(flag_stdout.contains("m5-stopwatch"));
    assert!(!flag_stdout.contains("env-override-board"));
}
