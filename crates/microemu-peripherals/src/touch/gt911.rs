use super::TouchContact;
use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Goodix GT911 Capacitive Touch Controller (16-bit I2C register addressing, M5PaperS3).
pub struct Gt911 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    width: u16,
    height: u16,
    int: Option<PinRef>,
    rst: Option<PinRef>,
    reg_ptr: u16,
    contacts: [TouchContact; 5],
    buffer_ready: bool,
}

impl Gt911 {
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
            contacts: [TouchContact::default(); 5],
            buffer_ready: false,
        }
    }

    fn pulse_int(&self, active: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(pin)) = self.int {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: !active,
                at_ns,
            });
        }
    }

    fn active_contacts(&self) -> Vec<TouchContact> {
        self.contacts.iter().copied().filter(|c| c.active).collect()
    }

    fn read_reg(&self, addr: u16) -> u8 {
        match addr {
            // Product ID: "911\0"
            0x8140 => b'9',
            0x8141 => b'1',
            0x8142 => b'1',
            0x8143 => 0x00,
            // Firmware version 0x1060
            0x8144 => 0x60,
            0x8145 => 0x10,
            // Resolution
            0x8146 => (self.width & 0xFF) as u8,
            0x8147 => (self.width >> 8) as u8,
            0x8148 => (self.height & 0xFF) as u8,
            0x8149 => (self.height >> 8) as u8,
            0x814A => 0x00, // vendor id
            0x814E => {
                let active = self.active_contacts();
                let count = active.len().min(5) as u8;
                if self.buffer_ready || count > 0 {
                    0x80 | count
                } else {
                    0x00
                }
            }
            0x814F..=0x8176 => {
                let off = (addr - 0x814F) as usize;
                let slot = off / 8;
                let field = off % 8;
                let active = self.active_contacts();
                if let Some(c) = active.get(slot) {
                    match field {
                        0 => c.id,
                        1 => (c.x & 0xFF) as u8,
                        2 => (c.x >> 8) as u8,
                        3 => (c.y & 0xFF) as u8,
                        4 => (c.y >> 8) as u8,
                        5 => 0x20, // area low
                        6 => 0x00, // area high
                        _ => 0x00,
                    }
                } else {
                    0x00
                }
            }
            // Config version & max X/Y
            0x8047 => 0x41,
            0x8048 => (self.width & 0xFF) as u8,
            0x8049 => (self.width >> 8) as u8,
            0x804A => (self.height & 0xFF) as u8,
            0x804B => (self.height >> 8) as u8,
            0x804C => 0x05,
            _ => 0x00,
        }
    }
}

impl Peripheral for Gt911 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "gt911".to_string(),
            category: "touch".to_string(),
            description: format!("GT911 Capacitive Touch ({}x{})", self.width, self.height),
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
        self.buffer_ready = false;
        self.pulse_int(false, sim_time_ns, actions);
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let mut changed = false;
        for c in &mut self.contacts {
            if c.active {
                if let Some(t) = c.release_at_ns {
                    if sim_time_ns >= t {
                        c.active = false;
                        c.release_at_ns = None;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.buffer_ready = true;
            self.pulse_int(false, sim_time_ns, actions);
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if req.write.len() >= 2 {
            self.reg_ptr = u16::from_be_bytes([req.write[0], req.write[1]]);
            if req.write.len() > 2 && self.reg_ptr == 0x814E && req.write[2] == 0 {
                self.buffer_ready = false;
                if self.active_contacts().is_empty() {
                    self.pulse_int(false, req.sim_time_ns, actions);
                }
            }
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.read_reg(self.reg_ptr.wrapping_add(i as u16)));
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
                self.buffer_ready = true;
                self.pulse_int(true, sim_time_ns, actions);
            }
            HostCommand::TouchUp { id } => {
                let slot = (id as usize).min(4);
                self.contacts[slot].active = false;
                self.buffer_ready = true;
                self.pulse_int(false, sim_time_ns, actions);
            }
            HostCommand::TouchTap { x, y, duration_ms } => {
                self.contacts[0] = TouchContact {
                    id: 0,
                    x: x.min(self.width),
                    y: y.min(self.height),
                    active: true,
                    release_at_ns: Some(sim_time_ns + (duration_ms as u64) * 1_000_000),
                };
                self.buffer_ready = true;
                self.pulse_int(true, sim_time_ns, actions);
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let pts: Vec<_> = self
            .active_contacts()
            .into_iter()
            .map(|c| json!({ "id": c.id, "x": c.x, "y": c.y }))
            .collect();
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "gt911".to_string(),
            category: "touch".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "width": self.width,
                "height": self.height,
                "contacts": pts,
            }),
        }
    }
}
