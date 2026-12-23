use microemu_config::discover_boards;
use microemu_core::CpuBackendRegistry;
use microemu_cosim::{ControlClient, CosimConnection, build_claims};
use microemu_peripherals::build_peripheral;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::process::Command;

/// Live end-to-end integration test against the real `espressif/esp-emulator` binary!
/// Spawns `esp-emu --chip esp32s3 --strap-mode 0x02` (boots the real ESP32-S3 mask ROM),
/// verifies `--control-tcp` ping, and registers EVERY peripheral of ALL 6 boards over
/// `--cosim-tcp` to prove 100% protocol compatibility and zero hardware claim conflicts.
#[tokio::test]
async fn live_esp_emu_registers_all_six_boards_cleanly() {
    let esp_emu = match microemu_cosim::resolve_esp_emu_bin(None) {
        Ok(p) if p.exists() => p,
        Ok(p) => {
            eprintln!(
                "skipping live_esp_emu test: esp-emu binary not available at {}",
                p.display()
            );
            return;
        }
        Err(e) => {
            eprintln!("skipping live_esp_emu test: {e}");
            return;
        }
    };

    let cpus = CpuBackendRegistry::with_builtins();
    let boards = discover_boards(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards"))
        .expect("discover boards/");
    assert_eq!(boards.len(), 6);

    for (idx, (_path, cfg)) in boards.into_iter().enumerate() {
        let cosim_port = 15600 + (idx as u16) * 2;
        let ctrl_port = cosim_port + 1;
        let cosim_addr = format!("127.0.0.1:{cosim_port}");
        let ctrl_addr = format!("127.0.0.1:{ctrl_port}");

        let mut child = Command::new(&esp_emu)
            .args([
                "--chip",
                cpus.get(&cfg.soc.chip)
                    .unwrap()
                    .descriptor()
                    .esp_emu_chip_flag
                    .as_str(),
                "--strap-mode",
                "0x02",
                "--psram-size",
                &format!("{}M", cfg.soc.psram_mb),
                "--cosim-tcp",
                &cosim_addr,
                "--control-tcp",
                &ctrl_addr,
                "--log-color",
                "never",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn esp-emu");

        // Wait for --cosim-tcp ready
        let mut ready = false;
        for _ in 0..80 {
            if TcpStream::connect(&cosim_addr).await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            ready,
            "esp-emu did not open {cosim_addr} for board {}",
            cfg.board.id
        );

        // Verify --control-tcp ping
        let pong = ControlClient::new(&ctrl_addr)
            .ping()
            .await
            .expect("control-tcp ping");
        assert!(
            pong.to_lowercase().contains("pong") || pong.to_lowercase().contains("ok"),
            "unexpected control-tcp ping response: '{pong}'"
        );

        // Register EVERY peripheral of this board with real esp-emu!
        let mut conns = Vec::new();
        for pcfg in &cfg.peripherals {
            let p = build_peripheral(pcfg, &cfg.buses).unwrap();
            let claims = build_claims(&p.claims());
            if claims.is_empty() {
                continue;
            }
            let conn = CosimConnection::connect_and_register(&cosim_addr, &pcfg.id, claims)
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "esp-emu rejected peripheral '{}' on board '{}': {e}",
                        pcfg.id, cfg.board.id
                    )
                });
            assert!(conn.ack.accepted);
            assert_eq!(conn.ack.chip, "esp32s3");
            conns.push(conn);
        }
        assert!(
            !conns.is_empty(),
            "board {} should register at least one cosim peripheral",
            cfg.board.id
        );

        drop(conns);
        let _ = child.kill().await;
    }
}
