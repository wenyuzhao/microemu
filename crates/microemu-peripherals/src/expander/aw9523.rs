use microemu_core::{
    BusClaims, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction, PeripheralInfo,
    PeripheralSnapshot,
};
use serde_json::json;

/// Awinic AW9523B 16-pin I2C I/O Expander & LED Driver (0x58, ID=0x23 at reg 0x10, used in CoreS3 / M5Stack-Chan).
pub struct Aw9523 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 128],
    last_out: u16,
}

impl Aw9523 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8) -> Self {
        let mut regs = [0u8; 128];
        regs[0x10] = 0x23; // AW9523B chip ID
        regs[0x12] = 0xFF; // P0 GPIO mode
        regs[0x13] = 0xFF; // P1 GPIO mode
        Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0,
            regs,
            last_out: 0,
        }
    }

    fn emit_gpio_changes(&mut self, actions: &mut Vec<PeripheralAction>) {
        let out = u16::from_le_bytes([self.regs[0x02], self.regs[0x03]]);
        let diff = out ^ self.last_out;
        for pin in 0..16u8 {
            if (diff & (1 << pin)) != 0 {
                actions.push(PeripheralAction::VirtualPinChanged {
                    device: self.id.clone(),
                    pin,
                    high: (out & (1 << pin)) != 0,
                });
            }
        }
        self.last_out = out;
        self.regs[0x00] = self.regs[0x02];
        self.regs[0x01] = self.regs[0x03];
    }
}

impl Peripheral for Aw9523 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "aw9523".to_string(),
            category: "expander".to_string(),
            description: format!("AW9523B 16-pin I/O Expander (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            ..Default::default()
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = (self.reg_ptr as usize + i) & 0x7F;
                match r {
                    0x00 | 0x01 | 0x10 => {} // read-only
                    0x02 | 0x03 => {
                        self.regs[r] = b;
                        self.emit_gpio_changes(actions);
                    }
                    0x20..=0x2F => {
                        self.regs[r] = b;
                        // LED dimming register -> emit virtual PWM on matching pin
                        let pin = match r {
                            0x20..=0x23 => (r - 0x20 + 8) as u8,
                            0x24..=0x2B => (r - 0x24) as u8,
                            _ => (r - 0x2C + 12) as u8,
                        };
                        actions.push(PeripheralAction::VirtualPwmChanged {
                            device: self.id.clone(),
                            pin,
                            duty_ratio: b as f32 / 255.0,
                            freq_hz: 1000,
                        });
                    }
                    0x7F if b == 0x00 => {
                        // Software reset
                        self.regs[0x02] = 0;
                        self.regs[0x03] = 0;
                        self.emit_gpio_changes(actions);
                    }
                    _ => self.regs[r] = b,
                }
            }
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x7F;
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "aw9523".to_string(),
            category: "expander".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "chip_id": "0x23",
                "port0_out": format!("0x{:02X}", self.regs[0x02]),
                "port1_out": format!("0x{:02X}", self.regs[0x03]),
            }),
        }
    }
}
