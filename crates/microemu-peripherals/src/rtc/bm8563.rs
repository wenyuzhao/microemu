use super::{from_bcd, to_bcd};
use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike};
use microemu_core::{
    BusClaims, GpioClaimSpec, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// BM8563 / PCF8563 Real-Time Clock (0x51).
///
/// Advances time strictly from `sim_time_ns` relative to boot/set epoch so the RTC
/// stays 100% locked to the ESP32-S3 virtual timeline, and evaluates minute/hour/day
/// alarms to pull `INT` low on match.
pub struct Bm8563 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 16],
    base_epoch: DateTime<Local>,
    base_sim_ns: u64,
    last_sim_ns: u64,
}

impl Bm8563 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, int: Option<PinRef>) -> Self {
        Self {
            id,
            address,
            sda,
            scl,
            int,
            reg_ptr: 0,
            regs: [0u8; 16],
            base_epoch: Local::now(),
            base_sim_ns: 0,
            last_sim_ns: 0,
        }
    }

    fn current_dt(&self, sim_time_ns: u64) -> DateTime<Local> {
        let delta_ns = sim_time_ns.saturating_sub(self.base_sim_ns) as i64;
        self.base_epoch + Duration::nanoseconds(delta_ns)
    }

    fn sync_time_regs(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.last_sim_ns = sim_time_ns;
        let now = self.current_dt(sim_time_ns);
        let year = now.year() as u16;
        let month = now.month() as u8;
        let day = now.day() as u8;
        let wday = now.weekday().num_days_from_sunday() as u8;
        let hour = now.hour() as u8;
        let min = now.minute() as u8;
        let sec = now.second() as u8;

        self.regs[0x02] = to_bcd(sec) & 0x7F;
        self.regs[0x03] = to_bcd(min) & 0x7F;
        self.regs[0x04] = to_bcd(hour) & 0x3F;
        self.regs[0x05] = to_bcd(day) & 0x3F;
        self.regs[0x06] = wday & 0x07;
        let century = if year >= 2000 { 0x00 } else { 0x80 };
        self.regs[0x07] = century | (to_bcd(month) & 0x1F);
        self.regs[0x08] = to_bcd((year % 100) as u8);

        // Evaluate alarm match (0x09..0x0C, bit 7 = AE_x disable)
        let aie = (self.regs[0x01] & 0x02) != 0;
        if aie {
            let mut any_enabled = false;
            let mut matched = true;
            for (reg_i, cur_val) in [(0x09, min), (0x0A, hour), (0x0B, day), (0x0C, wday)] {
                if (self.regs[reg_i] & 0x80) == 0 {
                    any_enabled = true;
                    if from_bcd(self.regs[reg_i] & 0x7F) != cur_val {
                        matched = false;
                    }
                }
            }
            if any_enabled && matched && (self.regs[0x01] & 0x08) == 0 {
                self.regs[0x01] |= 0x08; // AF
                if let Some(PinRef::Mcu(pin)) = self.int {
                    actions.push(PeripheralAction::DriveGpio {
                        pin,
                        high: false, // active-low INT
                        at_ns: sim_time_ns,
                    });
                }
            }
        }
    }
}

impl Peripheral for Bm8563 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "bm8563".to_string(),
            category: "rtc".to_string(),
            description: format!("BM8563 / PCF8563 RTC (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(PinRef::Mcu(p)) = self.int {
            gpio.drive_pins.push(p);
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

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(pin)) = self.int {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: true,
                at_ns: sim_time_ns,
            });
        }
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.sync_time_regs(sim_time_ns, actions);
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0] & 0x0F;
            let mut wrote_time = false;
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = (self.reg_ptr as usize + i) & 0x0F;
                self.regs[r] = b;
                if (0x02..=0x08).contains(&r) {
                    wrote_time = true;
                }
                if r == 0x01 && (b & 0x0C) == 0 {
                    // Clearing AF/TF releases INT high
                    if let Some(PinRef::Mcu(pin)) = self.int {
                        actions.push(PeripheralAction::DriveGpio {
                            pin,
                            high: true,
                            at_ns: req.sim_time_ns,
                        });
                    }
                }
            }
            if wrote_time {
                let sec = from_bcd(self.regs[0x02] & 0x7F).min(59) as u32;
                let min = from_bcd(self.regs[0x03] & 0x7F).min(59) as u32;
                let hour = from_bcd(self.regs[0x04] & 0x3F).min(23) as u32;
                let day = from_bcd(self.regs[0x05] & 0x3F).clamp(1, 28) as u32;
                let month = from_bcd(self.regs[0x07] & 0x1F).clamp(1, 12) as u32;
                let year = 2000i32 + from_bcd(self.regs[0x08]) as i32;
                if let Some(dt) = Local
                    .with_ymd_and_hms(year, month, day, hour, min, sec)
                    .single()
                {
                    self.base_epoch = dt;
                    self.base_sim_ns = req.sim_time_ns;
                }
            }
        }
        self.sync_time_regs(req.sim_time_ns, actions);
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x0F;
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let dt = self.current_dt(self.last_sim_ns);
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "bm8563".to_string(),
            category: "rtc".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "time": dt.format("%Y-%m-%d %H:%M:%S").to_string(),
                "alarm_flag": (self.regs[0x01] & 0x08) != 0,
            }),
        }
    }
}
