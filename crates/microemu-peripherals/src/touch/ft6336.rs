use super::TouchContact;
use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// FocalTech FT6336U / FT6336G (FT5x06 family) Capacitive Touch Controller (M5PaperMono, M5Stack-Chan).
pub struct Ft6336 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    width: u16,
    height: u16,
    int: Option<PinRef>,
    rst: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 256],
    contacts: [TouchContact; 2],
}

impl Ft6336 {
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
        let mut regs = [0u8; 256];
        regs[0xA3] = 0x64; // Chip ID (FT6336)
        regs[0xA6] = 0x02; // Firmware version
        regs[0xA8] = 0x11; // FocalTech vendor ID
        regs[0x9F] = 0x26; // Chip ID low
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
            regs,
            contacts: [TouchContact::default(); 2],
        }
    }

    fn set_int(&self, active: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(pin)) = self.int {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: !active, // active-low IRQ
                at_ns,
            });
        }
    }

    fn sync_touch_regs(&mut self) {
        let active: Vec<TouchContact> = self.contacts.iter().copied().filter(|c| c.active).collect();
        self.regs[0x00] = 0x00; // Device mode
        self.regs[0x01] = 0x00; // Gesture ID
        self.regs[0x02] = active.len() as u8;
        for slot in 0..2 {
            let base = 0x03 + slot * 6;
            if let Some(c) = active.get(slot) {
                let evt = 0x80u8; // Contact
                self.regs[base] = evt | (((c.x >> 8) as u8) & 0x0F);
                self.regs[base + 1] = (c.x & 0xFF) as u8;
                self.regs[base + 2] = ((c.id & 0x0F) << 4) | (((c.y >> 8) as u8) & 0x0F);
                self.regs[base + 3] = (c.y & 0xFF) as u8;
                self.regs[base + 4] = 0x20; // weight
                self.regs[base + 5] = 0x10; // area
            } else {
                self.regs[base..base + 6].fill(0xFF);
            }
        }
    }
}

impl Peripheral for Ft6336 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ft6336".to_string(),
            category: "touch".to_string(),
            description: format!("FT6336 Capacitive Touch ({}x{})", self.width, self.height),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        if let Some(PinRef::Mcu(p)) = self.int {
            gpio.drive_pins.push(p);
        }
        if let Some(ref p) = self.rst {
            match p {
                PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
            }
        }
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.contacts = [TouchContact::default(); 2];
        self.sync_touch_regs();
        self.set_int(false, sim_time_ns, actions);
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
            self.sync_touch_regs();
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
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = self.reg_ptr.wrapping_add(i as u8);
                if r >= 0x80 {
                    self.regs[r as usize] = b;
                }
            }
        }
        self.sync_touch_regs();
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = self.reg_ptr.wrapping_add(i as u8);
            out.push(self.regs[r as usize]);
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
                let slot = (id as usize).min(1);
                self.contacts[slot] = TouchContact {
                    id,
                    x: x.min(self.width),
                    y: y.min(self.height),
                    active: true,
                    release_at_ns: None,
                };
                self.sync_touch_regs();
                self.set_int(true, sim_time_ns, actions);
            }
            HostCommand::TouchUp { id } => {
                let slot = (id as usize).min(1);
                self.contacts[slot].active = false;
                self.sync_touch_regs();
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
                self.sync_touch_regs();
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
            kind: "ft6336".to_string(),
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
