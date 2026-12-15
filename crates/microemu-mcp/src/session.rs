use anyhow::{Context, Result, anyhow, bail};
use microemu_config::{BoardConfig, discover_boards, load_board_file, parse_board_toml};
use microemu_core::{CpuBackendRegistry, HostCommand};
use microemu_machine::{CrashReport, Machine, MachineHandle, MachineLaunchOptions};
use microemu_ui::serve_ui_on_listener;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// Configuration for `McpServer` and its `SessionManager`.
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    /// Directory containing declarative `.toml` board configuration files.
    pub boards_dir: PathBuf,
    /// Path to `esp-emu` binary (auto-falls back to `~/.local/bin/esp-emu` if `"esp-emu"`).
    pub esp_emu_bin: PathBuf,
    /// Optional default bind address for spawning the Web UI alongside MCP sessions.
    /// `None`, `""`, or `"none"` disables automatic Web UI spawning unless requested per session.
    pub default_ui_addr: Option<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            boards_dir: PathBuf::from("boards"),
            esp_emu_bin: PathBuf::from("esp-emu"),
            default_ui_addr: None,
        }
    }
}

/// Shared lifecycle status for a session's background `Machine::run()` task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    Offline,
    Exited,
    Failed { error: String },
}

/// Parameters for launching a new emulator session via MCP `start_machine`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StartMachineRequest {
    pub board: Option<String>,
    pub board_toml: Option<String>,
    pub firmware: Option<String>,
    pub elf: Option<String>,
    pub efuse: Option<String>,
    pub sd_image: Option<String>,
    pub esp_emu: Option<String>,
    pub cosim_tcp: Option<String>,
    pub connect_cosim: bool,
    pub control_tcp: Option<String>,
    pub ui_addr: Option<String>,
    pub gdb_port: Option<u16>,
    pub gdb_halt: bool,
    pub net: Option<String>,
    pub wifi_ssid: Option<String>,
    pub wifi_password: Option<String>,
    pub extra_args: Vec<String>,
    pub session_id: Option<String>,
}

/// Serializable metadata summarizing a managed emulator session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub active: bool,
    pub board_id: String,
    pub board_name: String,
    pub chip: String,
    pub offline: bool,
    pub running: bool,
    pub status: SessionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cosim_tcp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_tcp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gdb_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elf: Option<String>,
    pub crashed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash_summary: Option<String>,
}

/// Snapshot handle returned for operating on a specific session without holding the manager lock.
#[derive(Clone)]
pub struct SessionContext {
    pub session_id: String,
    pub handle: MachineHandle,
    offline_machine: Option<Arc<StdMutex<Machine>>>,
    status: Arc<StdMutex<SessionStatus>>,
    last_crash: Arc<StdMutex<Option<CrashReport>>>,
}

impl SessionContext {
    /// Current lifecycle status of this session.
    pub fn status(&self) -> SessionStatus {
        self.status.lock().unwrap().clone()
    }

    /// Return the latest crash report captured for this session (or analyze on demand).
    pub fn last_crash(&self) -> Option<CrashReport> {
        self.last_crash
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.handle.last_crash())
    }

    /// Deliver a `HostCommand` to a peripheral, applying synchronously for offline sessions
    /// and asynchronously through `MachineHandle` for live sessions.
    pub fn send_peripheral_command(
        &self,
        peripheral_id: String,
        command: HostCommand,
    ) -> Result<()> {
        if let Some(ref machine) = self.offline_machine {
            let guard = machine.lock().unwrap();
            guard.apply_command_sync(&peripheral_id, command)
        } else {
            self.handle.send_peripheral_command(peripheral_id, command)
        }
    }
}

struct SessionEntry {
    id: String,
    board_id: String,
    board_name: String,
    chip: String,
    handle: MachineHandle,
    offline_machine: Option<Arc<StdMutex<Machine>>>,
    cosim_tcp: Option<String>,
    control_tcp: Option<String>,
    gdb_port: Option<u16>,
    ui_url: Option<String>,
    firmware: Option<String>,
    elf: Option<String>,
    status: Arc<StdMutex<SessionStatus>>,
    last_crash: Arc<StdMutex<Option<CrashReport>>>,
    run_task: Option<JoinHandle<()>>,
    ui_task: Option<JoinHandle<()>>,
}

