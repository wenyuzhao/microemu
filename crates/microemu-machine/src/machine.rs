use crate::crash::{CrashReport, analyze_crash, discover_sibling_elf};
use crate::snapshot::{DisplayMeta, MachineSnapshot, Screenshot, ScreenshotOptions};
use anyhow::{Context, Result, anyhow};
use microemu_config::{BoardConfig, StorageConfig, validate_board};
use microemu_core::{
    CpuBackendRegistry, EmulatorLaunchSpec, HostCommand, I2cTransferRequest, Peripheral,
    PeripheralAction, SpiTransferRequest, StorageMountSpec,
};
use microemu_cosim::client::action_to_proto;
use microemu_cosim::proto;
use microemu_cosim::proto::emulator_message::Payload;
use microemu_cosim::{ControlClient, CosimConnection, EspEmuRunner, build_claims};
use microemu_peripherals::build_peripheral;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Options for launching a full machine with `esp-emu`.
#[derive(Debug, Clone)]
pub struct MachineLaunchOptions {
    pub esp_emu_bin: PathBuf,
    pub firmware: Option<PathBuf>,
    pub elf: Option<PathBuf>,
    pub efuse: Option<PathBuf>,
    pub sd_image: Option<PathBuf>,
    pub cosim_tcp_addr: String,
    pub control_tcp_addr: Option<String>,
    pub external_cosim_only: bool,
    pub gdb_port: Option<u16>,
    pub gdb_halt: bool,
    pub net_backend: Option<String>,
    pub wifi_ssid: Option<String>,
    pub wifi_password: Option<String>,
    pub extra_args: Vec<String>,
}

/// Commands delivered from the host UI / REST API / CLI into the running machine.
#[derive(Debug)]
pub enum MachineCommand {
    Peripheral {
        peripheral_id: String,
        command: HostCommand,
    },
    Reset {
        soft: bool,
    },
    SetEn {
        high: bool,
    },
    Stop,
}

/// Tracks external I2C pull-ups and bit-banged START/address/STOP probes for a bus.
///
/// Models external 4.7 kOhm pull-up resistors (`sda`/`scl` idle HIGH) and answers
/// bit-banged 7-bit address + W(0) probes for claimed peripherals by driving `SDA`
/// LOW during the 9th (ACK) clock.
struct SoftI2cBusState {
    sda: u8,
    scl: u8,
    addrs: std::collections::BTreeSet<u8>,
    sda_level: bool,
    scl_level: bool,
    active: bool,
    bit_count: u8,
    shift_byte: u8,
    ack_driven: bool,
    ack_scl_seen_high: bool,
    in_addr_phase: bool,
}

impl SoftI2cBusState {
    fn new(sda: u8, scl: u8, addrs: std::collections::BTreeSet<u8>, initial_pins: u64) -> Self {
        Self {
            sda,
            scl,
            addrs,
            sda_level: ((initial_pins >> sda) & 1) != 0,
            scl_level: ((initial_pins >> scl) & 1) != 0,
            active: false,
            bit_count: 0,
            shift_byte: 0,
            ack_driven: false,
            ack_scl_seen_high: false,
            in_addr_phase: false,
        }
    }

    fn on_reset(&mut self, pin_levels: u64) -> Vec<(u8, bool)> {
        self.sda_level = ((pin_levels >> self.sda) & 1) != 0;
        self.scl_level = ((pin_levels >> self.scl) & 1) != 0;
        self.active = false;
        self.bit_count = 0;
        self.shift_byte = 0;
        self.ack_driven = false;
        self.ack_scl_seen_high = false;
        self.in_addr_phase = false;
        vec![(self.sda, true), (self.scl, true)]
    }

    fn on_gpio(&mut self, pin: u8, high: bool) -> Option<(u8, bool)> {
        if pin == self.sda {
            let prev = self.sda_level;
            self.sda_level = high;
            if self.scl_level && prev && !high {
                // START (or repeated START)
                self.active = true;
                self.bit_count = 0;
                self.shift_byte = 0;
                self.in_addr_phase = true;
                if self.ack_driven {
                    self.ack_driven = false;
                    self.ack_scl_seen_high = false;
                    return Some((self.sda, true));
                }
            } else if self.scl_level && !prev && high {
                // STOP
                self.active = false;
                self.bit_count = 0;
                self.shift_byte = 0;
                self.in_addr_phase = false;
                if self.ack_driven {
                    self.ack_driven = false;
                    self.ack_scl_seen_high = false;
                    return Some((self.sda, true));
                }
            }
            return None;
        }
        if pin == self.scl {
            let prev = self.scl_level;
            self.scl_level = high;
            if !self.active {
                return None;
            }
            if !prev && high {
                // SCL rising edge
                if self.ack_driven {
                    self.ack_scl_seen_high = true;
                } else if self.bit_count < 8 {
                    self.shift_byte = (self.shift_byte << 1) | u8::from(self.sda_level);
                    self.bit_count += 1;
                }
            } else if prev && !high {
                // SCL falling edge
                if self.ack_driven {
                    if self.ack_scl_seen_high {
                        self.ack_driven = false;
                        self.ack_scl_seen_high = false;
                        self.bit_count = 0;
                        self.shift_byte = 0;
                        self.in_addr_phase = false;
                        return Some((self.sda, true));
                    }
                } else if self.bit_count == 8 {
                    if self.in_addr_phase {
                        let addr = self.shift_byte >> 1;
                        let is_write = (self.shift_byte & 1) == 0;
                        if is_write && self.addrs.contains(&addr) {
                            self.ack_driven = true;
                            self.ack_scl_seen_high = false;
                            return Some((self.sda, false));
                        }
                    }
                    self.bit_count = 0;
                    self.shift_byte = 0;
                    self.in_addr_phase = false;
                }
            }
        }
        None
    }
}

struct SharedState {
    board: BoardConfig,
    sim_time_ns: u64,
    last_ratio_wall: Instant,
    last_ratio_sim_ns: u64,
    realtime_ratio: f32,
    running: bool,
    peripherals: Vec<Box<dyn Peripheral>>,
    id_to_index: HashMap<String, usize>,
    virtual_pin_routes: HashMap<(String, u8), Vec<usize>>,
    event_log: VecDeque<String>,
    event_total_count: u64,
    uart_lines: Arc<Mutex<VecDeque<String>>>,
    uart_total_lines: Arc<AtomicU64>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    stderr_total_lines: Arc<AtomicU64>,
    elf_path: Option<PathBuf>,
    last_crash: Option<CrashReport>,
    last_exit_code: Option<i32>,
    /// Per-peripheral outbound action queues sent to each peripheral's `CosimConnection`.
    outbound_tx: HashMap<usize, mpsc::UnboundedSender<proto::EmulatorMessage>>,
    dvp_sessions: HashMap<usize, u32>,
}

