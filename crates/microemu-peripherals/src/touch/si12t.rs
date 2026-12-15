use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// Si12T 12-channel Capacitive Touch Sensor (0x68, 3 top touch zones on M5Stack-Chan).
pub struct Si12t {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    zones: u8,
    reg_ptr: u8,
    regs: [u8; 32],
    zone_levels: [u8; 12],
}

impl Si12t {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, zones: u8) -> Self {
        let mut regs = [0u8; 32];
        regs[0x08] = 0x22; // CFIG default
        Self {
            id,
            address,
            sda,
            scl,
            zones: zones.clamp(1, 12),
            reg_ptr: 0,
            regs,
            zone_levels: [0u8; 12],
        }
    }

    fn sync_output_regs(&mut self) {
        // Output regs 0x10, 0x11, 0x12 pack 2-bit touch intensity per channel (4 channels/byte)
        for byte_i in 0..3 {
            let mut v = 0u8;
            for sub in 0..4 {
                let ch = byte_i * 4 + sub;
                v |= (self.zone_levels[ch] & 0x03) << (sub * 2);
            }
            self.regs[0x10 + byte_i] = v;
        }
    }
}

impl Peripheral for Si12t {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "si12t".to_string(),
            category: "touch".to_string(),
            description: format!("Si12T {}-Zone Capacitive Touch Sensor", self.zones),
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
                let r = (self.reg_ptr as usize + i) & 0x1F;
                if r < 0x10 {
                    self.regs[r] = b;
                }
            }
        }
        self.sync_output_regs();
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x1F;
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::TouchZone { zone, intensity } = cmd {
            if (zone as usize) < 12 {
                self.zone_levels[zone as usize] = intensity.min(3);
                self.sync_output_regs();
            }
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "si12t".to_string(),
            category: "touch".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "zones": &self.zone_levels[..self.zones as usize],
            }),
        }
    }
}
