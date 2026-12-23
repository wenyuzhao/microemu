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
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const OUTPUT_RING_CAP: usize = 2000;

fn is_stderr_warn_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "panic",
        "backtrace",
        "guru meditation",
        "abort",
        "fatal",
        "error",
        "exception",
        "trapped",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

async fn drain_reader_tasks(
    stdout_task: &mut Option<JoinHandle<()>>,
    stderr_task: &mut Option<JoinHandle<()>>,
    timeout: Duration,
) {
    let st = stdout_task.take();
    let et = stderr_task.take();
    let _ = tokio::time::timeout(timeout, async {
        match (st, et) {
            (Some(a), Some(b)) => {
                let _ = tokio::join!(a, b);
            }
            (Some(a), None) => {
                let _ = a.await;
            }
            (None, Some(b)) => {
                let _ = b.await;
            }
            (None, None) => {}
        }
    })
    .await;
}

fn format_captured_output(
    stderr_lines: &Arc<Mutex<VecDeque<String>>>,
    uart_lines: &Arc<Mutex<VecDeque<String>>>,
) -> String {
    let mut parts = Vec::new();
    {
        let guard = stderr_lines.lock().unwrap();
        if !guard.is_empty() {
            let start = guard.len().saturating_sub(30);
            let tail: Vec<&str> = guard.iter().skip(start).map(String::as_str).collect();
            parts.push(format!("stderr:\n{}", tail.join("\n")));
        }
    }
    {
        let guard = uart_lines.lock().unwrap();
        if !guard.is_empty() {
            let start = guard.len().saturating_sub(20);
            let tail: Vec<&str> = guard.iter().skip(start).map(String::as_str).collect();
            parts.push(format!("stdout/uart:\n{}", tail.join("\n")));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("\n{}", parts.join("\n"))
    }
}

/// Manages the `esp-emu` child process and collects its UART console and stderr output.
pub struct EspEmuRunner {
    child: Child,
    pub cosim_addr: String,
    pub control_addr: Option<String>,
    pub uart_lines: Arc<Mutex<VecDeque<String>>>,
    pub uart_total_lines: Arc<AtomicU64>,
    pub stderr_lines: Arc<Mutex<VecDeque<String>>>,
    pub stderr_total_lines: Arc<AtomicU64>,
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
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
        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(512)));
        let stderr_total_lines = Arc::new(AtomicU64::new(0));

        let mut stdout_task = child.stdout.take().map(|stdout| {
            let log_buf = Arc::clone(&uart_lines);
            let total_lines = Arc::clone(&uart_total_lines);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let mut guard = log_buf.lock().unwrap();
                    if guard.len() >= OUTPUT_RING_CAP {
                        guard.pop_front();
                    }
                    guard.push_back(line);
                    total_lines.fetch_add(1, Ordering::Release);
                }
            })
        });

        let mut stderr_task = child.stderr.take().map(|stderr| {
            let err_buf = Arc::clone(&stderr_lines);
            let total_lines = Arc::clone(&stderr_total_lines);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if is_stderr_warn_line(&line) {
                        warn!(target: "esp_emu::stderr", "{line}");
                    } else {
                        debug!(target: "esp_emu::stderr", "{line}");
                    }
                    let mut guard = err_buf.lock().unwrap();
                    if guard.len() >= OUTPUT_RING_CAP {
                        guard.pop_front();
                    }
                    guard.push_back(line);
                    total_lines.fetch_add(1, Ordering::Release);
                }
            })
        });

        // Wait until `--cosim-tcp` accepts TCP connections (or child exits early).
        let cosim_addr = spec.cosim_tcp_addr.clone();
        let mut ready = false;
        for _ in 0..100 {
            if let Some(status) = child.try_wait()? {
                drain_reader_tasks(
                    &mut stdout_task,
                    &mut stderr_task,
                    Duration::from_millis(150),
                )
                .await;
                let captured = format_captured_output(&stderr_lines, &uart_lines);
                bail!("esp-emu exited immediately with status {status}{captured}");
            }
            if TcpStream::connect(&cosim_addr).await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !ready {
            let _ = child.kill().await;
            drain_reader_tasks(
                &mut stdout_task,
                &mut stderr_task,
                Duration::from_millis(150),
            )
            .await;
            let captured = format_captured_output(&stderr_lines, &uart_lines);
            bail!("timed out waiting for esp-emu --cosim-tcp at {cosim_addr}{captured}");
        }

        Ok(Self {
            child,
            cosim_addr,
            control_addr: spec.control_tcp_addr.clone(),
            uart_lines,
            uart_total_lines,
            stderr_lines,
            stderr_total_lines,
            stdout_task,
            stderr_task,
        })
    }

    /// Await the stdout and stderr pipe reader tasks up to `timeout` so final crash/backtrace
    /// output is not truncated after `esp-emu` exits.
    pub async fn drain_output(&mut self, timeout: Duration) {
        drain_reader_tasks(&mut self.stdout_task, &mut self.stderr_task, timeout).await;
    }

    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    pub async fn stop(&mut self) {
        if let Err(e) = self.child.kill().await {
            warn!("failed to stop esp-emu: {e}");
        }
        self.drain_output(Duration::from_millis(100)).await;
    }
}