impl SessionEntry {
    fn summary(&self, active_id: Option<&str>) -> SessionSummary {
        let status = self.status.lock().unwrap().clone();
        let offline = self.offline_machine.is_some();
        let crash = self
            .last_crash
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.handle.last_crash());
        SessionSummary {
            session_id: self.id.clone(),
            active: active_id == Some(self.id.as_str()),
            board_id: self.board_id.clone(),
            board_name: self.board_name.clone(),
            chip: self.chip.clone(),
            offline,
            running: self.handle.is_running() || matches!(status, SessionStatus::Running),
            status,
            cosim_tcp: self.cosim_tcp.clone(),
            control_tcp: self.control_tcp.clone(),
            gdb_port: self.gdb_port,
            ui_url: self.ui_url.clone(),
            firmware: self.firmware.clone(),
            elf: self.elf.clone(),
            crashed: crash.is_some(),
            crash_reason: crash.as_ref().map(|c| c.reason.clone()),
            crash_summary: crash.as_ref().map(|c| c.formatted.clone()),
        }
    }
}

struct ManagerState {
    next_id: u64,
    active_session: Option<String>,
    sessions: HashMap<String, SessionEntry>,
    starting_sessions: HashSet<String>,
    reserved_ports: HashSet<u16>,
}

struct StartReservationGuard {
    state: Arc<StdMutex<ManagerState>>,
    session_id: String,
    reserved_ports: Vec<u16>,
    committed: bool,
}

impl StartReservationGuard {
    fn release_ports(&mut self) {
        if self.reserved_ports.is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap();
        for port in self.reserved_ports.drain(..) {
            guard.reserved_ports.remove(&port);
        }
    }
}

impl Drop for StartReservationGuard {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap();
        if !self.committed {
            guard.starting_sessions.remove(&self.session_id);
        }
        for port in self.reserved_ports.drain(..) {
            guard.reserved_ports.remove(&port);
        }
    }
}

/// Manages one or more emulated `Machine` sessions for the MCP server.
pub struct SessionManager {
    config: McpServerConfig,
    state: Arc<StdMutex<ManagerState>>,
}

impl SessionManager {
    pub fn new(config: McpServerConfig) -> Self {
        Self {
            config,
            state: Arc::new(StdMutex::new(ManagerState {
                next_id: 1,
                active_session: None,
                sessions: HashMap::new(),
                starting_sessions: HashSet::new(),
                reserved_ports: HashSet::new(),
            })),
        }
    }

    async fn allocate_reserved_port(
        &self,
        held_listeners: &mut Vec<TcpListener>,
        reserved_here: &mut Vec<u16>,
    ) -> Result<u16> {
        let mut rejected_listeners = Vec::new();
        for _ in 0..64 {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .context("allocating free local TCP port")?;
            let port = listener.local_addr()?.port();
            let inserted = {
                let mut guard = self.state.lock().unwrap();
                if guard.reserved_ports.contains(&port) {
                    false
                } else {
                    guard.reserved_ports.insert(port);
                    true
                }
            };
            if inserted {
                held_listeners.push(listener);
                reserved_here.push(port);
                return Ok(port);
            }
            rejected_listeners.push(listener);
        }
        bail!("failed to allocate a unique free local TCP port")
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }

    /// Resolve the boards directory using configured path, `MICROEMU_BOARDS_DIR`,
    /// or paths relative to the current executable.
    pub fn resolve_boards_dir(&self) -> PathBuf {
        if self.config.boards_dir.exists() {
            return self.config.boards_dir.clone();
        }
        if let Ok(env_dir) = std::env::var("MICROEMU_BOARDS_DIR") {
            let p = PathBuf::from(env_dir);
            if p.exists() {
                return p;
            }
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            for rel in ["boards", "../boards", "../../boards", "../../../boards"] {
                let candidate = exe_dir.join(rel);
                if candidate.exists() {
                    return candidate;
                }
            }
        }
        self.config.boards_dir.clone()
    }

