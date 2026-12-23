use super::{from_bcd, to_bcd};
use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike};
use microemu_core::{
    BusClaims, GpioClaimSpec, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Epson RX8130CE Real-Time Clock (0x32, M5PaperMono, M5PaperColor, M5StopWatch).
///
/// Locked strictly to `sim_time_ns`, implements live BCD time (`0x10..0x16`),
/// alarm match (`0x17..0x19` -> `FLAG` `0x1D` AF + `INT` active-low), and 4-byte user RAM (`0x20..0x23`).
pub struct Rx8130 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 64],
    base_epoch: DateTime<Local>,
    base_sim_ns: u64,
    last_sim_ns: u64,
}

impl Rx8130 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, int: Option<PinRef>) -> Self {
        let mut regs = [0u8; 64];
        regs[0x1D] = 0x00;
        Self {
            id,
            address,
            sda,
            scl,
            int,
            reg_ptr: 0x10,
            regs,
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
        let wday_bit = 1u8 << (now.weekday().num_days_from_sunday() as u8);
        let hour = now.hour() as u8;
        let min = now.minute() as u8;
        let sec = now.second() as u8;

        self.regs[0x10] = to_bcd(sec);
        self.regs[0x11] = to_bcd(min);
        self.regs[0x12] = to_bcd(hour);
        self.regs[0x13] = wday_bit;
        self.regs[0x14] = to_bcd(day);
        self.regs[0x15] = to_bcd(month);
        self.regs[0x16] = to_bcd((year % 100) as u8);

        // Evaluate alarm match when AIE (CTRL0 0x1E bit 3) is set
        let aie = (self.regs[0x1E] & 0x08) != 0;
        if aie {
            let mut any_en = false;
            let mut matched = true;
            for (reg_i, cur_val) in [(0x17, min), (0x18, hour)] {
                if (self.regs[reg_i] & 0x80) == 0 {
                    any_en = true;
                    if from_bcd(self.regs[reg_i] & 0x7F) != cur_val {
                        matched = false;
                    }
                }
            }
            if any_en && matched && (self.regs[0x1D] & 0x08) == 0 {
                self.regs[0x1D] |= 0x08; // AF
                if let Some(PinRef::Mcu(pin)) = self.int {
                    actions.push(PeripheralAction::DriveGpio {
                        pin,
                        high: false,
                        at_ns: sim_time_ns,
                    });
                }
            }
        }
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
            self.reg_ptr = req.write[0];
            let mut wrote_time = false;
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = (self.reg_ptr as usize + i) & 0x3F;
                self.regs[r] = b;
                if (0x10..=0x16).contains(&r) {
                    wrote_time = true;
                }
                if r == 0x1D
                    && (b & 0x18) == 0
                    && let Some(PinRef::Mcu(pin)) = self.int
                {
                    actions.push(PeripheralAction::DriveGpio {
                        pin,
                        high: true,
                        at_ns: req.sim_time_ns,
                    });
                }
            }
            if wrote_time {
                let sec = from_bcd(self.regs[0x10] & 0x7F).min(59) as u32;
                let min = from_bcd(self.regs[0x11] & 0x7F).min(59) as u32;
                let hour = from_bcd(self.regs[0x12] & 0x3F).min(23) as u32;
                let day = from_bcd(self.regs[0x14] & 0x3F).clamp(1, 28) as u32;
                let month = from_bcd(self.regs[0x15] & 0x1F).clamp(1, 12) as u32;
                let year = 2000i32 + from_bcd(self.regs[0x16]) as i32;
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
            let r = (self.reg_ptr as usize + i) & 0x3F;
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let dt = self.current_dt(self.last_sim_ns);
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "rx8130".to_string(),
            category: "rtc".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "time": dt.format("%Y-%m-%d %H:%M:%S").to_string(),
                "alarm_flag": (self.regs[0x1D] & 0x08) != 0,
                "user_ram": &self.regs[0x20..0x24],
            }),
        }
    }
}
