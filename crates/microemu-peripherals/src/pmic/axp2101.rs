use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// X-Powers AXP2101 Power Management IC (0x34, chip ID 0x4A at reg 0x03, used in CoreS3 / M5Stack-Chan).
pub struct Axp2101 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 256],
    battery_mv: u16,
    battery_pct: u8,
    vbus_present: bool,
    charging: bool,
}

impl Axp2101 {
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        battery_mv: u16,
        vbus_present: bool,
    ) -> Self {
        let mut regs = [0u8; 256];
        regs[0x03] = 0x4A; // AXP2101 IC type ID (checked by M5GFX CoreS3/StackChan autodetect!)
        regs[0x80] = 0x01; // DCDC1 enabled
        regs[0x90] = 0xFF; // ALDOs enabled
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0,
            regs,
            battery_mv,
            battery_pct: 88,
            vbus_present,
            charging: vbus_present,
        };
        s.sync_status_regs();
        s
    }

    fn sync_status_regs(&mut self) {
        // 0x00 PMU_STATUS1: bit5=VBUS good, bit3=BAT present
        self.regs[0x00] = (if self.vbus_present { 0x20 } else { 0x00 }) | 0x08;
        // 0x01 PMU_STATUS2: bits[6:5] = 01 charging, 00 standby
        self.regs[0x01] = if self.charging { 0x20 } else { 0x00 };
        // 0x34/0x35 VBAT ADC (14-bit, 1 mV/LSB)
        self.regs[0x34] = ((self.battery_mv >> 8) & 0x3F) as u8;
        self.regs[0x35] = (self.battery_mv & 0xFF) as u8;
        // 0x38/0x39 VBUS ADC (1 mV/LSB)
        let vbus = if self.vbus_present { 5000u16 } else { 0u16 };
        self.regs[0x38] = ((vbus >> 8) & 0x3F) as u8;
        self.regs[0x39] = (vbus & 0xFF) as u8;
        // 0xA4 Battery percentage (0..100)
        self.regs[0xA4] = self.battery_pct.min(100);
    }
}

impl Peripheral for Axp2101 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "axp2101".to_string(),
            category: "pmic".to_string(),
            description: format!("AXP2101 PMIC (0x{:02X})", self.address),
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
                if !matches!(r, 0x00 | 0x01 | 0x03 | 0x34..=0x3B | 0xA4) {
                    self.regs[r as usize] = b;
                }
            }
        }
        self.sync_status_regs();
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
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::SetBattery {
            voltage_mv,
            percent,
            charging,
            vbus_present,
        } = cmd
        {
            self.battery_mv = voltage_mv;
            self.battery_pct = percent.min(100);
            self.charging = charging;
            self.vbus_present = vbus_present;
            self.sync_status_regs();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "axp2101".to_string(),
            category: "pmic".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "chip_id": "0x4A",
                "battery_mv": self.battery_mv,
                "battery_pct": self.battery_pct,
                "vbus_present": self.vbus_present,
                "charging": self.charging,
                "aldo_en": format!("0x{:02X}", self.regs[0x90]),
            }),
        }
    }
}
