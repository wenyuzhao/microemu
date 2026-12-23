use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;

const SWRESET_NS: u64 = 10_000_000; // 10 ms real SSD1677 SW reset BUSY
const OTP_FULL_REFRESH_NS: u64 = 1_200_000_000; // 1.2 s real 3.97" 4-gray full refresh
const OTP_PARTIAL_REFRESH_NS: u64 = 350_000_000; // 350 ms real fast/partial refresh

/// SSD1677 SPI E-Paper Controller (800x480 4-level grayscale, used in M5PaperMono).
///
/// Simulates real physical EPD timing:
/// - Computes exact refresh duration from uploaded 105-byte LUT (`0x32`) frame counts & frame rate,
///   or uses datasheet OTP durations (1,200 ms full / 350 ms partial).
/// - Holds active-HIGH `BUSY` for the real physical refresh / reset duration.
/// - Renders progressive e-ink flash-and-settle transitions over `sim_time_ns`.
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
    prev_rgb: Vec<u8>,
    target_rgb: Vec<u8>,
    ram_bw: Vec<u8>,
    ram_red: Vec<u8>,
    lut: Vec<u8>,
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
    disp_ctrl2: u8,
    deep_sleep: bool,
    busy_active: bool,
    busy_start_ns: u64,
    busy_until_ns: u64,
    refresh_in_flight: bool,
    refresh_is_full: bool,
    last_anim_step: u8,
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
        let bytes = (width as usize).div_ceil(8) * (height as usize);
        let fb = Framebuffer::new(width, height, DisplayKind::EpdGray4, DisplayShape::Rect);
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
            fb,
            prev_rgb,
            target_rgb,
            ram_bw: vec![0xFF; bytes],
            ram_red: vec![0xFF; bytes],
            lut: Vec::new(),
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
            disp_ctrl2: 0xF7,
            deep_sleep: false,
            busy_active: false,
            busy_start_ns: 0,
            busy_until_ns: 0,
            refresh_in_flight: false,
            refresh_is_full: true,
            last_anim_step: 255,
        }
    }

    fn row_bytes(&self) -> usize {
        (self.fb.width as usize).div_ceil(8)
    }

    fn soft_reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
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
        self.refresh_in_flight = false;
        self.start_busy(sim_time_ns, SWRESET_NS, actions);
    }

    fn start_busy(&mut self, start_ns: u64, duration_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.busy_active = true;
        self.busy_start_ns = start_ns;
        self.busy_until_ns = start_ns.saturating_add(duration_ns);
        self.fb.busy = true;
        self.fb.refresh_progress = 0.0;
        self.fb.last_refresh_duration_ns = duration_ns;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: true,
                at_ns: start_ns,
            });
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: false,
                at_ns: self.busy_until_ns,
            });
        }
    }

    /// Derive real physical refresh duration from uploaded 105-byte SSD1677 LUT (`0x32`).
    fn compute_refresh_duration_ns(&self) -> (u64, bool) {
        // If CTRL2 loads OTP LUT (bit 4 or bit 5) or no custom LUT was uploaded:
        let bypass_red = (self.disp_ctrl1 & 0x40) != 0;
        if self.lut.len() >= 100 && (self.disp_ctrl2 & 0x30) == 0 {
            let mut total_frames: u64 = 0;
            for g in 0..10 {
                let base = 50 + g * 5;
                let tp_sum = self.lut[base] as u64
                    + self.lut[base + 1] as u64
                    + self.lut[base + 2] as u64
                    + self.lut[base + 3] as u64;
                let rp = self.lut[base + 4] as u64 + 1;
                total_frames += tp_sum * rp;
            }
            if total_frames > 0 {
                // Bytes 100..105 encode frame rate (~50Hz..100Hz; 0x8F ~ 100Hz, 0x22 ~ 50Hz)
                let fr_code = self.lut.get(100).copied().unwrap_or(0x8F);
                let frame_ns: u64 = if fr_code >= 0x80 {
                    10_000_000 // ~100 Hz (10 ms/frame)
                } else {
                    16_666_667 // ~60 Hz (16.7 ms/frame)
                };
                let dur = (total_frames * frame_ns).clamp(120_000_000, 3_000_000_000);
                return (dur, total_frames >= 60);
            }
        }
        if bypass_red {
            (OTP_PARTIAL_REFRESH_NS, false)
        } else {
            (OTP_FULL_REFRESH_NS, true)
        }
    }

    fn write_ram_byte(&mut self, is_red: bool, byte: u8) {
        let x_inc = (self.data_entry & 0x01) != 0;
        let y_inc = (self.data_entry & 0x02) != 0;
        let am_y = (self.data_entry & 0x04) != 0;
        let rb = self.row_bytes();
        let x_byte = (self.x_cnt as usize) / 8;
        let y = self.y_cnt as usize;
        if y < self.fb.height as usize && x_byte < rb {
            let idx = y * rb + x_byte;
            // In X-decrement mode (ID0=0), SSD1677 maps MSB..LSB across decreasing X.
            let stored = if x_inc { byte } else { byte.reverse_bits() };
            if is_red {
                self.ram_red[idx] = stored;
            } else {
                self.ram_bw[idx] = stored;
            }
        }
        if !am_y {
            if self.step_x(x_inc) {
                self.step_y(y_inc);
            }
        } else if self.step_y(y_inc) {
            self.step_x(x_inc);
        }
    }

    fn step_x(&mut self, x_inc: bool) -> bool {
        let lo = self.x_start.min(self.x_end);
        let hi = self.x_start.max(self.x_end);
        if x_inc {
            if self.x_cnt + 8 <= hi {
                self.x_cnt += 8;
                false
            } else {
                self.x_cnt = lo;
                true
            }
        } else if self.x_cnt >= lo + 8 {
            self.x_cnt -= 8;
            false
        } else {
            self.x_cnt = hi;
            true
        }
    }

    fn step_y(&mut self, y_inc: bool) -> bool {
        let lo = self.y_start.min(self.y_end);
        let hi = self.y_start.max(self.y_end);
        if y_inc {
            if self.y_cnt < hi {
                self.y_cnt += 1;
                false
            } else {
                self.y_cnt = lo;
                true
            }
        } else if self.y_cnt > lo {
            self.y_cnt -= 1;
            false
        } else {
            self.y_cnt = hi;
            true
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
            0x22 if !a.is_empty() => {
                self.disp_ctrl2 = a[0];
            }
            0x32 => {
                self.lut = a.clone();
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

    fn decode_target_rgb(&mut self) {
        let rb = self.row_bytes();
        let bypass_red = (self.disp_ctrl1 & 0x40) != 0;
        let w = self.fb.width as usize;
        let h = self.fb.height as usize;
        for y in 0..h {
            for x in 0..w {
                let idx = y * rb + (x / 8);
                let bit = 7 - (x & 7);
                let bw = (self.ram_bw[idx] >> bit) & 1;
                let red = (self.ram_red[idx] >> bit) & 1;
                let luma = if bypass_red {
                    if bw != 0 { 0xFF } else { 0x00 }
                } else {
                    match (red << 1) | bw {
                        0 => 0x10,
                        1 => 0x60,
                        2 => 0xB0,
                        _ => 0xFF,
                    }
                };
                let o = (y * w + x) * 3;
                self.target_rgb[o] = ((luma as u16) * 242 / 255) as u8;
                self.target_rgb[o + 1] = ((luma as u16) * 241 / 255) as u8;
                self.target_rgb[o + 2] = ((luma as u16) * 234 / 255) as u8;
            }
        }
    }

    /// Update visible pixels during an active e-ink refresh (clear flash -> settle).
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

        if self.refresh_is_full {
            // Full EPD waveform: 0..25% invert flash, 25..50% dark clear, 50..70% white clear, 70..100% settle to target
            if progress < 0.25 {
                for (dst, &src) in self.fb.rgb.iter_mut().zip(self.prev_rgb.iter()) {
                    *dst = 245u8.saturating_sub(src);
                }
            } else if progress < 0.48 {
                for dst in self.fb.rgb.as_chunks_mut::<3>().0 {
                    dst[0] = 0x20;
                    dst[1] = 0x20;
                    dst[2] = 0x1E;
                }
            } else if progress < 0.70 {
                for dst in self.fb.rgb.as_chunks_mut::<3>().0 {
                    dst[0] = 0xF2;
                    dst[1] = 0xF1;
                    dst[2] = 0xEA;
                }
            } else {
                let t = ((progress - 0.70) / 0.30).clamp(0.0, 1.0);
                for (dst, &tgt) in self.fb.rgb.iter_mut().zip(self.target_rgb.iter()) {
                    *dst = (242.0 * (1.0 - t) + (tgt as f32) * t) as u8;
                }
            }
        } else {
            // Fast/partial refresh: direct blend from prev -> target without full flash
            for ((dst, &prev), &tgt) in self
                .fb
                .rgb
                .iter_mut()
                .zip(self.prev_rgb.iter())
                .zip(self.target_rgb.iter())
            {
                *dst = ((prev as f32) * (1.0 - progress) + (tgt as f32) * progress) as u8;
            }
        }
        self.fb.generation += 1;
    }

    fn handle_command(&mut self, cmd: u8, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.apply_cmd_args();
        self.cur_cmd = cmd;
        self.cmd_args.clear();
        match cmd {
            0x12 => self.soft_reset(sim_time_ns, actions),
            0x20 => {
                // Master Activation -> begin physical refresh sequence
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

impl Peripheral for Ssd1677 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ssd1677".to_string(),
            category: "display".to_string(),
            description: format!(
                "SSD1677 {}x{} 4-gray SPI E-Paper",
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
        if let Some(ref p) = self.power {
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
        self.busy_active = false;
        self.fb.busy = false;
        self.fb.refresh_progress = 1.0;
        self.refresh_in_flight = false;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: false,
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
            self.soft_reset(sim_time_ns, actions);
        }
        if self.power == Some(PinRef::Mcu(pin)) {
            self.powered = high;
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
            self.soft_reset(sim_time_ns, actions);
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
                "refresh_progress": self.fb.refresh_progress,
                "last_refresh_ms": self.fb.last_refresh_duration_ns as f64 / 1_000_000.0,
                "measured_fps": self.fb.measured_fps,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
