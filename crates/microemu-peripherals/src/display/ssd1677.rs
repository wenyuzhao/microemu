use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

/// SSD1677 SPI E-Paper Controller (800x480 4-level grayscale, used in M5PaperMono).
pub struct Ssd1677 {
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
    ram_bw: Vec<u8>,
    ram_red: Vec<u8>,
    cur_cmd: u8,
    cmd_args: Vec<u8>,
    x_start: u16,
    x_end: u16,
    y_start: u16,
    y_end: u16,
    x_cnt: u16,
    y_cnt: u16,
    data_entry: u8,
    disp_ctrl1: u8,
    deep_sleep: bool,
    busy_until_ns: u64,
    busy_active: bool,
}

impl Ssd1677 {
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
            fb: Framebuffer::new(width, height, DisplayKind::EpdGray4, DisplayShape::Rect),
            ram_bw: vec![0xFF; bytes],
            ram_red: vec![0xFF; bytes],
            cur_cmd: 0,
            cmd_args: Vec::new(),
            x_start: 0,
            x_end: width.saturating_sub(1) as u16,
            y_start: 0,
            y_end: height.saturating_sub(1) as u16,
            x_cnt: 0,
            y_cnt: 0,
            data_entry: 0x03,
            disp_ctrl1: 0x00,
            deep_sleep: false,
            busy_until_ns: 0,
            busy_active: false,
        }
    }

    fn row_bytes(&self) -> usize {
        (self.fb.width as usize + 7) / 8
    }

    fn soft_reset(&mut self) {
        self.cur_cmd = 0;
        self.cmd_args.clear();
        self.x_start = 0;
        self.x_end = self.fb.width.saturating_sub(1) as u16;
        self.y_start = 0;
        self.y_end = self.fb.height.saturating_sub(1) as u16;
        self.x_cnt = 0;
        self.y_cnt = 0;
        self.data_entry = 0x03;
        self.deep_sleep = false;
    }

    fn write_ram_byte(&mut self, is_red: bool, byte: u8) {
        let rb = self.row_bytes();
        let x_byte = (self.x_cnt as usize) / 8;
        let y = self.y_cnt as usize;
        if y < self.fb.height as usize && x_byte < rb {
            let idx = y * rb + x_byte;
            if is_red {
                self.ram_red[idx] = byte;
            } else {
                self.ram_bw[idx] = byte;
            }
        }
        // Advance address counters according to data_entry mode (AM=bit2, ID1=bit1, ID0=bit0)
        let x_inc = (self.data_entry & 0x01) != 0;
        let y_inc = (self.data_entry & 0x02) != 0;
        let am_y = (self.data_entry & 0x04) != 0;
        if !am_y {
            if x_inc {
                if self.x_cnt + 8 <= self.x_end {
                    self.x_cnt += 8;
                } else {
                    self.x_cnt = self.x_start;
                    self.step_y(y_inc);
                }
            } else if self.x_cnt >= self.x_start + 8 {
                self.x_cnt -= 8;
            } else {
                self.x_cnt = self.x_end;
                self.step_y(y_inc);
            }
        } else {
            self.step_y(y_inc);
        }
    }

    fn step_y(&mut self, y_inc: bool) {
        if y_inc {
            if self.y_cnt < self.y_end {
                self.y_cnt += 1;
            } else {
                self.y_cnt = self.y_start;
            }
        } else if self.y_cnt > self.y_start {
            self.y_cnt -= 1;
        } else {
            self.y_cnt = self.y_end;
        }
    }

    fn apply_cmd_args(&mut self) {
        let a = &self.cmd_args;
        match self.cur_cmd {
            0x10 if !a.is_empty() => {
                self.deep_sleep = (a[0] & 0x03) != 0;
            }
            0x11 if !a.is_empty() => {
                self.data_entry = a[0] & 0x07;
            }
            0x21 if !a.is_empty() => {
                self.disp_ctrl1 = a[0];
            }
            0x44 if a.len() >= 4 => {
                self.x_start = u16::from_le_bytes([a[0], a[1]]) & 0x03FF;
                self.x_end = u16::from_le_bytes([a[2], a[3]]) & 0x03FF;
            }
            0x45 if a.len() >= 4 => {
                self.y_start = u16::from_le_bytes([a[0], a[1]]) & 0x03FF;
                self.y_end = u16::from_le_bytes([a[2], a[3]]) & 0x03FF;
            }
            0x4E if a.len() >= 2 => {
                self.x_cnt = u16::from_le_bytes([a[0], a[1]]) & 0x03FF;
            }
            0x4F if a.len() >= 2 => {
                self.y_cnt = u16::from_le_bytes([a[0], a[1]]) & 0x03FF;
            }
            _ => {}
        }
    }

    fn render_framebuffer(&mut self) {
        let rb = self.row_bytes();
        let bypass_red = (self.disp_ctrl1 & 0x40) != 0;
        for y in 0..self.fb.height as usize {
            for x in 0..self.fb.width as usize {
                let idx = y * rb + (x / 8);
                let bit = 7 - (x & 7);
                let bw = (self.ram_bw[idx] >> bit) & 1;
                let red = (self.ram_red[idx] >> bit) & 1;
                let luma = if bypass_red {
                    if bw != 0 { 0xFF } else { 0x00 }
                } else {
                    // 2-bit 4-level grayscale: (red<<1 | bw) -> 0=black, 1=dark, 2=light, 3=white
                    match (red << 1) | bw {
                        0 => 0x10,
                        1 => 0x60,
                        2 => 0xB0,
                        _ => 0xFF,
                    }
                };
                self.fb.set_pixel_gray(x as u32, y as u32, luma);
            }
        }
        self.fb.mark_refreshed();
    }

    fn set_busy(&mut self, active: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.busy_active = active;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            // SSD1677 BUSY is active-HIGH
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: active,
                at_ns,
            });
        }
    }

    fn handle_command(&mut self, cmd: u8, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.apply_cmd_args();
        self.cur_cmd = cmd;
        self.cmd_args.clear();
        match cmd {
            0x12 => self.soft_reset(),
            0x20 => {
                // Master Activation -> refresh panel & pulse BUSY briefly
                self.render_framebuffer();
                self.set_busy(true, sim_time_ns, actions);
                self.busy_until_ns = sim_time_ns + 2_000_000; // 2ms simulated refresh
                if let Some(PinRef::Mcu(pin)) = self.busy {
                    actions.push(PeripheralAction::DriveGpio {
                        pin,
                        high: false,
                        at_ns: self.busy_until_ns,
                    });
                }
            }
            _ => {}
        }
    }
}

impl Peripheral for Ssd1677 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ssd1677".to_string(),
            category: "display".to_string(),
            description: format!("SSD1677 {}x{} 4-gray SPI E-Paper", self.fb.width, self.fb.height),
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
        self.soft_reset();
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
                    0x24 => {
                        for &b in &req.tx {
                            self.write_ram_byte(false, b);
                        }
                    }
                    0x26 => {
                        for &b in &req.tx {
                            self.write_ram_byte(true, b);
                        }
                    }
                    _ => {
                        self.cmd_args.extend_from_slice(&req.tx);
                        self.apply_cmd_args();
                    }
                }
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
            self.soft_reset();
            self.set_busy(false, sim_time_ns, actions);
        }
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if self.rst.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) && !high {
            self.soft_reset();
            self.set_busy(false, sim_time_ns, actions);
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
            kind: "ssd1677".to_string(),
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
