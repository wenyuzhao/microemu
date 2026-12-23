use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

const FRAME_PERIOD_60HZ_NS: u64 = 16_666_667; // 60 Hz AMOLED refresh period
const TE_PULSE_WIDTH_NS: u64 = 500_000; // 500 us VSYNC TE pulse
const WAKE_SETTLE_NS: u64 = 120_000_000; // 120 ms MIPI DCS SLPOUT / SWRESET settle

/// CO5300 QSPI AMOLED Display Controller (468x468 / 466x466 round AMOLED, used in M5StopWatch).
///
/// Models real 60 Hz AMOLED scanout:
/// - Writes land in controller GRAM (`gram_rgb`).
/// - Visible panel framebuffer updates on 60 Hz VSYNC boundaries (synchronized with `TE` pulse),
///   scaled by `WRDISBV` (`0x51`) brightness and gated by `SLPOUT` 120 ms wake settle / `DISPON`.
pub struct Co5300 {
    id: String,
    cs: u8,
    clk: u8,
    io0: Option<u8>,
    io1: Option<u8>,
    io2: Option<u8>,
    io3: Option<u8>,
    te: Option<PinRef>,
    rst: Option<PinRef>,
    power: Option<PinRef>,
    powered: bool,
    sleep_in: bool,
    wake_ready_ns: u64,
    display_on: bool,
    brightness: u8,
    colmod: u8,
    offset_x: u16,
    offset_y: u16,
    gram_rgb: Vec<u8>,
    gram_dirty: bool,
    fb: Framebuffer,
    cur_cmd: u8,
    xs: u16,
    xe: u16,
    ys: u16,
    ye: u16,
    x: u16,
    y: u16,
    odd: Vec<u8>,
    frame_head: Vec<u8>,
    cmd_params: Vec<u8>,
    in_pixel_write: bool,
    cmd_executed: bool,
    cs_gpio_seen: bool,
    cs_low: bool,
    last_vsync_ns: u64,
}

