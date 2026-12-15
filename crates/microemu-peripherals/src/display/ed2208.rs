use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, Spectra6Color, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

/// ED2208 / EL040EF1 E Ink Spectra 6 6-color SPI EPD controller (400x600, used in M5PaperColor).
pub struct Ed2208 {
    id: String,
    cs: u8,
    dc: u8,
    clk: u8,
    mosi: Option<u8>,
    rst: Option<PinRef>,
    busy: Option<PinRef>,
    power: Option<PinRef>,
    powered: bool,
    deep_sleep: bool,
    fb: Framebuffer,
    /// Packed 4-bit-per-pixel staging buffer (2 pixels per byte: high nibble left, low nibble right).
    ram: Vec<u8>,
    cur_cmd: u8,
    cmd_args: Vec<u8>,
    win_x: u16,
    win_y: u16,
    win_w: u16,
    win_h: u16,
    partial_mode: bool,
    cursor_byte: usize,
    busy_active: bool,
    busy_until_ns: u64,
}

impl Ed2208 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        width: u32,
        height: u32,
        cs: u8,
        dc: u8,
        clk: u8,
        mosi: Option<u8>,
        rst: Option<PinRef>,
        busy: Option<PinRef>,
        power: Option<PinRef>,
    ) -> Self {
        let bytes = ((width as usize) * (height as usize) + 1) / 2;
        Self {
            id,
            cs,
            dc,
            clk,
            mosi,
            rst,
            busy,
            power,
            powered: true,
            deep_sleep: false,
            fb: Framebuffer::new(width, height, DisplayKind::EpdSpectra6, DisplayShape::Rect),
            ram: vec![0x11; bytes], // 0x1 = White
            cur_cmd: 0,
            cmd_args: Vec::new(),
            win_x: 0,
            win_y: 0,
            win_w: width as u16,
            win_h: height as u16,
            partial_mode: false,
            cursor_byte: 0,
            busy_active: false,
            busy_until_ns: 0,
        }
    }

    fn set_busy(&mut self, active: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.busy_active = active;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            // ED2208 / Spectra 6 BUSY is active-LOW (HIGH = idle/ready)
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: !active,
                at_ns,
            });
        }
    }

    fn write_pixel_byte(&mut self, b: u8) {
        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        if self.partial_mode && self.win_w > 0 && self.win_h > 0 {
            let row_bytes = (self.win_w as usize + 1) / 2;
            let local_y = self.cursor_byte / row_bytes;
            let local_xb = self.cursor_byte % row_bytes;
            let gy = self.win_y as usize + local_y;
            let gx = self.win_x as usize + local_xb * 2;
            if gy < h && gx < w {
                let dst = (gy * w + gx) / 2;
                if dst < self.ram.len() {
                    self.ram[dst] = b;
                }
            }
        } else if self.cursor_byte < self.ram.len() {
            self.ram[self.cursor_byte] = b;
        }
        self.cursor_byte += 1;
    }

    fn render_framebuffer(&mut self) {
        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        for y in 0..h {
            for x in (0..w).step_by(2) {
                let idx = (y * w + x) / 2;
                let b = self.ram[idx];
                let c0 = Spectra6Color::from_nibble(b >> 4).to_rgb();
                let c1 = Spectra6Color::from_nibble(b & 0x0F).to_rgb();
                self.fb.set_pixel_rgb(x as u32, y as u32, c0[0], c0[1], c0[2]);
                if x + 1 < w {
                    self.fb
                        .set_pixel_rgb((x + 1) as u32, y as u32, c1[0], c1[1], c1[2]);
                }
            }
        }
        self.fb.mark_refreshed();
    }

    fn trigger_refresh(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.render_framebuffer();
        self.set_busy(true, sim_time_ns, actions);
        self.busy_until_ns = sim_time_ns + 5_000_000;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: true, // idle
                at_ns: self.busy_until_ns,
            });
        }
    }

    fn apply_args(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let a = &self.cmd_args;
        match self.cur_cmd {
            0x07 if !a.is_empty() && a[0] == 0xA5 => {
                self.deep_sleep = true;
            }
            0x17 if !a.is_empty() && (a[0] == 0xA5 || a[0] == 0xA7) => {
                // AUTO sequence: POWER_ON + DISPLAY_REFRESH + POWER_OFF [+ DEEP_SLEEP]
                let sleep_after = a[0] == 0xA7;
                self.trigger_refresh(sim_time_ns, actions);
                if sleep_after {
                    self.deep_sleep = true;
                }
            }
            0x83 if a.len() >= 9 => {
                // Partial window: x_start(2), x_end(2), y_start(2), y_end(2), en(1)
                let xs = u16::from_be_bytes([a[0], a[1]]);
                let xe = u16::from_be_bytes([a[2], a[3]]);
                let ys = u16::from_be_bytes([a[4], a[5]]);
                let ye = u16::from_be_bytes([a[6], a[7]]);
                self.win_x = xs;
                self.win_y = ys;
                self.win_w = xe.saturating_sub(xs).saturating_add(1);
                self.win_h = ye.saturating_sub(ys).saturating_add(1);
                self.partial_mode = a[8] != 0;
            }
            _ => {}
        }
    }

    fn handle_command(&mut self, cmd: u8, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.cur_cmd = cmd;
        self.cmd_args.clear();
        match cmd {
            0x10 => {
                // Data start transmission
                self.cursor_byte = 0;
            }
            0x12 => {
                // Display refresh
                self.trigger_refresh(sim_time_ns, actions);
            }
            0x04 => {
                // Power on
                self.deep_sleep = false;
                self.set_busy(false, sim_time_ns, actions);
            }
            _ => {}
        }
    }
}

