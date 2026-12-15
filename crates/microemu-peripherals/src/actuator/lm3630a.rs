use microemu_core::{
    BusClaims, GpioClaimSpec, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// TI LM3630A Dual-Channel I2C Warm/Cool Frontlight LED Driver (0x36, used in EEGOREAD A4).
pub struct Lm3630a {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    enable_pin: Option<PinRef>,
    hw_enabled: bool,
    reg_ptr: u8,
    regs: [u8; 128],
}

impl Lm3630a {
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        enable_pin: Option<PinRef>,
    ) -> Self {
        let mut regs = [0u8; 128];
        regs[0x1F] = 0x02; // Revision ID
        Self {
            id,
            address,
            sda,
            scl,
            enable_pin,
            hw_enabled: true,
            reg_ptr: 0,
            regs,
        }
    }

    pub fn warm_level(&self) -> f32 {
        let sleep = (self.regs[0x00] & 0x80) != 0;
        let ch_a_en = (self.regs[0x00] & 0x04) != 0;
        if !self.hw_enabled || sleep || !ch_a_en {
            0.0
        } else {
            self.regs[0x03] as f32 / 255.0
        }
    }

    pub fn cool_level(&self) -> f32 {
        let sleep = (self.regs[0x00] & 0x80) != 0;
        let ch_b_en = (self.regs[0x00] & 0x02) != 0;
        if !self.hw_enabled || sleep || !ch_b_en {
            0.0
        } else {
            self.regs[0x04] as f32 / 255.0
        }
    }
}

impl Peripheral for Lm3630a {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "lm3630a".to_string(),
            category: "frontlight".to_string(),
            description: format!("LM3630A Dual Warm/Cool Frontlight (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(PinRef::Mcu(p)) = self.enable_pin {
            gpio.watch_pins.push(p);
        }
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            gpio,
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
                self.regs[r] = b;
            }
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.regs[(self.reg_ptr as usize + i) & 0x7F]);
        }
        Some(out)
    }

    fn on_gpio(
        &mut self,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.enable_pin == Some(PinRef::Mcu(pin)) {
            self.hw_enabled = high;
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "lm3630a".to_string(),
            category: "frontlight".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "hw_enabled": self.hw_enabled,
                "warm": self.warm_level(),
                "cool": self.cool_level(),
                "brightness": self.warm_level().max(self.cool_level()),
            }),
        }
    }
}
