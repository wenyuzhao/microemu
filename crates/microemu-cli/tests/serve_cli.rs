use microemu_server::SKILL_MD;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn microemu_bin() -> &'static str {
    env!("CARGO_BIN_EXE_microemu")
}

fn workspace_boards_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards")
}

#[test]
fn cli_serve_print_skill() {
    let output = Command::new(microemu_bin())
        .args(["serve", "--print-skill"])
        .output()
        .expect("run microemu serve --print-skill");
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
fn cli_serve_export_skill() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "microemu-cli-export-skill-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);

    let output = Command::new(microemu_bin())
        .args(["serve", "--export-skill"])
        .arg(&tmp_dir)
        .output()
        .expect("run microemu serve --export-skill");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let exported = tmp_dir.join("SKILL.md");
    assert!(exported.exists(), "expected {} to exist", exported.display());
    let content = std::fs::read_to_string(&exported).expect("read exported SKILL.md");
    assert_eq!(content, SKILL_MD);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cli_serve_stdio_pure_jsonrpc_stdout() {
    let mut child = Command::new(microemu_bin())
        .arg("--boards-dir")
        .arg(workspace_boards_dir())
        .args(["serve", "--transport", "stdio"])
        .env("RUST_LOG", "debug")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn microemu serve --transport stdio");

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
        3,
        "expected exactly 3 JSON-RPC response lines on stdout, got:\n{stdout}"
    );

    let responses: Vec<Value> = lines
        .iter()
        .map(|l| {
            serde_json::from_str::<Value>(l)
                .unwrap_or_else(|e| panic!("non-JSON leaked to stdout: '{l}' ({e})"))
        })
        .collect();

    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["result"]["tools"].as_array().unwrap().len(), 24);
    assert_eq!(responses[2]["id"], 3);
    assert!(
        responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("How to Run ESP32 Firmware")
    );
}

#[test]
fn cli_microemu_boards_dir_env_overrides_cwd_boards() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "microemu-cli-env-boards-{}",
        std::process::id()
    ));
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
        !stdout.contains("m5stopwatch"),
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
    assert!(flag_stdout.contains("m5stopwatch"));
    assert!(!flag_stdout.contains("env-override-board"));
}
