use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// TI INA226 16-bit Voltage/Current/Power Monitor (0x41, used in M5Stack-Chan base).
pub struct Ina226 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    config: u16,
    calibration: u16,
    bus_mv: u16,
    current_ma: i16,
    shunt_mohm: f32,
}

impl Ina226 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, bus_mv: u16, current_ma: i16) -> Self {
        Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0,
            config: 0x4127,
            calibration: 0x0A00,
            bus_mv,
            current_ma,
            shunt_mohm: 10.0,
        }
    }

    fn read_reg16(&self, reg: u8) -> u16 {
        match reg {
            0x00 => self.config,
            0x01 => {
                // Shunt voltage: 2.5 uV/LSB -> V_shunt(uV) = I(mA) * R(mOhm)
                let uv = (self.current_ma as f32) * self.shunt_mohm;
                (uv / 2.5).round() as i16 as u16
            }
            0x02 => {
                // Bus voltage: 1.25 mV/LSB
                ((self.bus_mv as f32) / 1.25).round() as u16
            }
            0x03 => {
                // Power: 25 * Current_LSB (approx mW)
                let mw = ((self.bus_mv as f32) * (self.current_ma.unsigned_abs() as f32)) / 1000.0;
                (mw / 2.5).round() as u16
            }
            0x04 => self.current_ma as u16,
            0x05 => self.calibration,
            0xFE => 0x5449, // TI manufacturer ID "TI"
            0xFF => 0x2260, // INA226 die ID
            _ => 0x0000,
        }
    }
}

impl Peripheral for Ina226 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ina226".to_string(),
            category: "pmic".to_string(),
            description: format!("INA226 Power Monitor (0x{:02X})", self.address),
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
            if req.write.len() >= 3 {
                let val = u16::from_be_bytes([req.write[1], req.write[2]]);
                match self.reg_ptr {
                    0x00 => self.config = val,
                    0x05 => self.calibration = val,
                    _ => {}
                }
            }
        }
        if req.read_len == 0 {
            return Some(Vec::new());
        }
        let v = self.read_reg16(self.reg_ptr).to_be_bytes();
        let mut out = vec![0u8; req.read_len];
        for (i, b) in out.iter_mut().enumerate() {
            *b = v[i % 2];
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
            charging,
            ..
        } = cmd
        {
            self.bus_mv = voltage_mv;
            self.current_ma = if charging { -250 } else { 180 };
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ina226".to_string(),
            category: "pmic".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "bus_mv": self.bus_mv,
                "current_ma": self.current_ma,
                "power_mw": (self.bus_mv as u32 * self.current_ma.unsigned_abs() as u32) / 1000,
            }),
        }
    }
}
