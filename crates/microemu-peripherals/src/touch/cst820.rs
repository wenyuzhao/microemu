use super::TouchContact;
use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Hynitron CST820 / CST816S Capacitive Touch Controller (0x15, used in M5StopWatch).
pub struct Cst820 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    width: u16,
    height: u16,
    int: Option<PinRef>,
    rst: Option<PinRef>,
    reg_ptr: u8,
    contact: TouchContact,
    gesture: u8,
}

impl Cst820 {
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
            contact: TouchContact::default(),
            gesture: 0,
        }
    }

    fn set_int(&self, active: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(pin)) = self.int {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: !active,
                at_ns,
            });
        }
    }

    fn read_reg(&self, reg: u8) -> u8 {
        match reg {
            0x01 => self.gesture,
            0x02 => u8::from(self.contact.active),
            0x03 => {
                let evt = if self.contact.active { 0x80 } else { 0x40 };
                evt | (((self.contact.x >> 8) as u8) & 0x0F)
            }
            0x04 => (self.contact.x & 0xFF) as u8,
            0x05 => ((self.contact.y >> 8) as u8) & 0x0F,
            0x06 => (self.contact.y & 0xFF) as u8,
            0xA7 => 0xB7, // CST820 chip ID
            0xA8 => 0x01, // Project ID
            0xA9 => 0x01, // FW version
            _ => 0x00,
        }
    }
}

impl Peripheral for Cst820 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "cst820".to_string(),
            category: "touch".to_string(),
            description: format!("CST820 Capacitive Touch ({}x{})", self.width, self.height),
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
        self.contact = TouchContact::default();
        self.gesture = 0;
        self.set_int(false, sim_time_ns, actions);
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if self.contact.active {
            if let Some(t) = self.contact.release_at_ns {
                if sim_time_ns >= t {
                    self.contact.active = false;
                    self.contact.release_at_ns = None;
                    self.set_int(false, sim_time_ns, actions);
                }
            }
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.read_reg(self.reg_ptr.wrapping_add(i as u8)));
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
            HostCommand::TouchDown { x, y, .. } | HostCommand::TouchMove { x, y, .. } => {
                self.contact = TouchContact {
                    id: 0,
                    x: x.min(self.width),
                    y: y.min(self.height),
                    active: true,
                    release_at_ns: None,
                };
                self.set_int(true, sim_time_ns, actions);
            }
            HostCommand::TouchUp { .. } => {
                self.contact.active = false;
                self.set_int(false, sim_time_ns, actions);
            }
            HostCommand::TouchTap { x, y, duration_ms } => {
                self.contact = TouchContact {
                    id: 0,
                    x: x.min(self.width),
                    y: y.min(self.height),
                    active: true,
                    release_at_ns: Some(sim_time_ns + (duration_ms as u64) * 1_000_000),
                };
                self.gesture = 0x05; // single tap
                self.set_int(true, sim_time_ns, actions);
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let contacts = if self.contact.active {
            vec![json!({ "id": 0, "x": self.contact.x, "y": self.contact.y })]
        } else {
            vec![]
        };
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "cst820".to_string(),
            category: "touch".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "width": self.width,
                "height": self.height,
                "contacts": contacts,
            }),
        }
    }
}
