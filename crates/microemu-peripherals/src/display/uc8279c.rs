use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

/// UC8279C SPI E-Paper Controller (768x552, used in EEGOREAD A4).
///
/// Supports DTM1 (0x10) / DTM2 (0x13) dual-plane RAM, LUT loading (0x20..0x24),
/// POWER_ON (0x04), DISPLAY_REFRESH (0x12), and active-low BUSY pin.
pub struct Uc8279c {
    id: String,
    cs: u8,
    dc: u8,
    clk: u8,
    mosi: Option<u8>,
    rst: Option<PinRef>,
    busy: Option<PinRef>,
    power: Option<PinRef>,
    powered: bool,
    fb: Framebuffer,
    dtm1: Vec<u8>,
    dtm2: Vec<u8>,
    dtm1_written_since_refresh: bool,
    dtm2_written_since_refresh: bool,
    cur_cmd: u8,
    cursor: usize,
    busy_active: bool,
    busy_until_ns: u64,
}

impl Uc8279c {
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
        let bytes = ((width as usize + 7) / 8) * (height as usize);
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
            fb: Framebuffer::new(width, height, DisplayKind::EpdGray4, DisplayShape::RoundedRect),
            dtm1: vec![0xFF; bytes],
            dtm2: vec![0xFF; bytes],
            dtm1_written_since_refresh: false,
            dtm2_written_since_refresh: false,
            cur_cmd: 0,
            cursor: 0,
            busy_active: false,
            busy_until_ns: 0,
        }
    }

    fn set_busy(&mut self, active: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.busy_active = active;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            // UC8279C BUSY_N is active-LOW (HIGH = ready)
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: !active,
                at_ns,
            });
        }
    }

    fn render_framebuffer(&mut self) {
        let rb = (self.fb.width as usize + 7) / 8;
        let gray4 = self.dtm1_written_since_refresh && self.dtm2_written_since_refresh;
        for y in 0..self.fb.height as usize {
            for x in 0..self.fb.width as usize {
                let idx = y * rb + (x / 8);
                let bit = 7 - (x & 7);
                let b1 = (self.dtm1[idx] >> bit) & 1;
                let b2 = (self.dtm2[idx] >> bit) & 1;
                let luma = if gray4 {
                    match (b2 << 1) | b1 {
                        0 => 0x10,
                        1 => 0x60,
                        2 => 0xB0,
                        _ => 0xFF,
                    }
                } else if b2 != 0 {
                    0xFF
                } else {
                    0x10
                };
                self.fb.set_pixel_gray(x as u32, y as u32, luma);
            }
        }
        self.dtm1_written_since_refresh = false;
        self.dtm2_written_since_refresh = false;
        self.fb.mark_refreshed();
    }

    fn handle_command(&mut self, cmd: u8, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.cur_cmd = cmd;
        match cmd {
            0x10 => {
                self.cursor = 0;
            }
            0x13 => {
                self.cursor = 0;
            }
            0x04 => {
                self.powered = true;
                self.set_busy(false, sim_time_ns, actions);
            }
            0x02 => {
                self.set_busy(false, sim_time_ns, actions);
            }
            0x12 => {
                self.render_framebuffer();
                self.set_busy(true, sim_time_ns, actions);
                self.busy_until_ns = sim_time_ns + 2_000_000;
                if let Some(PinRef::Mcu(pin)) = self.busy {
                    actions.push(PeripheralAction::DriveGpio {
                        pin,
                        high: true,
                        at_ns: self.busy_until_ns,
                    });
                }
            }
            _ => {}
        }
    }
}

impl Peripheral for Uc8279c {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "uc8279c".to_string(),
            category: "display".to_string(),
            description: format!("UC8279C {}x{} SPI E-Paper", self.fb.width, self.fb.height),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(PinRef::Mcu(p)) = self.busy {
            gpio.drive_pins.push(p);
        }
        if let Some(PinRef::Mcu(p)) = self.rst {
            gpio.watch_pins.push(p);
        }
        if let Some(PinRef::Mcu(p)) = self.power {
            gpio.watch_pins.push(p);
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
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.cur_cmd = 0;
        self.cursor = 0;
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
            } else {
                match self.cur_cmd {
                    0x10 => {
                        self.dtm1_written_since_refresh = true;
                        for &b in &req.tx {
                            if self.cursor < self.dtm1.len() {
                                self.dtm1[self.cursor] = b;
                            }
                            self.cursor += 1;
                        }
                    }
                    0x13 => {
                        self.dtm2_written_since_refresh = true;
                        for &b in &req.tx {
                            if self.cursor < self.dtm2.len() {
                                self.dtm2[self.cursor] = b;
                            }
                            self.cursor += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        // Handle UC8279C VER/FLG probe reads (0x70 / 0x71)
        if req.rx_len > 0 {
            let mut resp = vec![0u8; req.rx_len];
            match self.cur_cmd {
                0x70 => {
                    // Chip version response (non-zero indicates UC8279C)
                    let ver = [0x01, 0x00, 0x02];
                    for (i, b) in resp.iter_mut().enumerate() {
                        *b = ver.get(i).copied().unwrap_or(0);
                    }
                }
                0x71 => {
                    // Status flags: bit 0 = BUSY_N (1 = idle)
                    resp[0] = if self.busy_active { 0x00 } else { 0x01 };
                }
                _ => {}
            }
            return Some(resp);
        }
        Some(Vec::new())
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
        if self.power == Some(PinRef::Mcu(pin)) {
            self.powered = high;
        }
    }

    fn framebuffer(&self) -> Option<&Framebuffer> {
        Some(&self.fb)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "uc8279c".to_string(),
            category: "display".to_string(),
            state: json!({
                "width": self.fb.width,
                "height": self.fb.height,
                "powered": self.powered,
                "busy": self.busy_active,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