impl Co5300 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        width: u32,
        height: u32,
        offset_x: u16,
        offset_y: u16,
        round: bool,
        cs: u8,
        clk: u8,
        io0: Option<u8>,
        io1: Option<u8>,
        io2: Option<u8>,
        io3: Option<u8>,
        te: Option<PinRef>,
        rst: Option<PinRef>,
        power: Option<PinRef>,
    ) -> Self {
        let shape = if round {
            DisplayShape::Round
        } else {
            DisplayShape::Rect
        };
        let fb = Framebuffer::new(width, height, DisplayKind::AmoledRgb, shape);
        let gram_rgb = fb.rgb.clone();
        Self {
            id,
            cs,
            clk,
            io0,
            io1,
            io2,
            io3,
            te,
            rst,
            power,
            powered: true,
            sleep_in: false,
            wake_ready_ns: 0,
            display_on: true,
            brightness: 255,
            colmod: 0x55,
            offset_x,
            offset_y,
            gram_rgb,
            gram_dirty: false,
            fb,
            cur_cmd: 0,
            xs: offset_x,
            xe: offset_x + width.saturating_sub(1) as u16,
            ys: offset_y,
            ye: offset_y + height.saturating_sub(1) as u16,
            x: offset_x,
            y: offset_y,
            odd: Vec::new(),
            frame_head: Vec::new(),
            cmd_params: Vec::new(),
            in_pixel_write: false,
            cmd_executed: false,
            cs_gpio_seen: false,
            cs_low: false,
            last_vsync_ns: 0,
        }
    }

    fn reset_state(&mut self, sim_time_ns: u64) {
        self.cur_cmd = 0;
        self.display_on = true;
        self.sleep_in = false;
        self.wake_ready_ns = sim_time_ns.saturating_add(WAKE_SETTLE_NS);
        self.colmod = 0x55;
        self.xs = self.offset_x;
        self.xe = self.offset_x + self.fb.width.saturating_sub(1) as u16;
        self.ys = self.offset_y;
        self.ye = self.offset_y + self.fb.height.saturating_sub(1) as u16;
        self.x = self.xs;
        self.y = self.ys;
        self.odd.clear();
        self.frame_head.clear();
        self.cmd_params.clear();
        self.in_pixel_write = false;
        self.cmd_executed = false;
        self.gram_dirty = true;
    }

    fn expected_param_len(cmd: u8) -> Option<usize> {
        match cmd {
            0x01 | 0x10 | 0x11 | 0x12 | 0x13 | 0x20 | 0x21 | 0x28 | 0x29 => Some(0),
            0x34 | 0x35 | 0x36 | 0x3A | 0x51 | 0x53 | 0x55 | 0xFE => Some(1),
            0x44 => Some(2),
            0x2A | 0x2B | 0x30 | 0x31 => Some(4),
            _ => None,
        }
    }

    fn end_spi_frame(&mut self, sim_time_ns: u64) {
        if !self.cmd_executed && self.frame_head.len() == 4 && !self.in_pixel_write {
            let cmd = self.cur_cmd;
            let params = std::mem::take(&mut self.cmd_params);
            self.exec_cmd(cmd, &params, sim_time_ns);
        }
        self.frame_head.clear();
        self.cmd_params.clear();
        self.in_pixel_write = false;
        self.cmd_executed = false;
    }

    fn exec_cmd(&mut self, cmd: u8, params: &[u8], sim_time_ns: u64) {
        self.cur_cmd = cmd;
        match cmd {
            0x01 => self.reset_state(sim_time_ns),
            0x10 => {
                self.sleep_in = true;
                self.gram_dirty = true;
            }
            0x11 => {
                self.sleep_in = false;
                self.wake_ready_ns = sim_time_ns.saturating_add(WAKE_SETTLE_NS);
                self.gram_dirty = true;
            }
            0x28 => {
                self.display_on = false;
                self.gram_dirty = true;
            }
            0x29 => {
                self.display_on = true;
                self.gram_dirty = true;
            }
            0x3A if !params.is_empty() => self.colmod = params[0],
            0x51 if !params.is_empty() => {
                self.brightness = params[0];
                self.gram_dirty = true;
            }
            0x2A if params.len() >= 4 => {
                self.xs = u16::from_be_bytes([params[0], params[1]]);
                self.xe = u16::from_be_bytes([params[2], params[3]]);
            }
            0x2B if params.len() >= 4 => {
                self.ys = u16::from_be_bytes([params[0], params[1]]);
                self.ye = u16::from_be_bytes([params[2], params[3]]);
            }
            0x2C => {
                self.x = self.xs;
                self.y = self.ys;
                self.odd.clear();
                if !params.is_empty() {
                    self.write_pixels(params);
                }
            }
            0x3C if !params.is_empty() => {
                self.write_pixels(params);
            }
            _ => {}
        }
    }

    fn write_pixels(&mut self, data: &[u8]) {
        let mut buf = Vec::with_capacity(self.odd.len() + data.len());
        buf.extend_from_slice(&self.odd);
        buf.extend_from_slice(data);
        self.odd.clear();

        let bpp = if (self.colmod & 0x0F) == 0x07 { 3 } else { 2 };
        let usable = (buf.len() / bpp) * bpp;
        self.odd.extend_from_slice(&buf[usable..]);

        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        for chunk in buf[..usable].chunks_exact(bpp) {
            if self.x >= self.offset_x && self.y >= self.offset_y {
                let lx = (self.x - self.offset_x) as usize;
                let ly = (self.y - self.offset_y) as usize;
                if lx < w && ly < h {
                    let o = (ly * w + lx) * 3;
                    if bpp == 2 {
                        let px = u16::from_be_bytes([chunk[0], chunk[1]]);
                        let r = (((px >> 11) & 0x1F) as u8) << 3;
                        let g = (((px >> 5) & 0x3F) as u8) << 2;
                        let b = ((px & 0x1F) as u8) << 3;
                        self.gram_rgb[o] = r | (r >> 5);
                        self.gram_rgb[o + 1] = g | (g >> 6);
                        self.gram_rgb[o + 2] = b | (b >> 5);
                    } else {
                        self.gram_rgb[o] = chunk[0];
                        self.gram_rgb[o + 1] = chunk[1];
                        self.gram_rgb[o + 2] = chunk[2];
                    }
                }
            }
            self.x += 1;
            if self.x > self.xe {
                self.x = self.xs;
                self.y += 1;
                if self.y > self.ye {
                    self.y = self.ys;
                }
            }
        }
        if usable > 0 {
            self.gram_dirty = true;
        }
    }

    /// Scanout GRAM -> visible AMOLED framebuffer on 60 Hz VSYNC boundary.
    fn scanout(&mut self, sim_time_ns: u64) {
        if !self.gram_dirty {
            return;
        }
        let lit =
            self.powered && self.display_on && !self.sleep_in && sim_time_ns >= self.wake_ready_ns;
        if !lit {
            self.fb.rgb.fill(0);
        } else if self.brightness == 255 {
            self.fb.rgb.copy_from_slice(&self.gram_rgb);
        } else {
            let br = self.brightness as u16;
            for (dst, &src) in self.fb.rgb.iter_mut().zip(self.gram_rgb.iter()) {
                *dst = ((src as u16 * br) / 255) as u8;
            }
        }
        self.gram_dirty = false;
        self.fb.record_frame_at(sim_time_ns, FRAME_PERIOD_60HZ_NS);
    }
}

