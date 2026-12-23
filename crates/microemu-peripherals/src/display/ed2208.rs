use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, Spectra6Color, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

const POWER_ON_NS: u64 = 200_000_000; // 200 ms charge-pump bring-up
const POWER_OFF_NS: u64 = 100_000_000; // 100 ms power-down sequence
const SPECTRA6_REFRESH_NS: u64 = 15_000_000_000; // 15.0 s real E Ink Spectra 6 (EL040EF1) full color refresh

/// ED2208 / EL040EF1 E Ink Spectra 6 6-color SPI EPD controller (400x600, used in M5PaperColor).
///
/// Models real Spectra 6 electrophoretic timing:
/// - 200 ms `POWER_ON` (`0x04`), 15.0 s full 6-color refresh (`0x12` / `0x17 0xA5|0xA7`), 100 ms `POWER_OFF` (`0x02`).
/// - Active-LOW `BUSY_N` remains LOW throughout the full 15 s refresh sequence.
/// - Progressive multi-phase pigment flash/separation animation before settling into the 6-color image.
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
    sleep_after_refresh: bool,
    fb: Framebuffer,
    target_rgb: Vec<u8>,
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
    busy_start_ns: u64,
    busy_until_ns: u64,
    refresh_in_flight: bool,
    last_anim_step: u8,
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
        let bytes = ((width as usize) * (height as usize)).div_ceil(2);
        let fb = Framebuffer::new(width, height, DisplayKind::EpdSpectra6, DisplayShape::Rect);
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
            sleep_after_refresh: false,
            fb,
            target_rgb,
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
            busy_start_ns: 0,
            busy_until_ns: 0,
            refresh_in_flight: false,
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
            // ED2208 BUSY_N is active-LOW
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

    fn write_pixel_byte(&mut self, b: u8) {
        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        if self.partial_mode && self.win_w > 0 && self.win_h > 0 {
            let row_bytes = (self.win_w as usize).div_ceil(2);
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

    fn decode_target_rgb(&mut self) {
        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        for y in 0..h {
            for x in (0..w).step_by(2) {
                let idx = (y * w + x) / 2;
                let b = self.ram[idx];
                let c0 = Spectra6Color::from_nibble(b >> 4).to_rgb();
                let c1 = Spectra6Color::from_nibble(b & 0x0F).to_rgb();
                let o0 = (y * w + x) * 3;
                self.target_rgb[o0..o0 + 3].copy_from_slice(&c0);
                if x + 1 < w {
                    let o1 = (y * w + x + 1) * 3;
                    self.target_rgb[o1..o1 + 3].copy_from_slice(&c1);
                }
            }
        }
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
                if self.sleep_after_refresh {
                    self.deep_sleep = true;
                    self.sleep_after_refresh = false;
                }
            }
            return;
        }

        if !self.refresh_in_flight {
            return;
        }
        let step = (progress * 12.0) as u8;
        if step == self.last_anim_step {
            return;
        }
        self.last_anim_step = step;

        // Real Spectra 6 refreshes visibly flash across pigment states (dark -> white -> yellow/red -> settle)
        let phase_color = match step {
            0 | 2 => Some([0x18, 0x18, 0x18]),     // dark reset pulse
            1 | 3 | 5 => Some([0xF2, 0xF1, 0xEC]), // white clear pulse
            4 => Some([0xE8, 0xD0, 0x48]),         // yellow pigment agitation
            6 => Some([0xC0, 0x40, 0x38]),         // red pigment agitation
            _ => None,                             // progressive settle into final Spectra 6 image
        };
        if let Some(c) = phase_color {
            for px in self.fb.rgb.as_chunks_mut::<3>().0 {
                px.copy_from_slice(&c);
            }
        } else {
            let t = ((progress - 0.58) / 0.42).clamp(0.0, 1.0);
            for (dst, &tgt) in self.fb.rgb.iter_mut().zip(self.target_rgb.iter()) {
                *dst = (242.0 * (1.0 - t) + (tgt as f32) * t) as u8;
            }
        }
        self.fb.generation += 1;
    }

    fn trigger_refresh(
        &mut self,
        sim_time_ns: u64,
        total_ns: u64,
        sleep_after: bool,
        actions: &mut Vec<PeripheralAction>,
    ) {
        self.decode_target_rgb();
        self.refresh_in_flight = true;
        self.sleep_after_refresh = sleep_after;
        self.last_anim_step = 255;
        self.start_busy(sim_time_ns, total_ns, actions);
    }

    fn apply_args(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let a = &self.cmd_args;
        match self.cur_cmd {
            0x07 if !a.is_empty() && a[0] == 0xA5 => {
                self.deep_sleep = true;
            }
            0x17 if !a.is_empty() && (a[0] == 0xA5 || a[0] == 0xA7) => {
                // AUTO: POWER_ON + DISPLAY_REFRESH + POWER_OFF [+ DEEP_SLEEP]
                let sleep_after = a[0] == 0xA7;
                self.trigger_refresh(
                    sim_time_ns,
                    POWER_ON_NS + SPECTRA6_REFRESH_NS + POWER_OFF_NS,
                    sleep_after,
                    actions,
                );
            }
            0x83 if a.len() >= 9 => {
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
            0x02 => {
                // POWER_OFF: firmwares (e.g. M5PaperColor) may pipeline 0x02 right after 0x12
                // while waiting for BUSY_N at the end; real ED2208 completes the in-flight
                // refresh before powering down rather than aborting it.
                if !self.refresh_in_flight {
                    self.start_busy(sim_time_ns, POWER_OFF_NS, actions);
                }
            }
            0x04 => {
                // POWER_ON
                self.deep_sleep = false;
                self.refresh_in_flight = false;
                self.start_busy(sim_time_ns, POWER_ON_NS, actions);
            }
            0x10 => {
                self.cursor_byte = 0;
            }
            0x12 => {
                self.trigger_refresh(sim_time_ns, SPECTRA6_REFRESH_NS, false, actions);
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
                "refresh_progress": self.fb.refresh_progress,
                "last_refresh_ms": self.fb.last_refresh_duration_ns as f64 / 1_000_000.0,
                "measured_fps": self.fb.measured_fps,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