    /// Resolve the `esp-emu` executable path with `~/.local/bin/esp-emu` fallback.
    pub fn resolve_esp_emu_bin(&self, explicit: Option<&Path>) -> PathBuf {
        let path = explicit.unwrap_or(&self.config.esp_emu_bin);
        if path.exists() {
            return path.to_path_buf();
        }
        if path == Path::new("esp-emu")
            && let Ok(home) = std::env::var("HOME")
        {
            let candidate = PathBuf::from(home).join(".local/bin/esp-emu");
            if candidate.exists() {
                return candidate;
            }
        }
        path.to_path_buf()
    }

    /// Resolve a board by `.toml` file path or board ID in the resolved boards directory.
    pub fn resolve_board(&self, spec: &str) -> Result<BoardConfig> {
        let direct = Path::new(spec);
        if direct.exists() {
            return load_board_file(direct);
        }
        let boards_dir = self.resolve_boards_dir();
        let by_name = boards_dir.join(format!("{spec}.toml"));
        if by_name.exists() {
            return load_board_file(&by_name);
        }
        for (_path, cfg) in discover_boards(&boards_dir)? {
            if cfg.board.id.eq_ignore_ascii_case(spec) || cfg.board.name.eq_ignore_ascii_case(spec)
            {
                return Ok(cfg);
            }
        }
        Err(anyhow!(
            "board '{}' not found in '{}' (pass a board id or path to a .toml file)",
            spec,
            boards_dir.display()
        ))
    }