impl Peripheral for Co5300 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "co5300".to_string(),
            category: "display".to_string(),
            description: format!(
                "CO5300 {}x{} QSPI AMOLED (60 Hz)",
                self.fb.width, self.fb.height
            ),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        if let Some(PinRef::Mcu(p)) = self.te {
            gpio.drive_pins.push(p);
        }
        gpio.watch_pins.push(self.cs);
        for p in [&self.rst, &self.power].into_iter().flatten() {
            match p {
                PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
            }
        }
        BusClaims {
            spi: vec![SpiClaimSpec {
                cs: self.cs,
                clk: Some(self.clk),
                mosi: self.io0,
                miso: self.io1,
                wp: self.io2,
                hd: self.io3,
                cs_active_high: false,
            }],
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.reset_state(sim_time_ns);
        self.wake_ready_ns = sim_time_ns;
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if sim_time_ns.saturating_sub(self.last_vsync_ns) >= FRAME_PERIOD_60HZ_NS {
            self.last_vsync_ns = sim_time_ns;
            if let Some(PinRef::Mcu(te_pin)) = self.te {
                actions.push(PeripheralAction::DriveGpio {
                    pin: te_pin,
                    high: true,
                    at_ns: sim_time_ns,
                });
                actions.push(PeripheralAction::DriveGpio {
                    pin: te_pin,
                    high: false,
                    at_ns: sim_time_ns + TE_PULSE_WIDTH_NS,
                });
            }
            self.scanout(sim_time_ns);
        }
    }

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if let (Some(_opcode), Some(addr)) = (req.cmd, req.addr) {
            if req.addr_bits >= 16 {
                let dcs_cmd = ((addr >> 8) & 0xFF) as u8;
                self.exec_cmd(dcs_cmd, &req.tx, req.sim_time_ns);
            } else if !req.tx.is_empty() {
                self.write_pixels(&req.tx);
            }
            if !req.cs_held && !self.cs_low {
                self.frame_head.clear();
                self.cmd_params.clear();
                self.in_pixel_write = false;
                self.cmd_executed = false;
            }
            return Some(vec![0u8; req.rx_len]);
        }

        let mut tx = req.tx.as_slice();
        if self.in_pixel_write {
            if !tx.is_empty() {
                self.write_pixels(tx);
            }
        } else if self.frame_head.len() < 4 {
            let need = (4 - self.frame_head.len()).min(tx.len());
            self.frame_head.extend_from_slice(&tx[..need]);
            tx = &tx[need..];
            if self.frame_head.len() == 4 {
                let dcs_cmd = self.frame_head[2];
                self.cur_cmd = dcs_cmd;
                self.cmd_params.clear();
                self.cmd_executed = false;
                if matches!(dcs_cmd, 0x2C | 0x3C) {
                    self.in_pixel_write = true;
                    self.exec_cmd(dcs_cmd, tx, req.sim_time_ns);
                    self.cmd_executed = true;
                } else {
                    self.in_pixel_write = false;
                    self.cmd_params.extend_from_slice(tx);
                    if let Some(expected) = Self::expected_param_len(dcs_cmd)
                        && self.cmd_params.len() >= expected
                    {
                        let params = std::mem::take(&mut self.cmd_params);
                        self.exec_cmd(dcs_cmd, &params, req.sim_time_ns);
                        self.cmd_executed = true;
                    }
                }
            }
        } else if !tx.is_empty() {
            self.cmd_params.extend_from_slice(tx);
            if !self.cmd_executed
                && let Some(expected) = Self::expected_param_len(self.cur_cmd)
                && self.cmd_params.len() >= expected
            {
                let cmd = self.cur_cmd;
                let params = std::mem::take(&mut self.cmd_params);
                self.exec_cmd(cmd, &params, req.sim_time_ns);
                self.cmd_executed = true;
            }
        }

        // Preserve compatibility with single-transfer callers (such as unit tests) that
        // never toggle CS via `on_gpio`: once a command completes, reset framing state.
        if !self.cs_gpio_seen && !req.cs_held && self.cmd_executed {
            self.end_spi_frame(req.sim_time_ns);
        }
        Some(vec![0u8; req.rx_len])
    }

    fn on_gpio(
        &mut self,
        pin: u8,
        high: bool,
        sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if pin == self.cs {
            self.cs_gpio_seen = true;
            self.cs_low = !high;
            if high {
                self.end_spi_frame(sim_time_ns);
            }
        }
        if self.rst == Some(PinRef::Mcu(pin)) && !high {
            self.reset_state(sim_time_ns);
        }
        if self.power == Some(PinRef::Mcu(pin)) {
            self.powered = high;
            self.gram_dirty = true;
        }
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.rst.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) && !high {
            self.reset_state(sim_time_ns);
        }
        if self.power.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.powered = high;
            self.gram_dirty = true;
        }
    }

    fn framebuffer(&self) -> Option<&Framebuffer> {
        Some(&self.fb)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "co5300".to_string(),
            category: "display".to_string(),
            state: json!({
                "width": self.fb.width,
                "height": self.fb.height,
                "powered": self.powered,
                "display_on": self.display_on && !self.sleep_in,
                "brightness": self.brightness,
                "measured_fps": self.fb.measured_fps,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