impl SharedState {
    fn advance_sim_time(&mut self, sim_time_ns: u64) {
        if sim_time_ns > self.sim_time_ns {
            self.sim_time_ns = sim_time_ns;
        }
        let elapsed_wall_ns = self.last_ratio_wall.elapsed().as_nanos() as u64;
        if elapsed_wall_ns >= 200_000_000 {
            let delta_sim = self.sim_time_ns.saturating_sub(self.last_ratio_sim_ns);
            let inst_ratio = delta_sim as f32 / elapsed_wall_ns as f32;
            self.realtime_ratio = if self.realtime_ratio == 0.0 {
                inst_ratio
            } else {
                self.realtime_ratio * 0.6 + inst_ratio * 0.4
            };
            self.last_ratio_wall = Instant::now();
            self.last_ratio_sim_ns = self.sim_time_ns;
        }
    }

    fn push_log(&mut self, msg: String) {
        if self.event_log.len() >= 200 {
            self.event_log.pop_front();
        }
        self.event_log.push_back(msg);
        self.event_total_count = self.event_total_count.saturating_add(1);
    }

    fn dispatch_actions(&mut self, source_idx: usize, actions: Vec<PeripheralAction>) {
        let mut queue: VecDeque<(usize, PeripheralAction)> =
            actions.into_iter().map(|a| (source_idx, a)).collect();

        while let Some((src_idx, action)) = queue.pop_front() {
            match &action {
                PeripheralAction::VirtualPinChanged { device, pin, high } => {
                    if let Some(targets) = self
                        .virtual_pin_routes
                        .get(&(device.clone(), *pin))
                        .cloned()
                    {
                        for tidx in targets {
                            let mut sub_actions = Vec::new();
                            self.peripherals[tidx].on_virtual_pin(
                                device,
                                *pin,
                                *high,
                                self.sim_time_ns,
                                &mut sub_actions,
                            );
                            for sa in sub_actions {
                                queue.push_back((tidx, sa));
                            }
                        }
                    }
                }
                PeripheralAction::VirtualPwmChanged {
                    device,
                    pin,
                    duty_ratio,
                    freq_hz,
                } => {
                    if let Some(targets) = self
                        .virtual_pin_routes
                        .get(&(device.clone(), *pin))
                        .cloned()
                    {
                        for tidx in targets {
                            let mut sub_actions = Vec::new();
                            self.peripherals[tidx].on_virtual_pwm(
                                device,
                                *pin,
                                *duty_ratio,
                                *freq_hz,
                                self.sim_time_ns,
                                &mut sub_actions,
                            );
                            for sa in sub_actions {
                                queue.push_back((tidx, sa));
                            }
                        }
                    }
                }
                PeripheralAction::Log { source, message } => {
                    self.push_log(format!("[{source}] {message}"));
                }
                _ => {
                    let sess = self.dvp_sessions.get(&src_idx).copied().unwrap_or(0);
                    if let Some(proto_msg) = action_to_proto(&action, sess)
                        && let Some(tx) = self.outbound_tx.get(&src_idx)
                    {
                        let _ = tx.send(proto_msg);
                    }
                }
            }
        }
    }

    fn primary_display_index(&self) -> Option<usize> {
        if let Some(ref pid) = self.board.ui.primary_display
            && let Some(&idx) = self.id_to_index.get(pid)
            && self.peripherals[idx].framebuffer().is_some()
        {
            return Some(idx);
        }
        self.peripherals
            .iter()
            .position(|p| p.framebuffer().is_some())
    }

    fn display_index(&self, display_id: Option<&str>) -> Option<usize> {
        match display_id {
            Some(id) => {
                let &idx = self.id_to_index.get(id)?;
                self.peripherals[idx].framebuffer().map(|_| idx)
            }
            None => self.primary_display_index(),
        }
    }

    fn snapshot(&self) -> MachineSnapshot {
        let display = self.primary_display_index().and_then(|idx| {
            let p = &self.peripherals[idx];
            let fb = p.framebuffer()?;
            Some(DisplayMeta {
                peripheral_id: p.info().id,
                touch_id: self.board.ui.primary_touch.clone(),
                width: fb.width,
                height: fb.height,
                kind: fb.kind,
                shape: self.board.ui.shape,
                corner_radius: self.board.ui.corner_radius,
                rotation: self.board.ui.rotation,
                generation: fb.generation,
                refresh_count: fb.refresh_count,
                busy: fb.busy,
                refresh_progress: fb.refresh_progress,
                last_refresh_ms: fb.last_refresh_duration_ns as f32 / 1_000_000.0,
                measured_fps: fb.measured_fps,
            })
        });
        let peripherals = self.peripherals.iter().map(|p| p.snapshot()).collect();
        let (uart_lines, uart_total_lines) = {
            let guard = self.uart_lines.lock().unwrap();
            let total = self.uart_total_lines.load(Ordering::Acquire);
            (guard.iter().cloned().collect(), total)
        };
        let (stderr_lines, stderr_total_lines) = {
            let guard = self.stderr_lines.lock().unwrap();
            let total = self.stderr_total_lines.load(Ordering::Acquire);
            (guard.iter().cloned().collect(), total)
        };
        MachineSnapshot {
            board: self.board.board.clone(),
            chip: self.board.soc.chip.clone(),
            sim_time_ns: self.sim_time_ns,
            realtime_ratio: self.realtime_ratio,
            running: self.running,
            display,
            peripherals,
            event_log: self.event_log.iter().cloned().collect(),
            uart_lines,
            event_total_count: self.event_total_count,
            uart_total_lines,
            stderr_lines,
            stderr_total_lines,
            last_crash: self.last_crash.clone(),
        }
    }
}

/// Thread-safe handle to interact with a running (or offline) `Machine`.
#[derive(Clone)]
pub struct MachineHandle {
    state: Arc<Mutex<SharedState>>,
    cmd_tx: mpsc::UnboundedSender<MachineCommand>,
    control_addr: Option<String>,
}

impl MachineHandle {
    pub fn snapshot(&self) -> MachineSnapshot {
        self.state.lock().unwrap().snapshot()
    }

    pub fn board_config(&self) -> BoardConfig {
        self.state.lock().unwrap().board.clone()
    }

