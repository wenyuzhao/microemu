use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

const FRAME_PERIOD_60HZ_NS: u64 = 16_666_667; // 60 Hz IPS scanout
const WAKE_SETTLE_NS: u64 = 120_000_000; // 120 ms MIPI DCS SLPOUT / SWRESET

/// ILI9342C / ILI9342E SPI IPS LCD Controller (320x240, used in M5Stack-Chan / CoreS3).
///
/// Scans out GRAM -> visible LCD framebuffer on real 60 Hz boundaries with backlight
/// luminance scaling and 120 ms MIPI DCS sleep-out timing.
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
    sleep_in: bool,
    wake_ready_ns: u64,
    gram_rgb: Vec<u8>,
    gram_dirty: bool,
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
    last_vsync_ns: u64,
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
        let fb = Framebuffer::new(width, height, DisplayKind::LcdRgb, DisplayShape::Rect);
        let gram_rgb = fb.rgb.clone();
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
            sleep_in: false,
            wake_ready_ns: 0,
            gram_rgb,
            gram_dirty: false,
            fb,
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
            last_vsync_ns: 0,
        }
    }

    fn reset_state(&mut self, sim_time_ns: u64) {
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
        self.sleep_in = false;
        self.wake_ready_ns = sim_time_ns.saturating_add(WAKE_SETTLE_NS);
        self.odd.clear();
        self.gram_dirty = true;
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

    fn handle_command(&mut self, cmd: u8, sim_time_ns: u64) {
        self.flush_args();
        self.cur_cmd = cmd;
        self.cmd_args.clear();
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
            0x20 => {
                self.inverted = false;
                self.gram_dirty = true;
            }
            0x21 => {
                self.inverted = true;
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

        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        for chunk in buf[..usable].as_chunks::<2>().0 {
            let mut px = u16::from_be_bytes([chunk[0], chunk[1]]);
            if self.inverted {
                px ^= 0xFFFF;
            }
            let lx = self.x as usize;
            let ly = self.y as usize;
            if lx < w && ly < h {
                let o = (ly * w + lx) * 3;
                let r = (((px >> 11) & 0x1F) as u8) << 3;
                let g = (((px >> 5) & 0x3F) as u8) << 2;
                let b = ((px & 0x1F) as u8) << 3;
                self.gram_rgb[o] = r | (r >> 5);
                self.gram_rgb[o + 1] = g | (g >> 6);
                self.gram_rgb[o + 2] = b | (b >> 5);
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

    fn scanout(&mut self, sim_time_ns: u64) {
        if !self.gram_dirty {
            return;
        }
        let lit = self.display_on && !self.sleep_in && sim_time_ns >= self.wake_ready_ns;
        if !lit || self.backlight_level <= 0.01 {
            self.fb.rgb.fill(0);
        } else if self.backlight_level >= 0.99 {
            self.fb.rgb.copy_from_slice(&self.gram_rgb);
        } else {
            let bl = self.backlight_level;
            for (dst, &src) in self.fb.rgb.iter_mut().zip(self.gram_rgb.iter()) {
                *dst = ((src as f32) * bl) as u8;
            }
        }
        self.gram_dirty = false;
        self.fb.record_frame_at(sim_time_ns, FRAME_PERIOD_60HZ_NS);
    }
}

impl Peripheral for Ili9342c {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ili9342c".to_string(),
            category: "display".to_string(),
            description: format!(
                "ILI9342C {}x{} SPI IPS LCD (60 Hz)",
                self.fb.width, self.fb.height
            ),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        for p in [&self.rst, &self.backlight].into_iter().flatten() {
            match p {
                PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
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

    fn reset(&mut self, sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.reset_state(sim_time_ns);
        self.wake_ready_ns = sim_time_ns;
    }

    fn tick(&mut self, sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        if sim_time_ns.saturating_sub(self.last_vsync_ns) >= FRAME_PERIOD_60HZ_NS {
            self.last_vsync_ns = sim_time_ns;
            self.scanout(sim_time_ns);
        }
    }

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if let Some(cmd) = req.cmd {
            self.handle_command(cmd as u8, req.sim_time_ns);
        }
        let dc_high = ((req.gpio_levels >> self.dc) & 1) != 0;
        if !req.tx.is_empty() {
            if !dc_high && req.cmd.is_none() {
                for &b in &req.tx {
                    self.handle_command(b, req.sim_time_ns);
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
        sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.rst.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) && !high {
            self.reset_state(sim_time_ns);
        }
        if self.backlight.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.backlight_level = if high { 1.0 } else { 0.0 };
            self.gram_dirty = true;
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
            self.gram_dirty = true;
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
                "display_on": self.display_on && !self.sleep_in,
                "backlight": self.backlight_level,
                "inverted": self.inverted,
                "measured_fps": self.fb.measured_fps,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
