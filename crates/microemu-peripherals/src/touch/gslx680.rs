use super::TouchContact;
use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Silead GSLX680 Capacitive Touch Controller (0x40, used in EEGOREAD A4).
///
/// Supports the full host firmware upload handshake (`0xF0` page select, `0xE0`
/// reset/start, `0xB0` returning `0x5A5A5A5A` once firmware is loaded & started)
/// and coordinate reads at register `0x80` with inverse calibration matching
/// FreeInk's `InputManager::gslCalibrate`.
pub struct Gslx680 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    width: u16,
    height: u16,
    int: Option<PinRef>,
    rst: Option<PinRef>,
    reg_ptr: u8,
    page: u32,
    fw_writes: u32,
    running: bool,
    startup_ready_ns: u64,
    scan_counter: u32,
    f0_latch: u8,
    contacts: [TouchContact; 5],
}

impl Gslx680 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        width: u16,
        height: u16,
        int: Option<PinRef>,
        rst: Option<PinRef>,
    ) -> Self {
        Self {
            id,
            address,
            sda,
            scl,
            width,
            height,
            int,
            rst,
            reg_ptr: 0,
            page: 0,
            fw_writes: 0,
            running: true,
            startup_ready_ns: 0,
            scan_counter: 0,
            f0_latch: 0,
            contacts: [TouchContact::default(); 5],
        }
    }

    fn set_int(&self, active: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(pin)) = self.int {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: active,
                at_ns,
            });
        }
    }

    /// Inverse of FreeInk `gslCalibrate`:
    /// screenX = rawY * 551 / 680  -> rawY = screenX * 680 / 551
    /// screenY = (920 - rawX) * 767 / 920 -> rawX = 920 - screenY * 920 / 767
    fn screen_to_raw(&self, sx: u16, sy: u16) -> (u16, u16) {
        let max_x = self.width.saturating_sub(1).max(1) as u32;
        let max_y = self.height.saturating_sub(1).max(1) as u32;
        let raw_y = ((sx as u32).min(max_x) * 680 / max_x) as u16;
        let raw_x = 920u16.saturating_sub(((sy as u32).min(max_y) * 920 / max_y) as u16);
        (raw_x, raw_y)
    }

    fn build_touch_frame(&self) -> [u8; 24] {
        let mut frame = [0u8; 24];
        let active: Vec<TouchContact> =
            self.contacts.iter().copied().filter(|c| c.active).collect();
        frame[0] = active.len().min(5) as u8;
        for (i, c) in active.iter().take(5).enumerate() {
            let (rx, ry) = self.screen_to_raw(c.x, c.y);
            let off = 4 + i * 4;
            let fid = (c.id + 1) & 0x0F;
            frame[off] = (rx & 0xFF) as u8;
            frame[off + 1] = ((rx >> 8) as u8) & 0x0F;
            frame[off + 2] = (ry & 0xFF) as u8;
            frame[off + 3] = (fid << 4) | (((ry >> 8) as u8) & 0x0F);
        }
        frame
    }
}

impl Peripheral for Gslx680 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "gslx680".to_string(),
            category: "touch".to_string(),
            description: format!("GSLX680 Capacitive Touch ({}x{})", self.width, self.height),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(PinRef::Mcu(p)) = self.int {
            gpio.drive_pins.push(p);
        }
        if let Some(PinRef::Mcu(p)) = self.rst {
            gpio.watch_pins.push(p);
        }
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            gpio,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.contacts = [TouchContact::default(); 5];
        self.fw_writes = 0;
        self.running = true;
        self.scan_counter = 0;
        self.set_int(false, sim_time_ns, actions);
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let mut changed = false;
        for c in &mut self.contacts {
            if c.active
                && let Some(t) = c.release_at_ns
                && sim_time_ns >= t
            {
                c.active = false;
                c.release_at_ns = None;
                changed = true;
            }
        }
        if changed {
            let any = self.contacts.iter().any(|c| c.active);
            self.set_int(any, sim_time_ns, actions);
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            let payload = &req.write[1..];
            match self.reg_ptr {
                0xF0 if !payload.is_empty() => {
                    self.f0_latch = payload[0];
                    if payload.len() >= 4 {
                        self.page =
                            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    }
                }
                0xE0 if !payload.is_empty() => {
                    self.running = payload[0] == 0x00;
                    if self.running {
                        // Real GSLX680 DSP boots uploaded firmware in ~20 ms before 0xB0 == 0x5A5A5A5A
                        self.startup_ready_ns = req.sim_time_ns.saturating_add(20_000_000);
                    } else {
                        self.scan_counter = 0;
                    }
                }
                0x00..=0x7F if !payload.is_empty() => {
                    self.fw_writes = self.fw_writes.saturating_add(1);
                }
                _ => {}
            }
        }

        if req.read_len == 0 {
            return Some(Vec::new());
        }

        let mut out = vec![0u8; req.read_len];
        match self.reg_ptr {
            0xF0 => {
                out[0] = self.f0_latch;
            }
            0xB0 => {
                // Firmware status check register: 0x5A5A5A5A when started
                let val = if self.running && req.sim_time_ns >= self.startup_ready_ns {
                    0x5A
                } else {
                    0x00
                };
                out.fill(val);
            }
            0xB4 => {
                // Silead GSLX680 DSP scan counter (32-bit LE): advances once DSP is running
                if self.running && req.sim_time_ns >= self.startup_ready_ns {
                    let elapsed_ticks = ((req.sim_time_ns - self.startup_ready_ns) / 10_000_000)
                        .saturating_add(1) as u32;
                    self.scan_counter = self.scan_counter.saturating_add(1).max(elapsed_ticks);
                }
                let bytes = self.scan_counter.to_le_bytes();
                let n = out.len().min(bytes.len());
                out[..n].copy_from_slice(&bytes[..n]);
            }
            0x80 => {
                let frame = self.build_touch_frame();
                let n = out.len().min(frame.len());
                out[..n].copy_from_slice(&frame[..n]);
            }
            _ => {}
        }
        Some(out)
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        match cmd {
            HostCommand::TouchDown { x, y, id } | HostCommand::TouchMove { x, y, id } => {
                let slot = (id as usize).min(4);
                self.contacts[slot] = TouchContact {
                    id,
                    x: x.min(self.width),
                    y: y.min(self.height),
                    active: true,
                    release_at_ns: None,
                };
                self.set_int(true, sim_time_ns, actions);
            }
            HostCommand::TouchUp { id } => {
                let slot = (id as usize).min(4);
                self.contacts[slot].active = false;
                let any = self.contacts.iter().any(|c| c.active);
                self.set_int(any, sim_time_ns, actions);
            }
            HostCommand::TouchTap { x, y, duration_ms } => {
                self.contacts[0] = TouchContact {
                    id: 0,
                    x: x.min(self.width),
                    y: y.min(self.height),
                    active: true,
                    release_at_ns: Some(sim_time_ns + (duration_ms as u64) * 1_000_000),
                };
                self.set_int(true, sim_time_ns, actions);
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let pts: Vec<_> = self
            .contacts
            .iter()
            .filter(|c| c.active)
            .map(|c| json!({ "id": c.id, "x": c.x, "y": c.y }))
            .collect();
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "gslx680".to_string(),
            category: "touch".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "width": self.width,
                "height": self.height,
                "running": self.running,
                "fw_writes": self.fw_writes,
                "contacts": pts,
            }),
        }
    }
}
