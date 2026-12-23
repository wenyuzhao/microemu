use crate::uploads::ArtifactStore;
use anyhow::{Context, Result, anyhow, bail};
use microemu_config::{
    BoardConfig, StorageConfig, discover_boards, load_board_file, parse_board_toml,
};
use microemu_core::{CpuBackendRegistry, HostCommand};
use microemu_machine::{CrashReport, Machine, MachineHandle, MachineLaunchOptions};
use microemu_ui::serve_ui_on_listener;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    /// Path to `esp-emu` binary (uses the bundled `esp-emu` when set to `"esp-emu"` or empty).
    pub esp_emu_bin: PathBuf,
    /// Optional default bind address for spawning the Web UI alongside MCP sessions.
    /// `None`, `""`, or `"none"` disables automatic Web UI spawning unless requested per session.
    pub default_ui_addr: Option<String>,
    /// Optional parent directory for the server-owned temporary root directory.
    /// Defaults to `std::env::temp_dir()`, where a unique `microemu-server-<pid>-<seq>/`
    /// directory is created on startup and removed entirely on shutdown/drop.
    pub temp_dir: Option<PathBuf>,
    /// Whether artifact upload tools (`upload_artifact`, `list_uploads`, `delete_upload`)
    /// and `*_upload_id` parameters are enabled on this transport.
    /// Defaults to `true` for HTTP MCP; explicitly set to `false` in `stdio` mode.
    pub allow_uploads: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            boards_dir: PathBuf::from("boards"),
            esp_emu_bin: PathBuf::from("esp-emu"),
            default_ui_addr: None,
            temp_dir: None,
            allow_uploads: true,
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

/// Parameters for launching a new emulator session via MCP `start_machine` or REST `POST /api/sessions`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StartMachineRequest {
    pub board: Option<String>,
    pub board_toml: Option<String>,
    pub firmware: Option<String>,
    pub firmware_upload_id: Option<String>,
    pub elf: Option<String>,
    pub elf_upload_id: Option<String>,
    pub efuse: Option<String>,
    pub efuse_upload_id: Option<String>,
    pub sd_image: Option<String>,
    pub sd_upload_id: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sd_image: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sd_upload_id: Option<String>,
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
    control_tcp: Option<String>,
    status: Arc<StdMutex<SessionStatus>>,
    last_crash: Arc<StdMutex<Option<CrashReport>>>,
    sd_image: Arc<StdMutex<Option<PathBuf>>>,
    sd_upload_id: Arc<StdMutex<Option<String>>>,
}

impl SessionContext {
    /// Current lifecycle status of this session.
    pub fn status(&self) -> SessionStatus {
        self.status.lock().unwrap().clone()
    }

    /// Returns `true` if this is an offline session (not backed by a live `esp-emu` process).
    pub fn is_offline(&self) -> bool {
        self.offline_machine.is_some()
    }

    /// Configured `--control-tcp` address, if any.
    pub fn control_tcp(&self) -> Option<&str> {
        self.control_tcp.as_deref()
    }

    /// Currently attached SD card image path, if any.
    pub fn sd_image(&self) -> Option<PathBuf> {
        self.sd_image.lock().unwrap().clone()
    }

