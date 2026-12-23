use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// Lite-On LTR-553ALS-WA Ambient Light & Proximity Sensor (0x23, Part ID 0x92, M5Stack-Chan).
pub struct Ltr553 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 256],
    lux: f32,
    proximity: u16,
}

impl Ltr553 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, lux: f32, proximity: u16) -> Self {
        let mut regs = [0u8; 256];
        regs[0x86] = 0x92; // PART_ID (LTR-553)
        regs[0x87] = 0x05; // MANUFAC_ID (Lite-On)
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0x86,
            regs,
            lux,
            proximity,
        };
        s.sync_regs();
        s
    }

    fn sync_regs(&mut self) {
        let ch0 = (self.lux.clamp(0.0, 65535.0)) as u16;
        let ch1 = (self.lux * 0.35).clamp(0.0, 65535.0) as u16;
        self.regs[0x88] = (ch1 & 0xFF) as u8;
        self.regs[0x89] = (ch1 >> 8) as u8;
        self.regs[0x8A] = (ch0 & 0xFF) as u8;
        self.regs[0x8B] = (ch0 >> 8) as u8;
        self.regs[0x8C] = 0x05; // ALS + PS new data ready
        let ps = self.proximity & 0x07FF;
        self.regs[0x8D] = (ps & 0xFF) as u8;
        self.regs[0x8E] = (ps >> 8) as u8;
    }
}

impl Peripheral for Ltr553 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ltr553".to_string(),
            category: "sensor".to_string(),
            description: format!(
                "LTR-553ALS Light & Proximity Sensor (0x{:02X})",
                self.address
            ),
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
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = self.reg_ptr.wrapping_add(i as u8);
                if !matches!(r, 0x86..=0x8E) {
                    self.regs[r as usize] = b;
                }
            }
        }
        self.sync_regs();
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.regs[self.reg_ptr.wrapping_add(i as u8) as usize]);
        }
        Some(out)
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::SetLightProx { lux, proximity } = cmd {
            self.lux = lux.max(0.0);
            self.proximity = proximity.min(2047);
            self.sync_regs();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ltr553".to_string(),
            category: "sensor".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "lux": self.lux,
                "proximity": self.proximity,
            }),
        }
    }
}
