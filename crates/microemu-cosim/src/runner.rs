use anyhow::{Context, Result, bail};
use microemu_core::{CpuBackend, EmulatorLaunchSpec};
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tracing::{debug, info, warn};

/// Manages the `esp-emu` child process and collects its UART console output.
pub struct EspEmuRunner {
    child: Child,
    pub cosim_addr: String,
    pub control_addr: Option<String>,
    pub uart_lines: Arc<Mutex<VecDeque<String>>>,
    pub uart_total_lines: Arc<AtomicU64>,
}

impl EspEmuRunner {
    pub async fn spawn(backend: &dyn CpuBackend, spec: &EmulatorLaunchSpec) -> Result<Self> {
        let args = backend.build_cli_args(spec)?;
        info!(
            bin = %spec.esp_emu_bin.display(),
            args = ?args,
            "spawning esp-emu"
        );

        let mut cmd = Command::new(&spec.esp_emu_bin);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn esp-emu binary at '{}' (install via espressif/esp-emulator install.sh or pass --esp-emu)",
                spec.esp_emu_bin.display()
            )
        })?;

        let uart_lines = Arc::new(Mutex::new(VecDeque::with_capacity(1024)));
        let uart_total_lines = Arc::new(AtomicU64::new(0));

        if let Some(stdout) = child.stdout.take() {
            let log_buf = Arc::clone(&uart_lines);
            let total_lines = Arc::clone(&uart_total_lines);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let mut guard = log_buf.lock().unwrap();
                    if guard.len() >= 2000 {
                        guard.pop_front();
                    }
                    guard.push_back(line);
                    total_lines.fetch_add(1, Ordering::Release);
                }
            });
        }

        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    debug!(target: "esp_emu::stderr", "{line}");
                }
            });
        }

        // Wait until `--cosim-tcp` accepts TCP connections (or child exits early).
        let cosim_addr = spec.cosim_tcp_addr.clone();
        let mut ready = false;
        for _ in 0..100 {
            if let Some(status) = child.try_wait()? {
                bail!("esp-emu exited immediately with status {status}");
            }
            if TcpStream::connect(&cosim_addr).await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !ready {
            let _ = child.kill().await;
            bail!("timed out waiting for esp-emu --cosim-tcp at {cosim_addr}");
        }

        Ok(Self {
            child,
            cosim_addr,
            control_addr: spec.control_tcp_addr.clone(),
            uart_lines,
            uart_total_lines,
        })
    }

    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    pub async fn stop(&mut self) {
        if let Err(e) = self.child.kill().await {
            warn!("failed to stop esp-emu: {e}");
        }
    }
}