    /// Currently attached SD card artifact upload ID, if any.
    pub fn sd_upload_id(&self) -> Option<String> {
        self.sd_upload_id.lock().unwrap().clone()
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
    sd_image: Arc<StdMutex<Option<PathBuf>>>,
    sd_upload_id: Arc<StdMutex<Option<String>>>,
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
        let sd_image = self.sd_image.lock().unwrap().clone();
        let sd_upload_id = self.sd_upload_id.lock().unwrap().clone();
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
            sd_image,
            sd_upload_id,
            crashed: crash.is_some(),
            crash_reason: crash.as_ref().map(|c| c.reason.clone()),
            crash_summary: crash.as_ref().map(|c| c.formatted.clone()),
        }
    }

    fn context(&self) -> SessionContext {
        SessionContext {
            session_id: self.id.clone(),
            handle: self.handle.clone(),
            offline_machine: self.offline_machine.clone(),
            control_tcp: self.control_tcp.clone(),
            status: Arc::clone(&self.status),
            last_crash: Arc::clone(&self.last_crash),
            sd_image: Arc::clone(&self.sd_image),
            sd_upload_id: Arc::clone(&self.sd_upload_id),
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

/// Manages one or more emulated `Machine` sessions and uploaded artifacts.
pub struct SessionManager {
    config: McpServerConfig,
    artifacts: Arc<ArtifactStore>,
    state: Arc<StdMutex<ManagerState>>,
}

impl SessionManager {
    pub fn new_in_parent(config: McpServerConfig, parent_dir: &Path, label: &str) -> Self {
        let artifacts = Arc::new(
            ArtifactStore::new_ephemeral(parent_dir, label).unwrap_or_else(|e| {
                panic!(
                    "failed to initialize ephemeral artifact store (parent={}, label={label}): {e:#}",
                    parent_dir.display()
                )
            }),
        );

        Self {
            config,
            artifacts,
            state: Arc::new(StdMutex::new(ManagerState {
                next_id: 1,
                active_session: None,
                sessions: HashMap::new(),
                starting_sessions: HashSet::new(),
                reserved_ports: HashSet::new(),
            })),
        }
    }

    pub fn artifacts(&self) -> &Arc<ArtifactStore> {
        &self.artifacts
    }

    pub fn workspace_dir(&self) -> &Path {
        self.artifacts.root_dir()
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

    /// Returns `true` if artifact upload tools and `*_upload_id` parameters are enabled.
    pub fn allow_uploads(&self) -> bool {
        self.config.allow_uploads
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

    /// Discover all built-in boards in the resolved `boards_dir`.
    pub fn discover_all_boards(&self) -> Result<Vec<(PathBuf, BoardConfig)>> {
        let boards_dir = self.resolve_boards_dir();
        if !boards_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = discover_boards(&boards_dir)?;
        out.sort_by(|a, b| a.1.board.id.cmp(&b.1.board.id));
        Ok(out)
    }

    /// Resolve the `esp-emu` executable path, delegating to the bundled binary when no custom override is provided.
    pub fn resolve_esp_emu_bin(&self, explicit: Option<&Path>) -> PathBuf {
        let candidate = explicit.unwrap_or(&self.config.esp_emu_bin);
        microemu_cosim::resolve_esp_emu_bin(Some(candidate)).unwrap_or_else(|e| {
            tracing::warn!(
                error = %e,
                fallback = %self.config.esp_emu_bin.display(),
                "failed to resolve bundled esp-emu binary; falling back to configured path"
            );
            self.config.esp_emu_bin.clone()
        })
    }

    /// Resolve a board by `.toml` file path or board ID, returning both the parsed config and its file path.
    pub fn resolve_board_with_path(&self, spec: &str) -> Result<(BoardConfig, PathBuf)> {
        let direct = Path::new(spec);
        if direct.exists() {
            return Ok((load_board_file(direct)?, direct.to_path_buf()));
        }

        let boards_dir = self.resolve_boards_dir();
        let by_name = boards_dir.join(format!("{spec}.toml"));
        if by_name.exists() {
            return Ok((load_board_file(&by_name)?, by_name));
        }

        for (path, cfg) in self.discover_all_boards()? {
            if cfg.board.id.eq_ignore_ascii_case(spec) || cfg.board.name.eq_ignore_ascii_case(spec)
            {
                return Ok((cfg, path));
            }
        }
        Err(anyhow!(
            "board '{}' not found in '{}' (pass a board id or path to a .toml file)",
            spec,
            boards_dir.display()
        ))
    }

    /// Resolve a board by `.toml` file path or board ID in the resolved boards directory.
    pub fn resolve_board(&self, spec: &str) -> Result<BoardConfig> {
        let (cfg, _path) = self.resolve_board_with_path(spec)?;
        Ok(cfg)
    }

    /// Inspect a board and return full JSON metadata PLUS raw `toml` content and resolved `path`.
    pub fn inspect_board_with_toml(&self, board_spec: &str) -> Result<Value> {
        let (cfg, path) = self.resolve_board_with_path(board_spec)?;
        let toml = std::fs::read_to_string(&path).ok();
        let cpus = CpuBackendRegistry::with_builtins();
        let machine = Machine::build_offline(cfg.clone(), &cpus)?;
        let snap = machine.handle().snapshot();

        Ok(json!({
            "board": cfg.board,
            "soc": cfg.soc,
            "ui": cfg.ui,
            "buses": cfg.buses,
            "storage": cfg.storage,
            "network": cfg.network,
            "display": snap.display,
            "peripherals": snap.peripherals,
            "toml": toml,
            "path": path.display().to_string(),
        }))
    }

    fn resolve_artifact_or_path(
        &self,
        upload_id: Option<&str>,
        explicit_path: Option<&str>,
        field_name: &str,
    ) -> Result<(Option<PathBuf>, Option<String>)> {
        if let Some(id) = upload_id.map(str::trim).filter(|s| !s.is_empty()) {
            if !self.config.allow_uploads {
                bail!(
                    "artifact uploads are disabled in stdio MCP mode; pass local file paths ('firmware', 'elf', 'efuse', 'sd_image') directly"
                );
            }
            let rec = self
                .artifacts
                .get(id)
                .ok_or_else(|| anyhow!("{field_name} '{id}' not found in artifact store"))?;
            return Ok((Some(rec.path), Some(rec.id)));
        }
        let path = explicit_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Ok((path, None))
    }

    /// Launch a full emulated machine session, optionally starting a live Web UI.
    pub async fn start_session(&self, req: StartMachineRequest) -> Result<SessionSummary> {
        let board_cfg = match (&req.board, &req.board_toml) {
            (_, Some(toml_str)) if !toml_str.trim().is_empty() => parse_board_toml(toml_str)?,
            (Some(spec), _) if !spec.trim().is_empty() => self.resolve_board(spec)?,
            _ => bail!("start_machine requires either 'board' or 'board_toml'"),
        };

        let (firmware_path, _fw_id) = self.resolve_artifact_or_path(
            req.firmware_upload_id.as_deref(),
            req.firmware.as_deref(),
            "firmware_upload_id",
        )?;
        let (elf_path, _elf_id) = self.resolve_artifact_or_path(
            req.elf_upload_id.as_deref(),
            req.elf.as_deref(),
            "elf_upload_id",
        )?;
        let (efuse_path, _efuse_id) = self.resolve_artifact_or_path(
            req.efuse_upload_id.as_deref(),
            req.efuse.as_deref(),
            "efuse_upload_id",
        )?;
        let (sd_path, sd_upload_id) = self.resolve_artifact_or_path(
            req.sd_upload_id.as_deref(),
            req.sd_image.as_deref(),
            "sd_upload_id",
        )?;

        // Reserve session ID atomically before launching so concurrent calls cannot collide.
        let session_id = {
            let mut guard = self.state.lock().unwrap();
            let id = if let Some(ref requested) = req.session_id {
                let id = requested.trim().to_string();
                if id.is_empty() {
                    bail!("session_id must not be empty");
                }
                if id.eq_ignore_ascii_case("active") {
                    bail!("session_id 'active' is reserved");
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
            firmware: firmware_path.clone(),
            elf: elf_path.clone(),
            efuse: efuse_path,
            sd_image: sd_path.clone(),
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

        let resolved_elf = elf_path
            .map(|p| p.display().to_string())
            .or_else(|| handle.elf_path().map(|p| p.display().to_string()));
        let resolved_firmware = firmware_path.map(|p| p.display().to_string());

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
            firmware: resolved_firmware,
            elf: resolved_elf,
            sd_image: Arc::new(StdMutex::new(sd_path)),
            sd_upload_id: Arc::new(StdMutex::new(sd_upload_id)),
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
                if id.eq_ignore_ascii_case("active") {
                    bail!("session_id 'active' is reserved");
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
            sd_image: Arc::new(StdMutex::new(None)),
            sd_upload_id: Arc::new(StdMutex::new(None)),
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

    /// Resolve a session by explicit ID, treating `None`, `Some("")`, and `Some("active")` as the active session.
    pub fn resolve_session_id(&self, id: Option<&str>) -> Result<SessionContext> {
        let guard = self.state.lock().unwrap();
        let target_id = match id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("active"))
        {
            Some(explicit) => explicit.to_string(),
            None => guard
                .active_session
                .clone()
                .ok_or_else(|| anyhow!("no active emulator session (call start_machine first)"))?,
        };
        let entry = guard
            .sessions
            .get(&target_id)
            .ok_or_else(|| anyhow!("session '{target_id}' not found"))?;
        Ok(entry.context())
    }

    /// Resolve a session by explicit `session_id` or fall back to the active session.
    pub async fn get_session(&self, session_id: Option<&str>) -> Result<SessionContext> {
        self.resolve_session_id(session_id)
    }

    /// Update the SD image path and optional upload ID attached to a session.
    pub fn attach_sd_image(
        &self,
        session_id: Option<&str>,
        path: PathBuf,
        upload_id: Option<String>,
    ) -> Result<()> {
        let ctx = self.resolve_session_id(session_id)?;
        *ctx.sd_image.lock().unwrap() = Some(path);
        *ctx.sd_upload_id.lock().unwrap() = upload_id;
        Ok(())
    }

    /// Attach an existing or newly created FAT32 SD image to a session, and remount it on live `esp-emu` if applicable.
    pub async fn attach_or_remount_sd(
        &self,
        session_id: Option<&str>,
        upload_id: Option<&str>,
        create_size_mb: Option<u32>,
        force_remount: bool,
    ) -> Result<(PathBuf, Option<String>)> {
        let ctx = self.resolve_session_id(session_id)?;

        let normalized_upload = upload_id.map(str::trim).filter(|s| !s.is_empty());
        let (path, resolved_upload_id, newly_attached) = if let Some(uid) = normalized_upload {
            let rec = self
                .artifacts
                .get(uid)
                .ok_or_else(|| anyhow!("SD artifact '{uid}' not found"))?;
            let changed = ctx.sd_image().as_deref() != Some(rec.path.as_path());
            (rec.path, Some(rec.id), changed)
        } else if let Some(existing) = ctx.sd_image()
            && create_size_mb.is_none()
        {
            (existing, ctx.sd_upload_id(), false)
        } else {
            let artifacts = Arc::clone(&self.artifacts);
            let img_name = format!("{}-sd.img", ctx.session_id);
            let size_mb = create_size_mb.unwrap_or(64);
            let rec = tokio::task::spawn_blocking(move || {
                artifacts.create_sd_image(Some(&img_name), size_mb)
            })
            .await
            .context("SD image creation task panicked")??;
            (rec.path, Some(rec.id), true)
        };

        *ctx.sd_image.lock().unwrap() = Some(path.clone());
        *ctx.sd_upload_id.lock().unwrap() = resolved_upload_id.clone();

        if force_remount || newly_attached {
            self.remount_sd_on_ctx(&ctx, &path).await;
        }

        Ok((path, resolved_upload_id))
    }

    /// If the session is live with `--control-tcp`, has an attached SD image, and the board declares `[[storage]]`,
    /// eject and re-insert the SD image so the emulated guest sees updated host-written FAT32 contents.
    pub async fn remount_sd_if_live(&self, session_id: Option<&str>) -> Result<()> {
        let ctx = self.resolve_session_id(session_id)?;
        if let Some(path) = ctx.sd_image() {
            self.remount_sd_on_ctx(&ctx, &path).await;
        }
        Ok(())
    }

    async fn remount_sd_on_ctx(&self, ctx: &SessionContext, path: &Path) {
        if ctx.is_offline() || ctx.control_tcp().is_none() || !ctx.handle.is_running() {
            return;
        }
        let cfg = ctx.handle.board_config();
        let Some(storage) = cfg.storage.first() else {
            warn!(
                session_id = %ctx.session_id,
                board_id = %cfg.board.id,
                "board has no [[storage]] entry; keeping SD image attached locally without live sd insert"
            );
            return;
        };

        let spec = match storage {
            StorageConfig::SdSpi { cs, cd, .. } => {
                let cd_suffix = cd
                    .as_ref()
                    .and_then(|p| p.as_mcu())
                    .map(|pin| format!(",cd={pin}"))
                    .unwrap_or_default();
                format!("{},cs={}{}", path.display(), cs, cd_suffix)
            }
            StorageConfig::Sdmmc { slot, cd, .. } => {
                let cd_suffix = cd
                    .as_ref()
                    .and_then(|p| p.as_mcu())
                    .map(|pin| format!(",cd={pin}"))
                    .unwrap_or_default();
                format!("{},slot={}{}", path.display(), slot, cd_suffix)
            }
        };

        // Best-effort eject (ignore error if no card was previously inserted).
        let _ = ctx.handle.control_command("sd eject").await;
        if let Err(e) = ctx
            .handle
            .control_command(&format!("sd insert {spec}"))
            .await
        {
            warn!(
                session_id = %ctx.session_id,
                spec = %spec,
                "live sd insert failed: {e}"
            );
        }
    }

    /// Stop a single session (explicit or active), abort its UI / runner tasks cleanly,
    /// and delete its attached virtual SD artifact (if any).
    pub async fn stop_session(&self, session_id: Option<&str>) -> Result<String> {
        self.stop_session_inner(session_id, true).await
    }

    /// Stop a single session cleanly while keeping uploaded artifacts (including SD images)
    /// intact until the connection closes.
    pub async fn stop_session_preserve_uploads(&self, session_id: Option<&str>) -> Result<String> {
        self.stop_session_inner(session_id, false).await
    }

    async fn stop_session_inner(
        &self,
        session_id: Option<&str>,
        delete_sd_artifact: bool,
    ) -> Result<String> {
        let entry = {
            let mut guard = self.state.lock().unwrap();
            let target_id = match session_id
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("active"))
            {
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
        let sd_upload_id = entry.sd_upload_id.lock().unwrap().clone();
        shutdown_entry(entry).await;
        if delete_sd_artifact && let Some(uid) = sd_upload_id {
            let _ = self.artifacts.delete(&uid);
        }
        Ok(id)
    }

    /// Stop all managed sessions cleanly and delete this session manager's ephemeral workspace directory.
    pub async fn stop_all(&self) {
        let entries: Vec<SessionEntry> = {
            let mut guard = self.state.lock().unwrap();
            guard.active_session = None;
            guard.sessions.drain().map(|(_, v)| v).collect()
        };
        for entry in entries {
            shutdown_entry(entry).await;
        }
        self.artifacts.cleanup_all();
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