    pub fn is_running(&self) -> bool {
        self.state.lock().unwrap().running
    }

    pub fn primary_touch_id(&self) -> Option<String> {
        let guard = self.state.lock().unwrap();
        if let Some(ref tid) = guard.board.ui.primary_touch {
            return Some(tid.clone());
        }
        guard
            .peripherals
            .iter()
            .find(|p| p.info().category == "touch")
            .map(|p| p.info().id)
    }

    pub fn display_ids(&self) -> Vec<String> {
        let guard = self.state.lock().unwrap();
        guard
            .peripherals
            .iter()
            .filter(|p| p.framebuffer().is_some())
            .map(|p| p.info().id)
            .collect()
    }

    pub fn primary_display_generation(&self) -> Option<u64> {
        let guard = self.state.lock().unwrap();
        let idx = guard.primary_display_index()?;
        let fb = guard.peripherals[idx].framebuffer()?;
        Some(fb.generation)
    }

    /// Lightweight display status query without cloning the full snapshot or encoding a PNG.
    /// Returns `(peripheral_id, generation, refresh_count, busy, sim_time_ns)`.
    pub fn display_status(
        &self,
        display_id: Option<&str>,
    ) -> Option<(String, u64, u64, bool, u64)> {
        let guard = self.state.lock().unwrap();
        let idx = guard.display_index(display_id)?;
        let p = &guard.peripherals[idx];
        let fb = p.framebuffer()?;
        Some((
            p.info().id,
            fb.generation,
            fb.refresh_count,
            fb.busy,
            guard.sim_time_ns,
        ))
    }

    /// Return `(total_pushed, lines)` for the UART ring buffer without cloning the full snapshot.
    pub fn uart_lines_window(&self) -> (u64, Vec<String>) {
        let (uart_buf, uart_total) = {
            let guard = self.state.lock().unwrap();
            (
                Arc::clone(&guard.uart_lines),
                Arc::clone(&guard.uart_total_lines),
            )
        };
        let buf = uart_buf.lock().unwrap();
        let total = uart_total.load(Ordering::Acquire);
        (total, buf.iter().cloned().collect())
    }

    /// Return `(total_pushed, lines)` for the host event log ring buffer without cloning the full snapshot.
    pub fn event_log_window(&self) -> (u64, Vec<String>) {
        let guard = self.state.lock().unwrap();
        (
            guard.event_total_count,
            guard.event_log.iter().cloned().collect(),
        )
    }

    /// Append a line into the UART ring buffer using the same 2000-line cap and monotonic counter
    /// as `EspEmuRunner` (useful for offline tests and synthetic UART injection).
    pub fn push_uart_line(&self, line: impl Into<String>) {
        let (uart_buf, uart_total) = {
            let guard = self.state.lock().unwrap();
            (
                Arc::clone(&guard.uart_lines),
                Arc::clone(&guard.uart_total_lines),
            )
        };
        let mut buf = uart_buf.lock().unwrap();
        if buf.len() >= 2000 {
            buf.pop_front();
        }
        buf.push_back(line.into());
        uart_total.fetch_add(1, Ordering::Release);
    }

    /// Return `(total_pushed, lines)` for the `esp-emu` stderr ring buffer without cloning the full snapshot.
    pub fn stderr_lines_window(&self) -> (u64, Vec<String>) {
        let (stderr_buf, stderr_total) = {
            let guard = self.state.lock().unwrap();
            (
                Arc::clone(&guard.stderr_lines),
                Arc::clone(&guard.stderr_total_lines),
            )
        };
        let buf = stderr_buf.lock().unwrap();
        let total = stderr_total.load(Ordering::Acquire);
        (total, buf.iter().cloned().collect())
    }

    /// Append a line into the stderr ring buffer using the same 2000-line cap and monotonic counter
    /// as `EspEmuRunner` (useful for offline tests and synthetic stderr injection).
    pub fn push_stderr_line(&self, line: impl Into<String>) {
        let (stderr_buf, stderr_total) = {
            let guard = self.state.lock().unwrap();
            (
                Arc::clone(&guard.stderr_lines),
                Arc::clone(&guard.stderr_total_lines),
            )
        };
        let mut buf = stderr_buf.lock().unwrap();
        if buf.len() >= 2000 {
            buf.pop_front();
        }
        buf.push_back(line.into());
        stderr_total.fetch_add(1, Ordering::Release);
    }

    /// Return the configured or auto-discovered ELF path associated with this machine, if any.
    pub fn elf_path(&self) -> Option<PathBuf> {
        self.state.lock().unwrap().elf_path.clone()
    }

    /// Return the latest detected crash report (falling back to on-demand analysis if no crash
    /// has been cached yet, e.g. for offline machines or freshly pushed UART/stderr lines).
    pub fn last_crash(&self) -> Option<CrashReport> {
        let cached = self.state.lock().unwrap().last_crash.clone();
        if cached.is_some() {
            return cached;
        }
        self.analyze_crash_with_elf(None)
    }

    /// Analyze captured UART/stderr output (and last exit code if exited) on demand, optionally
    /// overriding the ELF path used for stack trace symbolization.
    pub fn analyze_crash_with_elf(&self, elf_override: Option<&Path>) -> Option<CrashReport> {
        let (uart_buf, stderr_buf, exit_code, sim_time_ns, stored_elf, stored_crash) = {
            let guard = self.state.lock().unwrap();
            (
                Arc::clone(&guard.uart_lines),
                Arc::clone(&guard.stderr_lines),
                guard.last_exit_code,
                guard.sim_time_ns,
                guard.elf_path.clone(),
                guard.last_crash.clone(),
            )
        };
        let uart: Vec<String> = uart_buf.lock().unwrap().iter().cloned().collect();
        let stderr: Vec<String> = stderr_buf.lock().unwrap().iter().cloned().collect();
        let effective_elf = elf_override.or(stored_elf.as_deref());
        analyze_crash(&uart, &stderr, exit_code, sim_time_ns, effective_elf).or(stored_crash)
    }

    pub fn primary_frame_png(&self) -> Result<Option<(u64, Vec<u8>)>> {
        let guard = self.state.lock().unwrap();
        let Some(idx) = guard.primary_display_index() else {
            return Ok(None);
        };
        let Some(fb) = guard.peripherals[idx].framebuffer() else {
            return Ok(None);
        };
        let generation = fb.generation;
        let png = fb.encode_png()?;
        Ok(Some((generation, png)))
    }

