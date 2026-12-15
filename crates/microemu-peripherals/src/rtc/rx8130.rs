use super::{from_bcd, to_bcd};
use chrono::{Datelike, Local, Timelike};
use microemu_core::{
    BusClaims, GpioClaimSpec, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Epson RX8130CE Real-Time Clock (0x32, used in M5PaperMono, M5PaperColor, M5StopWatch).
///
/// Implements live BCD time registers `0x10..0x16`, alarm `0x17..0x19`, timer `0x1A..0x1B`,
/// extension/flag/control `0x1C..0x1F`, and 4-byte user RAM `0x20..0x23`.
pub struct Rx8130 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 64],
    custom_time: Option<(u16, u8, u8, u8, u8, u8)>,
}

impl Rx8130 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, int: Option<PinRef>) -> Self {
        let mut regs = [0u8; 64];
        regs[0x1D] = 0x00; // FLAG: VLF=0 (valid)
        Self {
            id,
            address,
            sda,
            scl,
            int,
            reg_ptr: 0x10,
            regs,
            custom_time: None,
        }
    }

    fn sync_time_regs(&mut self) {
        let (year, month, day, wday_bit, hour, min, sec) = if let Some((y, mo, d, h, mi, s)) =
            self.custom_time
        {
            (y, mo, d, 0x01u8, h, mi, s)
        } else {
            let now = Local::now();
            (
                now.year() as u16,
                now.month() as u8,
                now.day() as u8,
                1u8 << (now.weekday().num_days_from_sunday() as u8),
                now.hour() as u8,
                now.minute() as u8,
                now.second() as u8,
            )
        };
        self.regs[0x10] = to_bcd(sec);
        self.regs[0x11] = to_bcd(min);
        self.regs[0x12] = to_bcd(hour);
        self.regs[0x13] = wday_bit;
        self.regs[0x14] = to_bcd(day);
        self.regs[0x15] = to_bcd(month);
        self.regs[0x16] = to_bcd((year % 100) as u8);
    }
}

impl Peripheral for Rx8130 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "rx8130".to_string(),
            category: "rtc".to_string(),
            description: format!("RX8130CE Real-Time Clock (0x{:02X})", self.address),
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
            self.reg_ptr = req.write[0];
            let mut wrote_time = false;
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = (self.reg_ptr as usize + i) & 0x3F;
                self.regs[r] = b;
                if (0x10..=0x16).contains(&r) {
                    wrote_time = true;
                }
            }
            if wrote_time {
                let sec = from_bcd(self.regs[0x10] & 0x7F);
                let min = from_bcd(self.regs[0x11] & 0x7F);
                let hour = from_bcd(self.regs[0x12] & 0x3F);
                let day = from_bcd(self.regs[0x14] & 0x3F).max(1);
                let month = from_bcd(self.regs[0x15] & 0x1F).max(1);
                let year = 2000u16 + from_bcd(self.regs[0x16]) as u16;
                self.custom_time = Some((year, month, day, hour, min, sec));
            }
        }
        self.sync_time_regs();
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x3F;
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
            kind: "rx8130".to_string(),
            category: "rtc".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "time": time_str,
                "user_ram": &self.regs[0x20..0x24],
            }),
        }
    }
}
