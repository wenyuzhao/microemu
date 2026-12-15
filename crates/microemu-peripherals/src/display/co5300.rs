use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

/// CO5300 QSPI AMOLED Display Controller (468x468 / 466x466 round AMOLED, used in M5StopWatch).
///
/// Decodes QSPI opcodes (`0x02` single-line cmd/param, `0x32` quad-line pixel write,
/// `0x12` 1-4-4 write) and MIPI DCS commands: CASET (0x2A), RASET (0x2B),
/// RAMWR (0x2C), RAMWRC (0x3C), WRDISBV (0x51), COLMOD (0x3A), DISPON/OFF.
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
    display_on: bool,
    brightness: u8,
    colmod: u8,
    offset_x: u16,
    offset_y: u16,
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
    last_te_ns: u64,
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
            display_on: true,
            brightness: 255,
            colmod: 0x55, // RGB565 default
            offset_x,
            offset_y,
            fb: Framebuffer::new(width, height, DisplayKind::AmoledRgb, shape),
            cur_cmd: 0,
            xs: offset_x,
            xe: offset_x + width.saturating_sub(1) as u16,
            ys: offset_y,
            ye: offset_y + height.saturating_sub(1) as u16,
            x: offset_x,
            y: offset_y,
            odd: Vec::new(),
            frame_head: Vec::new(),
            last_te_ns: 0,
        }
    }

    fn reset_state(&mut self) {
        self.cur_cmd = 0;
        self.display_on = true;
        self.colmod = 0x55;
        self.xs = self.offset_x;
        self.xe = self.offset_x + self.fb.width.saturating_sub(1) as u16;
        self.ys = self.offset_y;
        self.ye = self.offset_y + self.fb.height.saturating_sub(1) as u16;
        self.x = self.xs;
        self.y = self.ys;
        self.odd.clear();
        self.frame_head.clear();
    }

    fn exec_cmd(&mut self, cmd: u8, params: &[u8]) {
        self.cur_cmd = cmd;
        match cmd {
            0x01 => self.reset_state(),
            0x28 => self.display_on = false,
            0x29 => self.display_on = true,
            0x3A if !params.is_empty() => self.colmod = params[0],
            0x51 if !params.is_empty() => self.brightness = params[0],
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
            0x3C => {
                if !params.is_empty() {
                    self.write_pixels(params);
                }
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

        let mut wrapped = false;
        for chunk in buf[..usable].chunks_exact(bpp) {
            let lx = self.x.saturating_sub(self.offset_x) as u32;
            let ly = self.y.saturating_sub(self.offset_y) as u32;
            if self.x >= self.offset_x && self.y >= self.offset_y {
                if bpp == 2 {
                    let px = u16::from_be_bytes([chunk[0], chunk[1]]);
                    self.fb.set_pixel_rgb565(lx, ly, px);
                } else {
                    self.fb.set_pixel_rgb(lx, ly, chunk[0], chunk[1], chunk[2]);
                }
            }
            self.x += 1;
            if self.x > self.xe {
                self.x = self.xs;
                self.y += 1;
                if self.y > self.ye {
                    self.y = self.ys;
                    wrapped = true;
                }
            }
        }
        if wrapped || usable > 0 {
            self.fb.mark_refreshed();
        }
    }
}

impl Peripheral for Co5300 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "co5300".to_string(),
            category: "display".to_string(),
            description: format!("CO5300 {}x{} QSPI AMOLED", self.fb.width, self.fb.height),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        if let Some(PinRef::Mcu(p)) = self.te {
            gpio.drive_pins.push(p);
        }
        for opt in [&self.rst, &self.power] {
            if let Some(p) = opt {
                match p {
                    PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                    PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
                }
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

    fn reset(&mut self, _sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.reset_state();
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        // Generate 60Hz tearing-effect (TE) pulse if wired to an MCU GPIO
        if let Some(PinRef::Mcu(te_pin)) = self.te {
            if sim_time_ns.saturating_sub(self.last_te_ns) >= 16_666_667 {
                self.last_te_ns = sim_time_ns;
                actions.push(PeripheralAction::DriveGpio {
                    pin: te_pin,
                    high: true,
                    at_ns: sim_time_ns,
                });
                actions.push(PeripheralAction::DriveGpio {
                    pin: te_pin,
                    high: false,
                    at_ns: sim_time_ns + 500_000,
                });
            }
        }
    }

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        // Case 1: Controller used explicit QSPI cmd + 24-bit addr phase (esp_lcd / M5GFX)
        if let (Some(_opcode), Some(addr)) = (req.cmd, req.addr) {
            if req.addr_bits >= 16 {
                let dcs_cmd = ((addr >> 8) & 0xFF) as u8;
                self.exec_cmd(dcs_cmd, &req.tx);
            } else if !req.tx.is_empty() {
                self.write_pixels(&req.tx);
            }
            if !req.cs_held {
                self.frame_head.clear();
            }
            return Some(vec![0u8; req.rx_len]);
        }

        // Case 2: Raw byte-stream QSPI framing ([opcode, 0x00, dcs_cmd, 0x00, payload...])
        let mut tx = req.tx.as_slice();
        if self.frame_head.len() < 4 {
            let need = (4 - self.frame_head.len()).min(tx.len());
            self.frame_head.extend_from_slice(&tx[..need]);
            tx = &tx[need..];
            if self.frame_head.len() == 4 {
                let dcs_cmd = self.frame_head[2];
                self.exec_cmd(dcs_cmd, tx);
            }
        } else if !tx.is_empty() && matches!(self.cur_cmd, 0x2C | 0x3C) {
            self.write_pixels(tx);
        }

        if !req.cs_held {
            self.frame_head.clear();
        }
        Some(vec![0u8; req.rx_len])
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.rst.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) && !high {
            self.reset_state();
        }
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
            kind: "co5300".to_string(),
            category: "display".to_string(),
            state: json!({
                "width": self.fb.width,
                "height": self.fb.height,
                "powered": self.powered,
                "display_on": self.display_on,
                "brightness": self.brightness,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