    /// Launch a full emulated machine session, optionally starting a live Web UI.
    pub async fn start_session(&self, req: StartMachineRequest) -> Result<SessionSummary> {
        let board_cfg = match (&req.board, &req.board_toml) {
            (_, Some(toml_str)) if !toml_str.trim().is_empty() => parse_board_toml(toml_str)?,
            (Some(spec), _) if !spec.trim().is_empty() => self.resolve_board(spec)?,
            _ => bail!("start_machine requires either 'board' or 'board_toml'"),
        };

        // Reserve session ID atomically before launching so concurrent calls cannot collide.
        let session_id = {
            let mut guard = self.state.lock().unwrap();
            let id = if let Some(ref requested) = req.session_id {
                let id = requested.trim().to_string();
                if id.is_empty() {
                    bail!("session_id must not be empty");
                }
                if guard.sessions.contains_key(&id) || guard.starting_sessions.contains(&id) {
                    bail!("session '{id}' already exists");
                }
                id
            } else {
                loop {
                    let id = format!("session-{}", guard.next_id);
                    guard.next_id += 1;
                    if !guard.sessions.contains_key(&id) && !guard.starting_sessions.contains(&id) {
                        break id;
                    }
                }
            };
            guard.starting_sessions.insert(id.clone());
            id
        };

        let mut reservation = StartReservationGuard {
            state: Arc::clone(&self.state),
            session_id: session_id.clone(),
            reserved_ports: Vec::new(),
            committed: false,
        };

        // Hold temporary TcpListeners while picking all auto-allocated ports for this session so
        // ports neither collide with each other nor with concurrently launching sessions.
        let mut held_listeners = Vec::new();
        let cosim_tcp = match req.cosim_tcp {
            Some(addr) if !addr.trim().is_empty() => addr,
            _ if req.connect_cosim => "127.0.0.1:5590".to_string(),
            _ => {
                let port = self
                    .allocate_reserved_port(&mut held_listeners, &mut reservation.reserved_ports)
                    .await?;
                format!("127.0.0.1:{port}")
            }
        };

        let control_tcp = if req.connect_cosim {
            None
        } else {
            match req.control_tcp {
                Some(addr) if !addr.trim().is_empty() => Some(addr),
                _ => {
                    let port = self
                        .allocate_reserved_port(
                            &mut held_listeners,
                            &mut reservation.reserved_ports,
                        )
                        .await?;
                    Some(format!("127.0.0.1:{port}"))
                }
            }
        };

        let gdb_port = match req.gdb_port {
            Some(0) => Some(
                self.allocate_reserved_port(&mut held_listeners, &mut reservation.reserved_ports)
                    .await?,
            ),
            other => other,
        };

        let esp_emu_bin = self.resolve_esp_emu_bin(req.esp_emu.as_deref().map(Path::new));

        let opts = MachineLaunchOptions {
            esp_emu_bin,
            firmware: req.firmware.as_ref().map(PathBuf::from),
            elf: req.elf.as_ref().map(PathBuf::from),
            efuse: req.efuse.as_ref().map(PathBuf::from),
            sd_image: req.sd_image.as_ref().map(PathBuf::from),
            cosim_tcp_addr: cosim_tcp.clone(),
            control_tcp_addr: control_tcp.clone(),
            external_cosim_only: req.connect_cosim,
            gdb_port,
            gdb_halt: req.gdb_halt,
            net_backend: req.net.clone(),
            wifi_ssid: req.wifi_ssid.clone(),
            wifi_password: req.wifi_password.clone(),
            extra_args: req.extra_args.clone(),
        };

        let cpus = CpuBackendRegistry::with_builtins();
        let board_id = board_cfg.board.id.clone();
        let board_name = board_cfg.board.name.clone();
        let chip = board_cfg.soc.chip.clone();

        // Release temporary listeners right before spawning esp-emu while keeping the ports
        // reserved in ManagerState::reserved_ports until Machine::launch finishes or fails.
        drop(held_listeners);

        let machine = Machine::launch(board_cfg, opts, &cpus).await?;
        reservation.release_ports();
        let handle = machine.handle();

        // Bind & spawn optional Web UI.
        let effective_ui = req
            .ui_addr
            .as_deref()
            .or(self.config.default_ui_addr.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"));

        let (ui_url, ui_task) = if let Some(bind_addr) = effective_ui {
            let listener = TcpListener::bind(bind_addr)
                .await
                .with_context(|| format!("binding Web UI listener on '{bind_addr}'"))?;
            let local_addr = listener.local_addr()?;
            let url = format!("http://{local_addr}");
            let ui_handle = handle.clone();
            let task = tokio::spawn(async move {
                if let Err(e) = serve_ui_on_listener(listener, ui_handle).await {
                    warn!("Web UI task exited with error: {e}");
                }
            });
            (Some(url), Some(task))
        } else {
            (None, None)
        };

        let status = Arc::new(StdMutex::new(SessionStatus::Running));
        let last_crash = Arc::new(StdMutex::new(None));
        let status_bg = Arc::clone(&status);
        let crash_bg = Arc::clone(&last_crash);
        let handle_bg = handle.clone();
        let sid_bg = session_id.clone();
        let run_task = tokio::spawn(async move {
            let run_res = machine.run().await;
            if let Some(report) = handle_bg.last_crash() {
                warn!(
                    session_id = %sid_bg,
                    reason = %report.reason,
                    "captured firmware crash report on session exit"
                );
                *crash_bg.lock().unwrap() = Some(report);
            }
            match run_res {
                Ok(()) => {
                    info!(session_id = %sid_bg, "machine session exited cleanly");
                    *status_bg.lock().unwrap() = SessionStatus::Exited;
                }
                Err(e) => {
                    warn!(session_id = %sid_bg, "machine session failed: {e}");
                    *status_bg.lock().unwrap() = SessionStatus::Failed {
                        error: e.to_string(),
                    };
                }
            }
        });

        let resolved_elf = req
            .elf
            .or_else(|| handle.elf_path().map(|p| p.display().to_string()));

        let entry = SessionEntry {
            id: session_id.clone(),
            board_id,
            board_name,
            chip,
            handle,
            offline_machine: None,
            cosim_tcp: Some(cosim_tcp),
            control_tcp,
            gdb_port,
            ui_url,
            firmware: req.firmware,
            elf: resolved_elf,
            status,
            last_crash,
            run_task: Some(run_task),
            ui_task,
        };

        let mut guard = self.state.lock().unwrap();
        let summary = entry.summary(Some(&session_id));
        guard.starting_sessions.remove(&session_id);
        guard.sessions.insert(session_id.clone(), entry);
        guard.active_session = Some(session_id);
        reservation.committed = true;
        Ok(summary)
    }

    /// Attach an already-constructed offline `Machine` as a managed session
    /// (useful for tests and offline peripheral inspection).
    pub async fn attach_offline_session(
        &self,
        session_id: Option<String>,
        machine: Machine,
    ) -> Result<String> {
        let handle = machine.handle();
        let cfg = handle.board_config();
        let mut guard = self.state.lock().unwrap();

        let id = match session_id {
            Some(s) => {
                let id = s.trim().to_string();
                if id.is_empty() {
                    bail!("session_id must not be empty");
                }
                if guard.sessions.contains_key(&id) || guard.starting_sessions.contains(&id) {
                    bail!("session '{id}' already exists");
                }
                id
            }
            None => loop {
                let candidate = format!("session-{}", guard.next_id);
                guard.next_id += 1;
                if !guard.sessions.contains_key(&candidate)
                    && !guard.starting_sessions.contains(&candidate)
                {
                    break candidate;
                }
            },
        };

        let entry = SessionEntry {
            id: id.clone(),
            board_id: cfg.board.id,
            board_name: cfg.board.name,
            chip: cfg.soc.chip,
            handle,
            offline_machine: Some(Arc::new(StdMutex::new(machine))),
            cosim_tcp: None,
            control_tcp: None,
            gdb_port: None,
            ui_url: None,
            firmware: None,
            elf: None,
            status: Arc::new(StdMutex::new(SessionStatus::Offline)),
            last_crash: Arc::new(StdMutex::new(None)),
            run_task: None,
            ui_task: None,
        };

        guard.sessions.insert(id.clone(), entry);
        guard.active_session = Some(id.clone());
        Ok(id)
    }

    /// Return the active session ID and summaries of all managed sessions.
    pub async fn list_sessions(&self) -> (Option<String>, Vec<SessionSummary>) {
        let guard = self.state.lock().unwrap();
        let active = guard.active_session.clone();
        let mut items: Vec<SessionSummary> = guard
            .sessions
            .values()
            .map(|e| e.summary(active.as_deref()))
            .collect();
        items.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        (active, items)
    }

    /// Resolve a session by explicit `session_id` or fall back to the active session.
    pub async fn get_session(&self, session_id: Option<&str>) -> Result<SessionContext> {
        let guard = self.state.lock().unwrap();
        let target_id = match session_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None => guard
                .active_session
                .clone()
                .ok_or_else(|| anyhow!("no active emulator session (call start_machine first)"))?,
        };
        let entry = guard
            .sessions
            .get(&target_id)
            .ok_or_else(|| anyhow!("session '{target_id}' not found"))?;
        Ok(SessionContext {
            session_id: entry.id.clone(),
            handle: entry.handle.clone(),
            offline_machine: entry.offline_machine.clone(),
            status: Arc::clone(&entry.status),
            last_crash: Arc::clone(&entry.last_crash),
        })
    }

