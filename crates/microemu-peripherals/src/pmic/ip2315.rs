use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// Injoinic IP2315 USB Fast-Charger IC (0x75, used in M5PaperMono).
pub struct Ip2315 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 256],
    charging: bool,
}

impl Ip2315 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, charging: bool) -> Self {
        let mut regs = [0u8; 256];
        regs[0x01] = 0x01; // charging enabled
        regs[0xC7] = if charging { 0x80 } else { 0x00 };
        Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0,
            regs,
            charging,
        }
    }
}

impl Peripheral for Ip2315 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ip2315".to_string(),
            category: "pmic".to_string(),
            description: format!("IP2315 USB Fast Charger (0x{:02X})", self.address),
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
                if r != 0xC7 {
                    self.regs[r as usize] = b;
                }
            }
        }
        let chg_en = (self.regs[0x01] & 0x01) != 0;
        self.regs[0xC7] = if self.charging && chg_en { 0x80 } else { 0x00 };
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
        if let HostCommand::SetBattery { charging, .. } = cmd {
            self.charging = charging;
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ip2315".to_string(),
            category: "pmic".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "charging": self.charging && ((self.regs[0x01] & 0x01) != 0),
                "charge_enabled": (self.regs[0x01] & 0x01) != 0,
            }),
        }
    }
}
