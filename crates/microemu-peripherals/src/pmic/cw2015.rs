use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// CellWise CW2015 I2C Battery Fuel Gauge (0x62, used in EEGOREAD A4).
///
/// Implements VCELL (`0x02..0x03`, 305 uV/LSB big-endian), SOC (`0x04..0x05`),
/// CONFIG (`0x08` UFG bit), MODE (`0x0A`), and 64-byte BATINFO (`0x10..0x4F`).
pub struct Cw2015 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 128],
    battery_mv: u16,
    percent: u8,
}

impl Cw2015 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, battery_mv: u16, percent: u8) -> Self {
        let mut regs = [0u8; 128];
        regs[0x00] = 0x70; // CW2015 version
        regs[0x08] = 0x00; // CONFIG
        regs[0x0A] = 0x00; // MODE: active
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0,
            regs,
            battery_mv,
            percent: percent.min(100),
        };
        s.sync_battery_regs();
        s
    }

    fn sync_battery_regs(&mut self) {
        // 305 uV per LSB (14-bit)
        let raw_vcell = (((self.battery_mv as u32) * 1000) / 305).min(0x3FFF) as u16;
        self.regs[0x02] = (raw_vcell >> 8) as u8;
        self.regs[0x03] = (raw_vcell & 0xFF) as u8;
        self.regs[0x04] = self.percent;
        self.regs[0x05] = 0x00;
        // RRT (remaining run time in minutes): e.g. 600 min
        let rrt = (self.percent as u16) * 8;
        self.regs[0x06] = ((rrt >> 8) & 0x1F) as u8;
        self.regs[0x07] = (rrt & 0xFF) as u8;
    }
}

impl Peripheral for Cw2015 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "cw2015".to_string(),
            category: "pmic".to_string(),
            description: format!("CW2015 Battery Fuel Gauge (0x{:02X})", self.address),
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
                let r = (self.reg_ptr as usize + i) & 0x7F;
                if matches!(r, 0x08 | 0x0A | 0x10..=0x4F) {
                    self.regs[r] = b;
                }
            }
        }
        self.sync_battery_regs();
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x7F;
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
        if let HostCommand::SetBattery {
            voltage_mv,
            percent,
            ..
        } = cmd
        {
            self.battery_mv = voltage_mv;
            self.percent = percent.min(100);
            self.sync_battery_regs();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "cw2015".to_string(),
            category: "pmic".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "battery_mv": self.battery_mv,
                "percent": self.percent,
                "profile_uploaded": (self.regs[0x08] & 0x02) != 0,
            }),
        }
    }
}