    /// Stop a single session (explicit or active) and abort its UI / runner tasks cleanly.
    pub async fn stop_session(&self, session_id: Option<&str>) -> Result<String> {
        let entry = {
            let mut guard = self.state.lock().unwrap();
            let target_id = match session_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(id) => id.to_string(),
                None => guard
                    .active_session
                    .clone()
                    .ok_or_else(|| anyhow!("no active emulator session to stop"))?,
            };
            let removed = guard
                .sessions
                .remove(&target_id)
                .ok_or_else(|| anyhow!("session '{target_id}' not found"))?;
            if guard.active_session.as_deref() == Some(target_id.as_str()) {
                guard.active_session = guard.sessions.keys().next().cloned();
            }
            removed
        };

        let id = entry.id.clone();
        shutdown_entry(entry).await;
        Ok(id)
    }

    /// Stop all managed sessions cleanly.
    pub async fn stop_all(&self) {
        let entries: Vec<SessionEntry> = {
            let mut guard = self.state.lock().unwrap();
            guard.active_session = None;
            guard.sessions.drain().map(|(_, v)| v).collect()
        };
        for entry in entries {
            shutdown_entry(entry).await;
        }
    }
}

async fn shutdown_entry(entry: SessionEntry) {
    entry.handle.stop();
    if let Some(ui) = entry.ui_task {
        ui.abort();
    }
    if let Some(mut run) = entry.run_task
        && tokio::time::timeout(Duration::from_secs(2), &mut run)
            .await
            .is_err()
    {
        run.abort();
    }
    let mut status = entry.status.lock().unwrap();
    if matches!(*status, SessionStatus::Running | SessionStatus::Offline) {
        *status = SessionStatus::Exited;
    }
}