impl Peripheral for Ed2208 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ed2208".to_string(),
            category: "display".to_string(),
            description: format!(
                "ED2208/EL040EF1 {}x{} Spectra 6 Color E-Paper",
                self.fb.width, self.fb.height
            ),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        if let Some(PinRef::Mcu(p)) = self.busy {
            gpio.drive_pins.push(p);
        }
        if let Some(ref p) = self.rst {
            match p {
                PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
            }
        }
        if let Some(PinRef::Expander { device, pin }) = &self.power {
            virtual_inputs.push((device.clone(), *pin));
        }
        BusClaims {
            spi: vec![SpiClaimSpec {
                cs: self.cs,
                clk: Some(self.clk),
                mosi: self.mosi,
                miso: None,
                wp: None,
                hd: None,
                cs_active_high: false,
            }],
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.cur_cmd = 0;
        self.cmd_args.clear();
        self.partial_mode = false;
        self.deep_sleep = false;
        self.set_busy(false, sim_time_ns, actions);
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if self.busy_active && sim_time_ns >= self.busy_until_ns {
            self.set_busy(false, sim_time_ns, actions);
        }
    }

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if let Some(cmd) = req.cmd {
            self.handle_command(cmd as u8, req.sim_time_ns, actions);
        }
        let dc_high = ((req.gpio_levels >> self.dc) & 1) != 0;
        if !req.tx.is_empty() {
            if !dc_high && req.cmd.is_none() {
                for &b in &req.tx {
                    self.handle_command(b, req.sim_time_ns, actions);
                }
            } else if self.cur_cmd == 0x10 {
                for &b in &req.tx {
                    self.write_pixel_byte(b);
                }
            } else {
                self.cmd_args.extend_from_slice(&req.tx);
                self.apply_args(req.sim_time_ns, actions);
            }
        }
        Some(vec![0u8; req.rx_len])
    }

    fn on_gpio(
        &mut self,
        pin: u8,
        high: bool,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if self.rst == Some(PinRef::Mcu(pin)) && !high {
            self.reset(sim_time_ns, actions);
        }
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.power.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.powered = high;
        }
    }

    fn framebuffer(&self) -> Option<&Framebuffer> {
        Some(&self.fb)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ed2208".to_string(),
            category: "display".to_string(),
            state: json!({
                "width": self.fb.width,
                "height": self.fb.height,
                "powered": self.powered,
                "deep_sleep": self.deep_sleep,
                "busy": self.busy_active,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