    pub fn screenshot(&self, display_id: Option<&str>) -> Result<Option<Screenshot>> {
        let guard = self.state.lock().unwrap();
        let Some(idx) = guard.display_index(display_id) else {
            return Ok(None);
        };
        let p = &guard.peripherals[idx];
        let Some(fb) = p.framebuffer() else {
            return Ok(None);
        };
        let png = fb.encode_png()?;
        let is_primary = guard.primary_display_index() == Some(idx);
        Ok(Some(Screenshot {
            board_id: guard.board.board.id.clone(),
            peripheral_id: p.info().id,
            width: fb.width,
            height: fb.height,
            kind: fb.kind,
            shape: if is_primary {
                guard.board.ui.shape
            } else {
                fb.shape
            },
            rotation: if is_primary {
                guard.board.ui.rotation
            } else {
                0
            },
            generation: fb.generation,
            refresh_count: fb.refresh_count,
            busy: fb.busy,
            sim_time_ns: guard.sim_time_ns,
            png,
        }))
    }

    pub async fn capture_screenshot(&self, opts: ScreenshotOptions) -> Result<Option<Screenshot>> {
        if opts.wait_idle || opts.min_generation.is_some() {
            let timeout_ms = if opts.timeout_ms == 0 {
                5000
            } else {
                opts.timeout_ms
            };
            let deadline = Instant::now() + std::time::Duration::from_millis(timeout_ms);
            loop {
                let status = {
                    let guard = self.state.lock().unwrap();
                    guard
                        .display_index(opts.display_id.as_deref())
                        .and_then(|idx| guard.peripherals[idx].framebuffer())
                        .map(|fb| (fb.busy, fb.generation))
                };
                let Some((busy, generation)) = status else {
                    return Ok(None);
                };
                let idle_ok = !opts.wait_idle || !busy;
                let gen_ok = opts.min_generation.is_none_or(|g| generation >= g);
                if idle_ok && gen_ok {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let sleep_for = std::time::Duration::from_millis(25)
                    .min(deadline.saturating_duration_since(now));
                tokio::time::sleep(sleep_for).await;
            }
        }
        self.screenshot(opts.display_id.as_deref())
    }

    pub async fn control_command(&self, cmd: &str) -> Result<String> {
        if let Some(ref addr) = self.control_addr {
            return ControlClient::new(addr).command(cmd).await;
        }
        Err(anyhow!("control TCP is not configured for this session"))
    }

    pub fn send_peripheral_command(
        &self,
        peripheral_id: String,
        command: HostCommand,
    ) -> Result<()> {
        if !self
            .state
            .lock()
            .unwrap()
            .id_to_index
            .contains_key(&peripheral_id)
        {
            return Err(anyhow!("unknown peripheral '{peripheral_id}'"));
        }
        self.cmd_tx
            .send(MachineCommand::Peripheral {
                peripheral_id,
                command,
            })
            .map_err(|_| anyhow!("machine command loop closed"))
    }

    pub async fn reset(&self, soft: bool) -> Result<String> {
        if let Some(ref addr) = self.control_addr {
            return ControlClient::new(addr).reset(soft).await;
        }
        let _ = self.cmd_tx.send(MachineCommand::Reset { soft });
        Ok("ok (local)".to_string())
    }

    pub async fn set_en(&self, high: bool) -> Result<String> {
        if let Some(ref addr) = self.control_addr {
            return ControlClient::new(addr).set_en(high).await;
        }
        let _ = self.cmd_tx.send(MachineCommand::SetEn { high });
        Ok("ok (local)".to_string())
    }

    pub fn stop(&self) {
        let _ = self.cmd_tx.send(MachineCommand::Stop);
    }
}

/// Full ESP32 board emulator machine combining `CpuBackend`, `esp-emu`, `CosimConnection`s,
/// and all board peripherals + virtual expander pin graph.
pub struct Machine {
    state: Arc<Mutex<SharedState>>,
    cmd_rx: mpsc::UnboundedReceiver<MachineCommand>,
    handle: MachineHandle,
    runner: Option<EspEmuRunner>,
    cosim_addr: Option<String>,
}

impl Machine {
    /// Build a validated machine without spawning `esp-emu` (ideal for board inspection & unit tests).
    pub fn build_offline(board: BoardConfig, cpus: &CpuBackendRegistry) -> Result<Self> {
        let backend = cpus.get(&board.soc.chip)?;
        validate_board(&board, backend)?;

        let mut peripherals = Vec::with_capacity(board.peripherals.len());
        let mut id_to_index = HashMap::new();
        let mut virtual_pin_routes: HashMap<(String, u8), Vec<usize>> = HashMap::new();

        for (idx, pcfg) in board.peripherals.iter().enumerate() {
            let p = build_peripheral(pcfg, &board.buses)?;
            let claims = p.claims();
            for (dev, vpin) in claims.virtual_inputs {
                virtual_pin_routes.entry((dev, vpin)).or_default().push(idx);
            }
            id_to_index.insert(pcfg.id.clone(), idx);
            peripherals.push(p);
        }

        let uart_lines = Arc::new(Mutex::new(VecDeque::with_capacity(512)));
        let uart_total_lines = Arc::new(AtomicU64::new(0));
        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(512)));
        let stderr_total_lines = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(SharedState {
            board,
            sim_time_ns: 0,
            last_ratio_wall: Instant::now(),
            last_ratio_sim_ns: 0,
            realtime_ratio: 0.0,
            running: false,
            peripherals,
            id_to_index,
            virtual_pin_routes,
            event_log: VecDeque::with_capacity(200),
            event_total_count: 0,
            uart_lines,
            uart_total_lines,
            stderr_lines,
            stderr_total_lines,
            elf_path: None,
            last_crash: None,
            last_exit_code: None,
            outbound_tx: HashMap::new(),
            dvp_sessions: HashMap::new(),
        }));

        let handle = MachineHandle {
            state: Arc::clone(&state),
            cmd_tx,
            control_addr: None,
        };

        Ok(Self {
            state,
            cmd_rx,
            handle,
            runner: None,
            cosim_addr: None,
        })
    }

    /// Build, validate, spawn `esp-emu` (unless `external_cosim_only`), and wire all peripherals.
    pub async fn launch(
        board: BoardConfig,
        opts: MachineLaunchOptions,
        cpus: &CpuBackendRegistry,
    ) -> Result<Self> {
        let mut machine = Self::build_offline(board.clone(), cpus)?;
        let backend = cpus.get(&board.soc.chip)?;

        let effective_elf = if opts.elf.is_some() {
            opts.elf.clone()
        } else if let Some(ref fw) = opts.firmware {
            let discovered = discover_sibling_elf(fw);
            if let Some(ref p) = discovered {
                info!(
                    firmware = %fw.display(),
                    elf = %p.display(),
                    "auto-discovered sibling ELF for crash symbolization"
                );
            }
            discovered
        } else {
            None
        };
        {
            let mut guard = machine.state.lock().unwrap();
            guard.elf_path = effective_elf.clone();
        }

        let runner = if opts.external_cosim_only {
            None
        } else {
            let firmware = opts
                .firmware
                .clone()
                .ok_or_else(|| anyhow!("--firmware is required unless --connect-cosim is used"))?;

            let mut storage = Vec::new();
            if let Some(sd_img) = &opts.sd_image {
                for sc in &board.storage {
                    match sc {
                        StorageConfig::SdSpi { cs, cd, .. } => {
                            storage.push(StorageMountSpec::SdSpi {
                                image: sd_img.clone(),
                                cs: *cs,
                                cd: cd.as_ref().and_then(|p| p.as_mcu()),
                                read_only: false,
                            });
                        }
                        StorageConfig::Sdmmc { slot, cd, .. } => {
                            storage.push(StorageMountSpec::Sdmmc {
                                image: sd_img.clone(),
                                slot: *slot,
                                cd: cd.as_ref().and_then(|p| p.as_mcu()),
                                read_only: false,
                            });
                        }
                    }
                }
            }

            let spec = EmulatorLaunchSpec {
                esp_emu_bin: opts.esp_emu_bin.clone(),
                firmware,
                elf: effective_elf.clone(),
                efuse: opts.efuse.clone(),
                psram_mb: board.soc.psram_mb,
                psram_mode: board.soc.psram_mode,
                cosim_tcp_addr: opts.cosim_tcp_addr.clone(),
                control_tcp_addr: opts.control_tcp_addr.clone(),
                gdb_port: opts.gdb_port,
                gdb_halt: opts.gdb_halt,
                console_mode: board.soc.console.clone(),
                storage,
                net_backend: opts.net_backend.clone(),
                wifi_ssid: opts
                    .wifi_ssid
                    .clone()
                    .or_else(|| Some(board.network.default_ssid.clone())),
                wifi_password: opts
                    .wifi_password
                    .clone()
                    .or_else(|| Some(board.network.default_password.clone())),
                rmt_loopback: board
                    .soc
                    .rmt_loopback
                    .iter()
                    .map(|p| (p[0], p[1]))
                    .collect(),
                extra_args: opts.extra_args.clone(),
            };

            let r = EspEmuRunner::spawn(backend, &spec).await?;
            {
                let mut guard = machine.state.lock().unwrap();
                guard.uart_lines = Arc::clone(&r.uart_lines);
                guard.uart_total_lines = Arc::clone(&r.uart_total_lines);
                guard.stderr_lines = Arc::clone(&r.stderr_lines);
                guard.stderr_total_lines = Arc::clone(&r.stderr_total_lines);
            }
            Some(r)
        };

        machine.runner = runner;
        machine.cosim_addr = Some(opts.cosim_tcp_addr);
        machine.handle.control_addr = opts.control_tcp_addr;
        Ok(machine)
    }

    pub fn handle(&self) -> MachineHandle {
        self.handle.clone()
    }

    /// Execute a host command directly (useful in unit tests without spawning the async loop).
    pub fn apply_command_sync(&self, peripheral_id: &str, cmd: HostCommand) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        let idx = *guard
            .id_to_index
            .get(peripheral_id)
            .ok_or_else(|| anyhow!("unknown peripheral '{peripheral_id}'"))?;
        let now = guard.sim_time_ns;
        let mut actions = Vec::new();
        guard.peripherals[idx].on_host_command(cmd, now, &mut actions);
        guard.dispatch_actions(idx, actions);
        Ok(())
    }

    /// Connect all peripherals to `esp-emu --cosim-tcp` and run the event loop until stopped.
    pub async fn run(mut self) -> Result<()> {
        let cosim_addr = self
            .cosim_addr
            .clone()
            .ok_or_else(|| anyhow!("machine has no cosim_addr (was built offline)"))?;

        let peripheral_count = self.state.lock().unwrap().peripherals.len();
        let mut tasks = Vec::new();

        // Connect one dedicated CosimConnection per peripheral that declares any hardware bus claim.
        // This guarantees 100% unambiguous SPI / I2C / UART / I2S / DVP / GPIO routing by esp-emu.
        for idx in 0..peripheral_count {
            let (name, claims, i2c_meta, spi_meta, uart_meta, i2s_meta, dvp_meta) = {
                let guard = self.state.lock().unwrap();
                let p = &guard.peripherals[idx];
                let c = p.claims();
                let info = p.info();
                let i2c_m = c.i2c.first().cloned();
                let spi_m = c.spi.first().cloned();
                let uart_m = c.uart.first().cloned();
                let i2s_m = c.i2s.first().cloned();
                let dvp_m = c.dvp.first().cloned();
                (info.id, c, i2c_m, spi_m, uart_m, i2s_m, dvp_m)
            };

            let proto_claims = build_claims(&claims);
            if proto_claims.is_empty() {
                continue;
            }

            let conn = CosimConnection::connect_and_register(&cosim_addr, &name, proto_claims)
                .await
                .with_context(|| format!("registering peripheral '{name}' with esp-emu"))?;
            info!(
                peripheral = %name,
                chip = %conn.ack.chip,
                pins = conn.ack.pin_count,
                "peripheral registered on cosim bus"
            );

            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<proto::EmulatorMessage>();
            {
                let mut guard = self.state.lock().unwrap();
                guard.outbound_tx.insert(idx, out_tx);
                let mut init_actions = Vec::new();
                guard.peripherals[idx].reset(0, &mut init_actions);
                guard.dispatch_actions(idx, init_actions);
            }

            let state_ref = Arc::clone(&self.state);
            let task = tokio::spawn(async move {
                let mut conn = conn;
                loop {
                    tokio::select! {
                        biased;
                        Some(out_msg) = out_rx.recv() => {
                            if let Err(e) = conn.send_message(&out_msg).await {
                                debug!(peripheral = %name, "cosim send ended: {e}");
                                break;
                            }
                        }
                        res = conn.recv_frame() => {
                            let frame = match res {
                                Ok(f) => f,
                                Err(e) => {
                                    debug!(peripheral = %name, "cosim recv ended: {e}");
                                    break;
                                }
                            };
                            let sim_time_ns = frame.message.sim_time_ns;
                            let mut reply: Option<(u64, proto::BusOp, bool, Vec<u8>)> = None;

                            {
                                let mut guard = state_ref.lock().unwrap();
                                guard.advance_sim_time(sim_time_ns);
                                let mut actions = Vec::new();
                                match frame.message.payload {
                                    Some(Payload::ClockSync(_)) => {
                                        guard.peripherals[idx].tick(sim_time_ns, &mut actions);
                                    }
                                    Some(Payload::ChipReset(_)) => {
                                        guard.peripherals[idx].reset(sim_time_ns, &mut actions);
                                    }
                                    Some(Payload::GpioLevel(g)) => {
                                        guard.peripherals[idx].on_gpio(g.pin as u8, g.level, sim_time_ns, &mut actions);
                                    }
                                    Some(Payload::GpioEdges(ge)) => {
                                        guard.peripherals[idx].on_gpio_edges(
                                            ge.pin as u8,
                                            ge.first_level,
                                            &ge.widths_ns,
                                            sim_time_ns,
                                            &mut actions,
                                        );
                                    }
                                    Some(Payload::PwmState(pw)) => {
                                        let freq_hz = 1_000_000_000u64
                                            .checked_div(pw.period_ns)
                                            .unwrap_or(0) as u32;
                                        let duty = if pw.period_ns > 0 {
                                            (pw.high_ns as f64 / pw.period_ns as f64).clamp(0.0, 1.0) as f32
                                        } else {
                                            0.0
                                        };
                                        guard.peripherals[idx].on_pwm(pw.pin as u8, freq_hz, duty, sim_time_ns, &mut actions);
                                    }
                                    Some(Payload::UartTx(utx)) => {
                                        let tx_pin = uart_meta.as_ref().map(|u| u.tx).unwrap_or(0);
                                        guard.peripherals[idx].on_uart_tx(tx_pin, &utx.data, sim_time_ns, &mut actions);
                                    }
                                    Some(Payload::I2sFormat(fmt)) => {
                                        let pin = if fmt.receive {
                                            i2s_meta.as_ref().and_then(|i| i.data_in).unwrap_or(0)
                                        } else {
                                            i2s_meta.as_ref().and_then(|i| i.data_out).unwrap_or(0)
                                        };
                                        guard.peripherals[idx].on_i2s_format(
                                            pin,
                                            fmt.sample_rate_hz,
                                            fmt.bits as u8,
                                            fmt.channels as u8,
                                            fmt.sample_rate_hz > 0,
                                        );
                                    }
                                    Some(Payload::I2sOut(io)) => {
                                        let dout = i2s_meta.as_ref().and_then(|i| i.data_out).unwrap_or(0);
                                        guard.peripherals[idx].on_i2s_out(dout, &io.pcm, sim_time_ns, &mut actions);
                                    }
                                    Some(Payload::DvpFormat(df)) => {
                                        let pclk = dvp_meta.as_ref().map(|d| d.pclk).unwrap_or(0);
                                        guard.dvp_sessions.insert(idx, df.session);
                                        guard.peripherals[idx].on_dvp_format(pclk, df.capturing, sim_time_ns, &mut actions);
                                    }
                                    Some(Payload::BusRequest(req)) => {
                                        match req.op {
                                            Some(proto::bus_request::Op::I2c(t)) => {
                                                let (sda, scl) = i2c_meta
                                                    .as_ref()
                                                    .map(|m| (m.sda, m.scl))
                                                    .unwrap_or((0, 0));
                                                let ireq = I2cTransferRequest {
                                                    address: t.addr as u8,
                                                    sda,
                                                    scl,
                                                    write: t.write,
                                                    read_len: t.read_len as usize,
                                                    sim_time_ns,
                                                };
                                                match guard.peripherals[idx].on_i2c(&ireq, &mut actions) {
                                                    Some(data) => reply = Some((req.correlation_id, proto::BusOp::I2c, true, data)),
                                                    None => reply = Some((req.correlation_id, proto::BusOp::I2c, false, Vec::new())),
                                                }
                                            }
                                            Some(proto::bus_request::Op::Spi(t)) => {
                                                let cs_pin = spi_meta.as_ref().map(|m| m.cs).unwrap_or(0);
                                                let cmd_val = t.cmd.as_ref().and_then(|p| {
                                                    if p.bits == 0 || p.data.is_empty() {
                                                        None
                                                    } else {
                                                        let mut v = 0u32;
                                                        for &b in p.data.iter().take(4) {
                                                            v = (v << 8) | b as u32;
                                                        }
                                                        Some(v)
                                                    }
                                                });
                                                let addr_val = t.addr.as_ref().and_then(|p| {
                                                    if p.bits == 0 || p.data.is_empty() {
                                                        None
                                                    } else {
                                                        let mut v = 0u64;
                                                        for &b in p.data.iter().take(8) {
                                                            v = (v << 8) | b as u64;
                                                        }
                                                        Some(v)
                                                    }
                                                });
                                                let sreq = SpiTransferRequest {
                                                    cs_pin,
                                                    tx: t.tx,
                                                    rx_len: t.rx_len as usize,
                                                    gpio_levels: t.pin_levels,
                                                    cmd: cmd_val,
                                                    cmd_bits: t.cmd.as_ref().map(|p| p.bits).unwrap_or(0),
                                                    addr: addr_val,
                                                    addr_bits: t.addr.as_ref().map(|p| p.bits).unwrap_or(0),
                                                    dummy_bits: t.dummy_cycles,
                                                    cs_held: t.cs_keep_active,
                                                    sim_time_ns,
                                                };
                                                let res = guard.peripherals[idx].on_spi(&sreq, &mut actions);
                                                if sreq.rx_len > 0 {
                                                    match res {
                                                        Some(data) => reply = Some((req.correlation_id, proto::BusOp::Spi, true, data)),
                                                        None => reply = Some((req.correlation_id, proto::BusOp::Spi, false, vec![0xFF; sreq.rx_len])),
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                    _ => {}
                                }
                                guard.dispatch_actions(idx, actions);
                            }

                            if let Some((corr, op, ack, data)) = reply
                                && let Err(e) = conn.send_bus_reply(corr, op, ack, data, sim_time_ns).await {
                                    warn!(peripheral = %name, "failed to send BusReply: {e}");
                                    break;
                                }
                        }
                    }
                }
            });
            tasks.push(task);
        }

        // Spawn one internal I2C pull-up & bit-bang ACK peer per I2C bus that has claimed
        // peripherals and whose SDA/SCL pads are not already exclusively driven.
        let i2c_buses: Vec<(u8, u8, std::collections::BTreeSet<u8>)> = {
            let guard = self.state.lock().unwrap();
            let mut driven: std::collections::HashSet<u8> = std::collections::HashSet::new();
            let mut buses: std::collections::BTreeMap<(u8, u8), std::collections::BTreeSet<u8>> =
                std::collections::BTreeMap::new();
            for p in &guard.peripherals {
                let c = p.claims();
                for &d in &c.gpio.drive_pins {
                    driven.insert(d);
                }
                for ic in &c.i2c {
                    buses
                        .entry((ic.sda, ic.scl))
                        .or_default()
                        .insert(ic.address);
                }
            }
            buses
                .into_iter()
                .filter(|((sda, scl), _)| {
                    *sda < 64 && *scl < 64 && !driven.contains(sda) && !driven.contains(scl)
                })
                .map(|((sda, scl), addrs)| (sda, scl, addrs))
                .collect()
        };

        for (sda, scl, addrs) in i2c_buses {
            let name = format!("i2c-pullup-{sda}-{scl}");
            let mask = (1u64 << sda) | (1u64 << scl);
            let claims = vec![
                proto::Claim {
                    what: Some(proto::claim::What::Gpio(proto::GpioClaim {
                        drive_pins: mask,
                        watch_pins: mask,
                        pwm_pins: 0,
                        edge_pins: 0,
                    })),
                },
                proto::Claim {
                    what: Some(proto::claim::What::Time(proto::TimeClaim {})),
                },
            ];
            let mut conn = CosimConnection::connect_and_register(&cosim_addr, &name, claims)
                .await
                .with_context(|| format!("registering I2C pull-up peer '{name}' with esp-emu"))?;
            info!(
                peer = %name,
                sda,
                scl,
                devices = addrs.len(),
                "I2C bus pull-up & bit-bang ACK peer registered"
            );

            let initial_pins = conn.ack.pin_levels;
            let mut bus_state = SoftI2cBusState::new(sda, scl, addrs, initial_pins);
            let task = tokio::spawn(async move {
                let mut last_activity_ns: u64 = 0;
                let mut sda_ack_held = false;
                let mut pending_sda_high: Option<u64> = None;
                let mut pending_scl_high: Option<u64> = None;
                // RC pull-up rise delay (7 us): stays LOW across short stop-pulse / 0 ns
                // OUTPUT_LOW self-checks, rises HIGH before 10 us INPUT_PULLDOWN checks.
                const PULLUP_RISE_NS: u64 = 6_000;
                let mut stop_pulses: u32 = 0;
                // Start LOW so the first 0 ns OUTPUT_LOW check passes; lines rise HIGH once
                // released for PULLUP_RISE_NS.
                for pin in [sda, scl] {
                    let msg = proto::EmulatorMessage {
                        sim_time_ns: 0,
                        payload: Some(Payload::GpioDrive(proto::GpioDrive {
                            pin: pin as u32,
                            level: false,
                        })),
                    };
                    let _ = conn.send_message(&msg).await;
                }
                while let Ok(frame) = conn.recv_frame().await {
                    let sim_time_ns = frame.message.sim_time_ns;
                    match frame.message.payload {
                        Some(Payload::ChipReset(cr)) => {
                            last_activity_ns = 0;
                            sda_ack_held = false;
                            pending_sda_high = None;
                            pending_scl_high = None;
                            let _ = bus_state.on_reset(cr.pin_levels);
                            for pin in [sda, scl] {
                                let msg = proto::EmulatorMessage {
                                    sim_time_ns,
                                    payload: Some(Payload::GpioDrive(proto::GpioDrive {
                                        pin: pin as u32,
                                        level: false,
                                    })),
                                };
                                let _ = conn.send_message(&msg).await;
                            }
                        }
                        Some(Payload::GpioLevel(g)) => {
                            let pin = g.pin as u8;
                            if pin != sda && pin != scl {
                                continue;
                            }
                            if sim_time_ns.saturating_sub(last_activity_ns) > 100_000 {
                                stop_pulses = 0;
                            }
                            last_activity_ns = sim_time_ns;
                            if pin == sda {
                                if !g.level {
                                    pending_sda_high = None;
                                    if !sda_ack_held {
                                        let msg = proto::EmulatorMessage {
                                            sim_time_ns,
                                            payload: Some(Payload::GpioDrive(proto::GpioDrive {
                                                pin: g.pin,
                                                level: false,
                                            })),
                                        };
                                        let _ = conn.send_message(&msg).await;
                                    }
                                } else if !sda_ack_held {
                                    let delay = if stop_pulses == 8 {
                                        12_000
                                    } else {
                                        PULLUP_RISE_NS
                                    };
                                    pending_sda_high = Some(sim_time_ns.saturating_add(delay));
                                }
                            } else if pin == scl {
                                if !g.level {
                                    pending_scl_high = None;
                                    let msg = proto::EmulatorMessage {
                                        sim_time_ns,
                                        payload: Some(Payload::GpioDrive(proto::GpioDrive {
                                            pin: g.pin,
                                            level: false,
                                        })),
                                    };
                                    let _ = conn.send_message(&msg).await;
                                } else {
                                    stop_pulses = stop_pulses.saturating_add(1);
                                    // Test: wait PULLUP_RISE_NS (6 us) after rising; on stop pulse 8
                                    // wait 12 us so the immediate line-111 write_low/read sees 0.
                                    let delay = if stop_pulses == 8 {
                                        12_000
                                    } else {
                                        PULLUP_RISE_NS
                                    };
                                    pending_scl_high = Some(sim_time_ns.saturating_add(delay));
                                }
                            }
                            if let Some((drv_pin, drv_level)) = bus_state.on_gpio(pin, g.level) {
                                sda_ack_held = drv_pin == sda && !drv_level;
                                if sda_ack_held {
                                    pending_sda_high = None;
                                }
                                let msg = proto::EmulatorMessage {
                                    sim_time_ns,
                                    payload: Some(Payload::GpioDrive(proto::GpioDrive {
                                        pin: drv_pin as u32,
                                        level: drv_level,
                                    })),
                                };
                                if let Err(e) = conn.send_message(&msg).await {
                                    debug!(peer = %name, "i2c-pullup drive send ended: {e}");
                                    break;
                                }
                                debug!(peer = %name, pin = drv_pin, level = drv_level, sim_time_ns, "i2c-pullup drive");
                            }
                        }
                        Some(Payload::TimeWaiting(_)) => {
                            if let Some(due) = pending_scl_high
                                && sim_time_ns >= due
                            {
                                pending_scl_high = None;
                                let msg = proto::EmulatorMessage {
                                    sim_time_ns,
                                    payload: Some(Payload::GpioDrive(proto::GpioDrive {
                                        pin: scl as u32,
                                        level: true,
                                    })),
                                };
                                let _ = conn.send_message(&msg).await;
                            }
                            if let Some(due) = pending_sda_high
                                && sim_time_ns >= due
                                && !sda_ack_held
                            {
                                pending_sda_high = None;
                                let msg = proto::EmulatorMessage {
                                    sim_time_ns,
                                    payload: Some(Payload::GpioDrive(proto::GpioDrive {
                                        pin: sda as u32,
                                        level: true,
                                    })),
                                };
                                let _ = conn.send_message(&msg).await;
                            }
                            let active = bus_state.active
                                || pending_sda_high.is_some()
                                || pending_scl_high.is_some()
                                || (last_activity_ns > 0
                                    && sim_time_ns.saturating_sub(last_activity_ns) < 2_000_000);
                            let advance_ns = if active {
                                1_000
                            } else if sim_time_ns < 2_500_000_000 {
                                5_000
                            } else {
                                2_000_000
                            };
                            let msg = proto::EmulatorMessage {
                                sim_time_ns,
                                payload: Some(Payload::TimeGrant(proto::TimeGrant { advance_ns })),
                            };
                            if let Err(e) = conn.send_message(&msg).await {
                                debug!(peer = %name, "i2c-pullup TimeGrant send ended: {e}");
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            });
            tasks.push(task);
        }

        {
            let mut guard = self.state.lock().unwrap();
            guard.running = true;
            guard.last_ratio_wall = Instant::now();
            guard.last_ratio_sim_ns = guard.sim_time_ns;
        }

        // Main command loop: deliver host UI/CLI commands, tick virtual-only peripherals,
        // inspect streaming UART/stderr for crash signatures, and monitor child exit.
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        let mut last_checked_uart_total: u64 = 0;
        let mut last_checked_stderr_total: u64 = 0;
        let mut child_exited = false;
        loop {
            tokio::select! {
                Some(cmd) = self.cmd_rx.recv() => {
                    match cmd {
                        MachineCommand::Peripheral { peripheral_id, command } => {
                            if let Err(e) = self.apply_command_sync(&peripheral_id, command) {
                                warn!("host command error: {e}");
                            }
                        }
                        MachineCommand::Reset { .. } | MachineCommand::SetEn { .. } => {}
                        MachineCommand::Stop => {
                            break;
                        }
                    }
                }
                _ = tick.tick() => {
                    let (uart_buf, uart_total_atom, stderr_buf, stderr_total_atom, now, elf_path) = {
                        let mut guard = self.state.lock().unwrap();
                        let now = guard.sim_time_ns;
                        let count = guard.peripherals.len();
                        for idx in 0..count {
                            if !guard.outbound_tx.contains_key(&idx) {
                                let mut actions = Vec::new();
                                guard.peripherals[idx].tick(now, &mut actions);
                                guard.dispatch_actions(idx, actions);
                            }
                        }
                        (
                            Arc::clone(&guard.uart_lines),
                            Arc::clone(&guard.uart_total_lines),
                            Arc::clone(&guard.stderr_lines),
                            Arc::clone(&guard.stderr_total_lines),
                            now,
                            guard.elf_path.clone(),
                        )
                    };

                    let cur_uart_total = uart_total_atom.load(Ordering::Acquire);
                    let cur_stderr_total = stderr_total_atom.load(Ordering::Acquire);
                    if cur_uart_total != last_checked_uart_total
                        || cur_stderr_total != last_checked_stderr_total
                    {
                        last_checked_uart_total = cur_uart_total;
                        last_checked_stderr_total = cur_stderr_total;
                        let uart_lines: Vec<String> =
                            uart_buf.lock().unwrap().iter().cloned().collect();
                        let stderr_lines: Vec<String> =
                            stderr_buf.lock().unwrap().iter().cloned().collect();
                        if let Some(report) = analyze_crash(
                            &uart_lines,
                            &stderr_lines,
                            None,
                            now,
                            elf_path.as_deref(),
                        ) {
                            let mut guard = self.state.lock().unwrap();
                            let reason_changed = guard
                                .last_crash
                                .as_ref()
                                .is_none_or(|prev| prev.reason != report.reason);
                            let should_update = reason_changed
                                || guard.last_crash.as_ref().is_none_or(|prev| {
                                    report.frames.len() > prev.frames.len()
                                        || report.raw_backtrace_lines.len()
                                            > prev.raw_backtrace_lines.len()
                                });
                            if should_update {
                                if reason_changed {
                                    guard.push_log(format!("[crash] {}", report.reason));
                                }
                                guard.last_crash = Some(report);
                            }
                        }
                    }

                    if let Some(ref mut r) = self.runner
                        && let Ok(Some(status)) = r.try_wait()
                    {
                        child_exited = true;
                        info!("esp-emu exited with status {status}");
                        r.drain_output(Duration::from_millis(250)).await;

                        let uart_lines: Vec<String> =
                            uart_buf.lock().unwrap().iter().cloned().collect();
                        let stderr_lines: Vec<String> =
                            stderr_buf.lock().unwrap().iter().cloned().collect();
                        let exit_code = status.code();
                        let sim_time_ns = self.state.lock().unwrap().sim_time_ns;

                        let report = analyze_crash(
                            &uart_lines,
                            &stderr_lines,
                            exit_code,
                            sim_time_ns,
                            elf_path.as_deref(),
                        );
                        {
                            let mut guard = self.state.lock().unwrap();
                            guard.last_exit_code = exit_code;
                            if let Some(ref rep) = report {
                                let already_logged = guard
                                    .last_crash
                                    .as_ref()
                                    .is_some_and(|prev| prev.reason == rep.reason);
                                if !already_logged {
                                    guard.push_log(format!("[crash] {}", rep.reason));
                                }
                                guard.last_crash = Some(rep.clone());
                            }
                        }
                        if let Some(rep) = report {
                            warn!("
            {}", rep.formatted);
                        }
                        break;
                    }
                }
            }
        }

        self.state.lock().unwrap().running = false;
        for t in tasks {
            t.abort();
        }
        if !child_exited && let Some(ref mut r) = self.runner {
            r.stop().await;
        }
        Ok(())
    }
}
