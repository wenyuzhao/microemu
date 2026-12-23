use microemu_config::load_board_file;
use microemu_core::{CpuBackendRegistry, DisplayKind, DisplayShape, HostCommand};
use microemu_machine::{Machine, ScreenshotOptions};
use std::path::Path;
use std::time::Instant;

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn build_board(board_filename: &str) -> Machine {
    let cpus = CpuBackendRegistry::with_builtins();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../boards")
        .join(board_filename);
    let board = load_board_file(&path).expect("load board toml");
    Machine::build_offline(board, &cpus).expect("build offline machine")
}

#[tokio::test]
async fn handle_helpers_and_screenshot_capture_on_m5_stopwatch() {
    let machine = build_board("m5-stopwatch.toml");
    let handle = machine.handle();

    assert_eq!(handle.board_config().board.id, "m5-stopwatch");
    assert!(!handle.is_running());
    assert_eq!(handle.primary_touch_id().as_deref(), Some("touch"));
    assert_eq!(handle.display_ids(), vec!["amoled".to_string()]);

    let shot = handle
        .screenshot(None)
        .expect("screenshot call")
        .expect("primary screenshot present");
    assert_eq!(shot.board_id, "m5-stopwatch");
    assert_eq!(shot.peripheral_id, "amoled");
    assert_eq!(shot.width, 468);
    assert_eq!(shot.height, 468);
    assert_eq!(shot.kind, DisplayKind::AmoledRgb);
    assert_eq!(shot.shape, DisplayShape::Round);
    assert_eq!(shot.rotation, 0);
    assert!(!shot.busy);
    assert!(shot.png.starts_with(PNG_SIG));

    // Explicit display ID lookup
    let by_id = handle
        .screenshot(Some("amoled"))
        .expect("screenshot by id")
        .expect("amoled display found");
    assert_eq!(by_id.peripheral_id, "amoled");
    assert!(by_id.png.starts_with(PNG_SIG));

    // Nonexistent or non-display peripheral returns Ok(None)
    assert!(handle.screenshot(Some("nonexistent")).unwrap().is_none());
    assert!(handle.screenshot(Some("imu")).unwrap().is_none());

    // capture_screenshot with satisfied conditions completes promptly
    let cap = handle
        .capture_screenshot(ScreenshotOptions {
            display_id: None,
            wait_idle: true,
            min_generation: Some(0),
            timeout_ms: 1000,
        })
        .await
        .expect("capture_screenshot")
        .expect("captured frame");
    assert!(cap.png.starts_with(PNG_SIG));

    // capture_screenshot for missing display returns Ok(None) immediately without waiting for timeout
    let start = Instant::now();
    let missing = handle
        .capture_screenshot(ScreenshotOptions {
            display_id: Some("nonexistent".to_string()),
            wait_idle: true,
            min_generation: Some(99),
            timeout_ms: 5000,
        })
        .await
        .expect("missing display capture");
    assert!(missing.is_none());
    assert!(start.elapsed().as_millis() < 1000);

    // capture_screenshot with unreachable min_generation times out and returns latest frame
    let timed_out = handle
        .capture_screenshot(ScreenshotOptions {
            display_id: None,
            wait_idle: false,
            min_generation: Some(999),
            timeout_ms: 60,
        })
        .await
        .expect("timed out capture")
        .expect("still returns latest frame");
    assert!(timed_out.png.starts_with(PNG_SIG));

    // control_command fails cleanly when control TCP is not configured
    let err = handle.control_command("ping").await.unwrap_err();
    assert!(err.to_string().contains("control TCP is not configured"));
}

#[test]
fn send_peripheral_command_validates_peripheral_id() {
    let machine = build_board("m5-stopwatch.toml");
    let handle = machine.handle();

    let err = handle
        .send_peripheral_command(
            "nonexistent_peripheral".to_string(),
            HostCommand::ButtonPress,
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("unknown peripheral"),
        "unexpected error: {err}"
    );

    // Valid peripheral ID succeeds while machine command receiver is alive.
    handle
        .send_peripheral_command("btn_a".to_string(), HostCommand::ButtonPress)
        .expect("valid peripheral_id should enqueue command");

    // Lightweight display_status works without PNG encoding.
    let (pid, generation, refresh_count, busy, sim_time_ns) =
        handle.display_status(None).expect("primary display status");
    assert_eq!(pid, "amoled");
    assert_eq!(generation, 0);
    assert_eq!(refresh_count, 0);
    assert!(!busy);
    assert_eq!(sim_time_ns, 0);
}
