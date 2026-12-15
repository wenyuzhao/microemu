use super::{from_bcd, to_bcd};
use chrono::{Datelike, Local, Timelike};
use microemu_core::{
    BusClaims, GpioClaimSpec, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// BM8563 / PCF8563 Real-Time Clock (0x51, used in M5PaperS3, M5Stack-Chan, EEGOREAD A4).
///
/// Tracks host local time + optional guest write offset so firmware reads live
/// advancing BCD time and can also set custom time/alarms.
pub struct Bm8563 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 16],
    custom_time: Option<(u16, u8, u8, u8, u8, u8)>, // year, month, day, hour, min, sec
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
            custom_time: None,
        }
    }

    fn sync_time_regs(&mut self) {
        let (year, month, day, wday, hour, min, sec) = if let Some((y, mo, d, h, mi, s)) =
            self.custom_time
        {
            (y, mo, d, 0u8, h, mi, s)
        } else {
            let now = Local::now();
            (
                now.year() as u16,
                now.month() as u8,
                now.day() as u8,
                now.weekday().num_days_from_sunday() as u8,
                now.hour() as u8,
                now.minute() as u8,
                now.second() as u8,
            )
        };
        self.regs[0x02] = to_bcd(sec) & 0x7F; // VL=0 (clock integrity valid)
        self.regs[0x03] = to_bcd(min) & 0x7F;
        self.regs[0x04] = to_bcd(hour) & 0x3F;
        self.regs[0x05] = to_bcd(day) & 0x3F;
        self.regs[0x06] = wday & 0x07;
        let century = if year >= 2000 { 0x00 } else { 0x80 };
        self.regs[0x07] = century | (to_bcd(month) & 0x1F);
        self.regs[0x08] = to_bcd((year % 100) as u8);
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

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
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
            }
            if wrote_time {
                let sec = from_bcd(self.regs[0x02] & 0x7F);
                let min = from_bcd(self.regs[0x03] & 0x7F);
                let hour = from_bcd(self.regs[0x04] & 0x3F);
                let day = from_bcd(self.regs[0x05] & 0x3F).max(1);
                let month = from_bcd(self.regs[0x07] & 0x1F).max(1);
                let year = 2000u16 + from_bcd(self.regs[0x08]) as u16;
                self.custom_time = Some((year, month, day, hour, min, sec));
            }
        }
        self.sync_time_regs();
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x0F;
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let now = Local::now();
        let time_str = if let Some((y, mo, d, h, mi, s)) = self.custom_time {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
        } else {
            now.format("%Y-%m-%d %H:%M:%S").to_string()
        };
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "bm8563".to_string(),
            category: "rtc".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "time": time_str,
            }),
        }
    }
}
