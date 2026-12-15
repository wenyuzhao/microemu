use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// Bosch BMM150 3-Axis Magnetometer (0x10, chip ID 0x32 at reg 0x40 when powered on, M5Stack-Chan).
pub struct Bmm150 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 128],
    mx_ut: f32,
    my_ut: f32,
    mz_ut: f32,
}

impl Bmm150 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8) -> Self {
        let mut regs = [0u8; 128];
        regs[0x40] = 0x32; // CHIP_ID
        regs[0x4B] = 0x01; // Power control on
        // Reasonable trim registers (0x5D..0x71)
        regs[0x6A] = 0x50;
        regs[0x6B] = 0x1A; // dig_xyz1 ~ 6736
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0x40,
            regs,
            mx_ut: 22.0,
            my_ut: -5.0,
            mz_ut: -42.0,
        };
        s.sync_mag_regs();
        s
    }

    fn sync_mag_regs(&mut self) {
        let x = ((self.mx_ut * 16.0) as i16) << 3;
        let y = ((self.my_ut * 16.0) as i16) << 3;
        let z = ((self.mz_ut * 16.0) as i16) << 1;
        let rhall: u16 = (6700u16 << 2) | 0x01; // bit0 = DRDY
        let xb = x.to_le_bytes();
        let yb = y.to_le_bytes();
        let zb = z.to_le_bytes();
        let rb = rhall.to_le_bytes();
        self.regs[0x42] = xb[0];
        self.regs[0x43] = xb[1];
        self.regs[0x44] = yb[0];
        self.regs[0x45] = yb[1];
        self.regs[0x46] = zb[0];
        self.regs[0x47] = zb[1];
        self.regs[0x48] = rb[0];
        self.regs[0x49] = rb[1];
    }
}

impl Peripheral for Bmm150 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "bmm150".to_string(),
            category: "sensor".to_string(),
            description: format!("BMM150 3-Axis Magnetometer (0x{:02X})", self.address),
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
                if r != 0x40 {
                    self.regs[r] = b;
                }
            }
        }
        self.sync_mag_regs();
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
        if let HostCommand::SetMag { mx, my, mz } = cmd {
            self.mx_ut = mx;
            self.my_ut = my;
            self.mz_ut = mz;
            self.sync_mag_regs();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "bmm150".to_string(),
            category: "sensor".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "mag_ut": [self.mx_ut, self.my_ut, self.mz_ut],
            }),
        }
    }
}
