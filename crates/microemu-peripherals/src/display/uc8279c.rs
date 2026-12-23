use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

const POWER_ON_NS: u64 = 100_000_000; // 100 ms charge-pump startup
const POWER_OFF_NS: u64 = 50_000_000; // 50 ms power-off
const DEFAULT_FULL_REFRESH_NS: u64 = 1_400_000_000; // 1.4 s default UC8279C full refresh

/// UC8279C SPI E-Paper Controller (768x552, used in EEGOREAD A4).
///
/// Computes exact physical refresh duration directly from the VCOM LUT (`0x20`)
/// frame counts and PLL frame rate (`0x30`), holds active-LOW `BUSY_N` for the
/// real refresh/power duration, and animates progressive EPD transitions.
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
    deep_sleep: bool,
    fb: Framebuffer,
    prev_rgb: Vec<u8>,
    target_rgb: Vec<u8>,
    dtm1: Vec<u8>,
    dtm2: Vec<u8>,
    dtm1_written_since_refresh: bool,
    dtm2_written_since_refresh: bool,
    lut_vcom: Vec<u8>,
    pll_reg: u8,
    cur_cmd: u8,
    cursor: usize,
    busy_active: bool,
    busy_start_ns: u64,
    busy_until_ns: u64,
    refresh_in_flight: bool,
    refresh_is_full: bool,
    last_anim_step: u8,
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
        let bytes = (width as usize).div_ceil(8) * (height as usize);
        let fb = Framebuffer::new(
            width,
            height,
            DisplayKind::EpdGray4,
            DisplayShape::RoundedRect,
        );
        let prev_rgb = fb.rgb.clone();
        let target_rgb = fb.rgb.clone();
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
            fb,
            prev_rgb,
            target_rgb,
            dtm1: vec![0xFF; bytes],
            dtm2: vec![0xFF; bytes],
            dtm1_written_since_refresh: false,
            dtm2_written_since_refresh: false,
            lut_vcom: Vec::new(),
            pll_reg: 0x0F, // ~100 Hz
            cur_cmd: 0,
            cursor: 0,
            busy_active: false,
            busy_start_ns: 0,
            busy_until_ns: 0,
            refresh_in_flight: false,
            refresh_is_full: true,
            last_anim_step: 255,
        }
    }

    fn start_busy(&mut self, start_ns: u64, duration_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.busy_active = true;
        self.busy_start_ns = start_ns;
        self.busy_until_ns = start_ns.saturating_add(duration_ns);
        self.fb.busy = true;
        self.fb.refresh_progress = 0.0;
        self.fb.last_refresh_duration_ns = duration_ns;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            // UC8279C BUSY_N is active-LOW
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: false,
                at_ns: start_ns,
            });
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: true,
                at_ns: self.busy_until_ns,
            });
        }
    }

    /// Compute real physical refresh duration from uploaded UC8279C LUT (`0x20`) and PLL (`0x30`).
    fn compute_refresh_duration_ns(&self) -> (u64, bool) {
        if self.lut_vcom.len() >= 7 {
            let mut total_frames: u64 = 0;
            for grp in self.lut_vcom.chunks(7) {
                if grp.len() < 6 {
                    break;
                }
                let repeat = (grp[0] as u64).max(1);
                let phases = (grp[1] & 0x3F) as u64
                    + (grp[2] & 0x3F) as u64
                    + (grp[3] & 0x3F) as u64
                    + (grp[4] & 0x3F) as u64;
                if phases > 0 {
                    total_frames += phases * repeat;
                }
            }
            if total_frames > 0 {
                // PLL 0x0F ~ 100 Hz (10 ms/frame), 0x3C ~ 50 Hz (20 ms/frame)
                let frame_ns: u64 = if self.pll_reg <= 0x1F {
                    10_000_000
                } else {
                    20_000_000
                };
                // Add ~80 ms gate/VCOM settle overhead
                let dur = (total_frames * frame_ns + 80_000_000).clamp(200_000_000, 3_500_000_000);
                return (dur, total_frames >= 55);
            }
        }
        (DEFAULT_FULL_REFRESH_NS, true)
    }

    fn decode_target_rgb(&mut self) {
        let rb = (self.fb.width as usize).div_ceil(8);
        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        let gray4 = self.dtm1_written_since_refresh && self.dtm2_written_since_refresh;
        for y in 0..h {
            for x in 0..w {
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
                let o = (y * w + x) * 3;
                self.target_rgb[o] = ((luma as u16) * 242 / 255) as u8;
                self.target_rgb[o + 1] = ((luma as u16) * 241 / 255) as u8;
                self.target_rgb[o + 2] = ((luma as u16) * 234 / 255) as u8;
            }
        }
        self.dtm1_written_since_refresh = false;
        self.dtm2_written_since_refresh = false;
    }

    fn advance_refresh_visual(&mut self, sim_time_ns: u64) {
        if !self.busy_active {
            return;
        }
        let span = self.busy_until_ns.saturating_sub(self.busy_start_ns).max(1);
        let elapsed = sim_time_ns.saturating_sub(self.busy_start_ns);
        let progress = (elapsed as f64 / span as f64).clamp(0.0, 1.0) as f32;
        self.fb.refresh_progress = progress;

        if sim_time_ns >= self.busy_until_ns {
            self.busy_active = false;
            self.fb.busy = false;
            self.fb.refresh_progress = 1.0;
            if self.refresh_in_flight {
                self.refresh_in_flight = false;
                self.fb.rgb.copy_from_slice(&self.target_rgb);
                self.fb.record_frame_at(sim_time_ns, span);
            }
            return;
        }

        if !self.refresh_in_flight {
            return;
        }
        let step = (progress * 8.0) as u8;
        if step == self.last_anim_step {
            return;
        }
        self.last_anim_step = step;
        if self.refresh_is_full && progress < 0.55 {
            let dark = progress < 0.30;
            let c = if dark {
                [0x20, 0x20, 0x1E]
            } else {
                [0xF2, 0xF1, 0xEA]
            };
            for px in self.fb.rgb.as_chunks_mut::<3>().0 {
                px.copy_from_slice(&c);
            }
        } else {
            let t = if self.refresh_is_full {
                ((progress - 0.55) / 0.45).clamp(0.0, 1.0)
            } else {
                progress
            };
            for ((dst, &prev), &tgt) in self
                .fb
                .rgb
                .iter_mut()
                .zip(self.prev_rgb.iter())
                .zip(self.target_rgb.iter())
            {
                *dst = ((prev as f32) * (1.0 - t) + (tgt as f32) * t) as u8;
            }
        }
        self.fb.generation += 1;
    }

    fn handle_command(&mut self, cmd: u8, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.cur_cmd = cmd;
        match cmd {
            0x10 | 0x13 => {
                self.cursor = 0;
            }
            0x20 => {
                self.lut_vcom.clear();
            }
            0x04 => {
                self.powered = true;
                self.deep_sleep = false;
                self.refresh_in_flight = false;
                self.start_busy(sim_time_ns, POWER_ON_NS, actions);
            }
            0x02 => {
                self.refresh_in_flight = false;
                self.start_busy(sim_time_ns, POWER_OFF_NS, actions);
            }
            0x12 => {
                self.prev_rgb.copy_from_slice(&self.fb.rgb);
                self.decode_target_rgb();
                let (dur_ns, is_full) = self.compute_refresh_duration_ns();
                self.refresh_in_flight = true;
                self.refresh_is_full = is_full;
                self.last_anim_step = 255;
                self.start_busy(sim_time_ns, dur_ns, actions);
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
        self.deep_sleep = false;
        self.busy_active = false;
        self.refresh_in_flight = false;
        self.fb.busy = false;
        self.fb.refresh_progress = 1.0;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: true, // idle
                at_ns: sim_time_ns,
            });
        }
    }

    fn tick(&mut self, sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.advance_refresh_visual(sim_time_ns);
    }

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        self.advance_refresh_visual(req.sim_time_ns);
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
                    0x20 => {
                        self.lut_vcom.extend_from_slice(&req.tx);
                    }
                    0x07 if req.tx[0] == 0xA5 => {
                        self.deep_sleep = true;
                    }
                    0x30 => {
                        self.pll_reg = req.tx[0];
                    }
                    _ => {}
                }
            }
        }
        if req.rx_len > 0 {
            let mut resp = vec![0u8; req.rx_len];
            match self.cur_cmd {
                0x70 => {
                    let ver = [0x01, 0x00, 0x02];
                    for (i, b) in resp.iter_mut().enumerate() {
                        *b = ver.get(i).copied().unwrap_or(0);
                    }
                }
                0x71 => {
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
                "deep_sleep": self.deep_sleep,
                "busy": self.busy_active,
                "refresh_progress": self.fb.refresh_progress,
                "last_refresh_ms": self.fb.last_refresh_duration_ns as f64 / 1_000_000.0,
                "measured_fps": self.fb.measured_fps,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
