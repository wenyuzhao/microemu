use microemu_core::{
    BusClaims, DisplayKind, DisplayShape, Framebuffer, GpioClaimSpec, HostCommand, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// ED047TC1 4.7" 960x540 16-level Grayscale 8-bit Parallel E-Paper Panel (M5PaperS3).
///
/// Tracks the raw gate/source driver signals (PWR, OE, SPV, CKV, SPH, LE, CL) and
/// decodes 2-bit-per-pixel (4 pixels/byte) source-driver waveform rows with real
/// frame-pass timing and 16-level electrostatic ink charge accumulation.
pub struct Ed047tc1 {
    id: String,
    data_pins: [u8; 8],
    pwr: PinRef,
    spv: PinRef,
    ckv: PinRef,
    sph: PinRef,
    oe: PinRef,
    le: PinRef,
    cl: PinRef,
    fb: Framebuffer,
    ink_levels: Vec<u8>,
    pwr_on: bool,
    pwr_on_ns: u64,
    oe_high: bool,
    spv_high: bool,
    ckv_high: bool,
    le_high: bool,
    cl_high: bool,
    data_bus: u8,
    current_row: usize,
    current_col_byte: usize,
    row_latch: Vec<u8>,
    frame_passes: u64,
    frame_start_ns: u64,
}

impl Ed047tc1 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        width: u32,
        height: u32,
        data_pins: [u8; 8],
        pwr: PinRef,
        spv: PinRef,
        ckv: PinRef,
        sph: PinRef,
        oe: PinRef,
        le: PinRef,
        cl: PinRef,
    ) -> Self {
        let pixels = (width as usize) * (height as usize);
        let row_bytes = (width as usize).div_ceil(4);
        Self {
            id,
            data_pins,
            pwr,
            spv,
            ckv,
            sph,
            oe,
            le,
            cl,
            fb: Framebuffer::new(width, height, DisplayKind::EpdGray16, DisplayShape::Rect),
            ink_levels: vec![0xFF; pixels],
            pwr_on: false,
            pwr_on_ns: 0,
            oe_high: false,
            spv_high: true,
            ckv_high: false,
            le_high: false,
            cl_high: false,
            data_bus: 0,
            current_row: 0,
            current_col_byte: 0,
            row_latch: vec![0u8; row_bytes],
            frame_passes: 0,
            frame_start_ns: 0,
        }
    }

    fn apply_row_pulse(&mut self, row: usize) {
        if row >= self.fb.height as usize {
            return;
        }
        let w = self.fb.width as usize;
        let step: u8 = 17; // 15 steps -> 16 grayscale levels
        for (byte_idx, &b) in self.row_latch.iter().enumerate() {
            for sub in 0..4 {
                let x = byte_idx * 4 + sub;
                if x >= w {
                    break;
                }
                let code = (b >> (6 - sub * 2)) & 0x03;
                let idx = row * w + x;
                match code {
                    0b01 => self.ink_levels[idx] = self.ink_levels[idx].saturating_sub(step),
                    0b10 => self.ink_levels[idx] = self.ink_levels[idx].saturating_add(step),
                    _ => {}
                }
                self.fb
                    .set_pixel_gray(x as u32, row as u32, self.ink_levels[idx]);
            }
        }
    }

    fn flush_frame(&mut self, sim_time_ns: u64) {
        self.frame_passes += 1;
        let dur = sim_time_ns.saturating_sub(self.frame_start_ns);
        self.fb.record_frame_at(sim_time_ns, dur);
        self.frame_start_ns = sim_time_ns;
    }
}

