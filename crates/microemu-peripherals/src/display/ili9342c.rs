use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

/// ILI9342C / ILI9342E SPI IPS LCD Controller (320x240, used in M5Stack-Chan / CoreS3).
pub struct Ili9342c {
    id: String,
    cs: u8,
    dc: u8,
    clk: u8,
    mosi: Option<u8>,
    miso: Option<u8>,
    rst: Option<PinRef>,
    backlight: Option<PinRef>,
    variant_e: bool,
    backlight_level: f32,
    fb: Framebuffer,
    cur_cmd: u8,
    cmd_args: Vec<u8>,
    xs: u16,
    xe: u16,
    ys: u16,
    ye: u16,
    x: u16,
    y: u16,
    inverted: bool,
    display_on: bool,
    odd: Vec<u8>,
}

impl Ili9342c {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        width: u32,
        height: u32,
        cs: u8,
        dc: u8,
        clk: u8,
        mosi: Option<u8>,
        miso: Option<u8>,
        rst: Option<PinRef>,
        backlight: Option<PinRef>,
        variant_e: bool,
    ) -> Self {
        Self {
            id,
            cs,
            dc,
            clk,
            mosi,
            miso,
            rst,
            backlight,
            variant_e,
            backlight_level: 1.0,
            fb: Framebuffer::new(width, height, DisplayKind::LcdRgb, DisplayShape::Rect),
            cur_cmd: 0,
            cmd_args: Vec::new(),
            xs: 0,
            xe: width.saturating_sub(1) as u16,
            ys: 0,
            ye: height.saturating_sub(1) as u16,
            x: 0,
            y: 0,
            inverted: false,
            display_on: true,
            odd: Vec::new(),
        }
    }

    fn reset_state(&mut self) {
        self.cur_cmd = 0;
        self.cmd_args.clear();
        self.xs = 0;
        self.xe = self.fb.width.saturating_sub(1) as u16;
        self.ys = 0;
        self.ye = self.fb.height.saturating_sub(1) as u16;
        self.x = 0;
        self.y = 0;
        self.inverted = false;
        self.display_on = true;
        self.odd.clear();
    }

    fn flush_args(&mut self) {
        let a = &self.cmd_args;
        match self.cur_cmd {
            0x2A if a.len() >= 4 => {
                self.xs = u16::from_be_bytes([a[0], a[1]]);
                self.xe = u16::from_be_bytes([a[2], a[3]]);
            }
            0x2B if a.len() >= 4 => {
                self.ys = u16::from_be_bytes([a[0], a[1]]);
                self.ye = u16::from_be_bytes([a[2], a[3]]);
            }
            _ => {}
        }
    }

    fn handle_command(&mut self, cmd: u8) {
        self.flush_args();
        self.cur_cmd = cmd;
        self.cmd_args.clear();
        match cmd {
            0x01 => self.reset_state(),
            0x20 => self.inverted = false,
            0x21 => self.inverted = true,
            0x28 => self.display_on = false,
            0x29 => self.display_on = true,
            0x2C => {
                self.x = self.xs;
                self.y = self.ys;
                self.odd.clear();
            }
            _ => {}
        }
    }

    fn write_pixels(&mut self, data: &[u8]) {
        let mut buf = Vec::with_capacity(self.odd.len() + data.len());
        buf.extend_from_slice(&self.odd);
        buf.extend_from_slice(data);
        self.odd.clear();

        let usable = buf.len() & !1;
        self.odd.extend_from_slice(&buf[usable..]);

        for chunk in buf[..usable].chunks_exact(2) {
            let mut px = u16::from_be_bytes([chunk[0], chunk[1]]);
            if self.inverted {
                px ^= 0xFFFF;
            }
            self.fb.set_pixel_rgb565(self.x as u32, self.y as u32, px);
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
            self.fb.mark_refreshed();
        }
    }
}

impl Peripheral for Ili9342c {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ili9342c".to_string(),
            category: "display".to_string(),
            description: format!("ILI9342C {}x{} SPI IPS LCD", self.fb.width, self.fb.height),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        for opt in [&self.rst, &self.backlight] {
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
                mosi: self.mosi,
                miso: self.miso,
                wp: None,
                hd: None,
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

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if let Some(cmd) = req.cmd {
            self.handle_command(cmd as u8);
        }
        let dc_high = ((req.gpio_levels >> self.dc) & 1) != 0;
        if !req.tx.is_empty() {
            if !dc_high && req.cmd.is_none() {
                for &b in &req.tx {
                    self.handle_command(b);
                }
            } else if matches!(self.cur_cmd, 0x2C | 0x3C) {
                self.write_pixels(&req.tx);
            } else {
                self.cmd_args.extend_from_slice(&req.tx);
                self.flush_args();
            }
        }

        if req.rx_len > 0 {
            let mut resp = vec![0u8; req.rx_len];
            // Answer RDDID (0x04) and RDDID4 (0xD3) for M5GFX board auto-detection!
            match self.cur_cmd {
                0x04 => {
                    let id = if self.variant_e {
                        [0x00, 0x00, 0x93, 0x42]
                    } else {
                        [0x00, 0xE3, 0x00, 0x00]
                    };
                    for (i, b) in resp.iter_mut().enumerate() {
                        *b = id.get(i).copied().unwrap_or(0);
                    }
                }
                0xD3 => {
                    let id = [0x00, 0x00, 0x93, 0x42];
                    for (i, b) in resp.iter_mut().enumerate() {
                        *b = id.get(i).copied().unwrap_or(0);
                    }
                }
                _ => {}
            }
            return Some(resp);
        }
        Some(Vec::new())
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
        if self.backlight.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.backlight_level = if high { 1.0 } else { 0.0 };
        }
    }

    fn on_virtual_pwm(
        &mut self,
        device: &str,
        pin: u8,
        duty_ratio: f32,
        _freq_hz: u32,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.backlight.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.backlight_level = duty_ratio.clamp(0.0, 1.0);
        }
    }

    fn framebuffer(&self) -> Option<&Framebuffer> {
        Some(&self.fb)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ili9342c".to_string(),
            category: "display".to_string(),
            state: json!({
                "width": self.fb.width,
                "height": self.fb.height,
                "display_on": self.display_on,
                "backlight": self.backlight_level,
                "inverted": self.inverted,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
