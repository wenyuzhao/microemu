use crate::snapshot::{DisplayMeta, MachineSnapshot};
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
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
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
    uart_lines: Arc<Mutex<VecDeque<String>>>,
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
    }

    fn dispatch_actions(&mut self, source_idx: usize, actions: Vec<PeripheralAction>) {
        let mut queue: VecDeque<(usize, PeripheralAction)> = actions
            .into_iter()
            .map(|a| (source_idx, a))
            .collect();

        while let Some((src_idx, action)) = queue.pop_front() {
            match &action {
                PeripheralAction::VirtualPinChanged { device, pin, high } => {
                    if let Some(targets) =
                        self.virtual_pin_routes.get(&(device.clone(), *pin)).cloned()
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
                    if let Some(targets) =
                        self.virtual_pin_routes.get(&(device.clone(), *pin)).cloned()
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
                        && let Some(tx) = self.outbound_tx.get(&src_idx) {
                            let _ = tx.send(proto_msg);
                        }
                }
            }
        }
    }

    fn primary_display_index(&self) -> Option<usize> {
        if let Some(ref pid) = self.board.ui.primary_display
            && let Some(&idx) = self.id_to_index.get(pid)
                && self.peripherals[idx].framebuffer().is_some() {
                    return Some(idx);
                }
        self.peripherals
            .iter()
            .position(|p| p.framebuffer().is_some())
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
        let uart_lines = self.uart_lines.lock().unwrap().iter().cloned().collect();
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

    pub fn primary_display_generation(&self) -> Option<u64> {
        let guard = self.state.lock().unwrap();
        let idx = guard.primary_display_index()?;
        let fb = guard.peripherals[idx].framebuffer()?;
        Some(fb.generation)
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

    pub fn send_peripheral_command(&self, peripheral_id: String, command: HostCommand) -> Result<()> {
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
            uart_lines,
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
                elf: opts.elf.clone(),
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
            machine.state.lock().unwrap().uart_lines = Arc::clone(&r.uart_lines);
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
                                                match guard.peripherals[idx].on_spi(&sreq, &mut actions) {
                                                    Some(data) => reply = Some((req.correlation_id, proto::BusOp::Spi, true, data)),
                                                    None => reply = Some((req.correlation_id, proto::BusOp::Spi, false, vec![0xFF; sreq.rx_len])),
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

        {
            let mut guard = self.state.lock().unwrap();
            guard.running = true;
            guard.last_ratio_wall = Instant::now();
            guard.last_ratio_sim_ns = guard.sim_time_ns;
        }

        // Main command loop: deliver host UI/CLI commands, tick virtual-only peripherals, and monitor child exit.
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(50));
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
                    {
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
                    }
                    if let Some(ref mut r) = self.runner
                        && let Ok(Some(status)) = r.try_wait() {
                            info!("esp-emu exited with status {status}");
                            break;
                        }
                }
            }
        }

        self.state.lock().unwrap().running = false;
        for t in tasks {
            t.abort();
        }
        if let Some(ref mut r) = self.runner {
            r.stop().await;
        }
        Ok(())
    }
}