impl Peripheral for Ed047tc1 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ed047tc1".to_string(),
            category: "display".to_string(),
            description: format!(
                "ED047TC1 {}x{} 16-gray 8-bit Parallel E-Paper",
                self.fb.width, self.fb.height
            ),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        for pin in [
            &self.pwr, &self.spv, &self.ckv, &self.sph, &self.oe, &self.le, &self.cl,
        ] {
            if let PinRef::Mcu(p) = pin {
                gpio.watch_pins.push(*p);
            }
        }
        for &p in &self.data_pins {
            gpio.watch_pins.push(p);
        }
        BusClaims {
            gpio,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.pwr_on = false;
        self.oe_high = false;
        self.current_row = 0;
        self.current_col_byte = 0;
        self.frame_start_ns = sim_time_ns;
        self.fb.busy = false;
    }

    fn on_gpio(
        &mut self,
        pin: u8,
        high: bool,
        sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.pwr == PinRef::Mcu(pin) {
            if !self.pwr_on && high {
                self.pwr_on_ns = sim_time_ns;
                self.frame_start_ns = sim_time_ns;
                self.fb.busy = true;
            } else if self.pwr_on && !high {
                self.fb.busy = false;
                self.flush_frame(sim_time_ns);
            }
            self.pwr_on = high;
        } else if self.oe == PinRef::Mcu(pin) {
            self.oe_high = high;
        } else if self.spv == PinRef::Mcu(pin) {
            if self.spv_high && !high {
                self.current_row = 0;
            }
            self.spv_high = high;
        } else if self.ckv == PinRef::Mcu(pin) {
            if !self.ckv_high && high && self.pwr_on {
                self.apply_row_pulse(self.current_row);
                self.current_row += 1;
                if self.current_row >= self.fb.height as usize {
                    self.flush_frame(sim_time_ns);
                    self.current_row = 0;
                }
            }
            self.ckv_high = high;
        } else if self.sph == PinRef::Mcu(pin) {
            if !high {
                self.current_col_byte = 0;
            }
        } else if self.le == PinRef::Mcu(pin) {
            if !self.le_high && high {
                self.current_col_byte = 0;
            }
            self.le_high = high;
        } else if self.cl == PinRef::Mcu(pin) {
            if !self.cl_high && high && self.pwr_on && self.current_col_byte < self.row_latch.len()
            {
                self.row_latch[self.current_col_byte] = self.data_bus;
                self.current_col_byte += 1;
            }
            self.cl_high = high;
        } else if let Some(bit_idx) = self.data_pins.iter().position(|&p| p == pin) {
            if high {
                self.data_bus |= 1 << bit_idx;
            } else {
                self.data_bus &= !(1 << bit_idx);
            }
        }
    }

    fn on_parallel_write(
        &mut self,
        data: &[u8],
        sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        for &b in data {
            if self.current_col_byte < self.row_latch.len() {
                self.row_latch[self.current_col_byte] = b;
            }
            self.current_col_byte += 1;
            if self.current_col_byte >= self.row_latch.len() {
                self.apply_row_pulse(self.current_row);
                self.current_col_byte = 0;
                self.current_row += 1;
                if self.current_row >= self.fb.height as usize {
                    self.flush_frame(sim_time_ns);
                    self.current_row = 0;
                }
            }
        }
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::Custom { action, .. } = cmd
            && action == "clear"
        {
            self.ink_levels.fill(0xFF);
            self.fb.clear(0xF2, 0xF1, 0xEA);
        }
    }

    fn framebuffer(&self) -> Option<&Framebuffer> {
        Some(&self.fb)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ed047tc1".to_string(),
            category: "display".to_string(),
            state: json!({
                "width": self.fb.width,
                "height": self.fb.height,
                "data_pins": self.data_pins,
                "pwr_on": self.pwr_on,
                "oe": self.oe_high,
                "current_row": self.current_row,
                "frame_passes": self.frame_passes,
                "measured_fps": self.fb.measured_fps,
                "last_refresh_ms": self.fb.last_refresh_duration_ns as f64 / 1_000_000.0,
                "refresh_count": self.fb.refresh_count,
                "generation": self.fb.generation,
            }),
        }
    }
}
