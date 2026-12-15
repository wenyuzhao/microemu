use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// M5Stack M5PM1 Multi-Stage Power Management IC (0x6E, Device ID 0x2050).
///
/// Used in M5PaperMono, M5PaperColor, and M5StopWatch.
/// Models 5 virtual GPIOs (`GPIO0..GPIO4`), 2 12-bit PWM channels (`PWM0` on GPIO3
/// driving frontlight, `PWM1` on GPIO4), battery/VIN/5V ADC readouts, wake source,
/// hold config, power LED (`LED_EN`), and 32B retention RTC RAM.
pub struct M5pm1 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 256],
    battery_mv: u16,
    battery_capacity_mah: u16,
    vbus_present: bool,
    charging: bool,
    frontlight_pwm_ch: Option<u8>,
    red_led_en: bool,
    virtual_in_mask: u8,
    last_out_mask: u8,
    pwm_duty: [f32; 2],
    pwm_freq_hz: u32,
    adc_ready_ns: u64,
    wdt_last_sec_ns: u64,
}

impl M5pm1 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        battery_mv: u16,
        battery_capacity_mah: u16,
        vbus_present: bool,
        frontlight_pwm_ch: Option<u8>,
        red_led_en: bool,
    ) -> Self {
        let mut regs = [0u8; 256];
        // Device ID = 0x2050 (little-endian: reg 0x00 = 0x50, reg 0x01 = 0x20)
        regs[0x00] = 0x50;
        regs[0x01] = 0x20;
        regs[0x02] = 0x01; // HW rev
        regs[0x03] = 0x01; // SW rev
        regs[0x04] = if vbus_present { 0x02 } else { 0x01 }; // PWR_SRC
        regs[0x05] = 0x01; // WAKE_SRC = power button
        // Reference voltage 3300 mV
        regs[0x20] = (3300u16 & 0xFF) as u8;
        regs[0x21] = (3300u16 >> 8) as u8;
        // PWM frequency default 5000 Hz
        regs[0x34] = (5000u16 & 0xFF) as u8;
        regs[0x35] = (5000u16 >> 8) as u8;
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0,
            regs,
            battery_mv,
            battery_capacity_mah,
            vbus_present,
            charging: vbus_present,
            frontlight_pwm_ch,
            red_led_en,
            virtual_in_mask: 0x02, // default SD_DEC / button idle high
            last_out_mask: 0,
            pwm_duty: [0.0; 2],
            pwm_freq_hz: 5000,
            adc_ready_ns: 0,
            wdt_last_sec_ns: 0,
        };
        s.sync_voltage_regs();
        s
    }

    fn sync_voltage_regs(&mut self) {
        self.regs[0x04] = if self.vbus_present { 0x02 } else { 0x01 };
        self.regs[0x22] = (self.battery_mv & 0xFF) as u8;
        self.regs[0x23] = ((self.battery_mv >> 8) & 0x0F) as u8;
        let vin = if self.vbus_present { 5000u16 } else { 0u16 };
        self.regs[0x24] = (vin & 0xFF) as u8;
        self.regs[0x25] = ((vin >> 8) & 0x0F) as u8;
        self.regs[0x26] = (vin & 0xFF) as u8;
        self.regs[0x27] = ((vin >> 8) & 0x0F) as u8;
        // Reflect input state: output pins read back their out latch, inputs read virtual_in_mask
        let mode = self.regs[0x10] & 0x1F;
        let out = self.regs[0x11] & 0x1F;
        self.regs[0x12] = (out & mode) | (self.virtual_in_mask & !mode);
    }

    fn emit_gpio_changes(&mut self, actions: &mut Vec<PeripheralAction>) {
        let out = self.regs[0x11] & 0x1F;
        let diff = out ^ self.last_out_mask;
        for pin in 0..5u8 {
            if (diff & (1 << pin)) != 0 {
                actions.push(PeripheralAction::VirtualPinChanged {
                    device: self.id.clone(),
                    pin,
                    high: (out & (1 << pin)) != 0,
                });
            }
        }
        self.last_out_mask = out;
    }

    fn update_pwm(&mut self, ch: usize, actions: &mut Vec<PeripheralAction>) {
        let base = if ch == 0 { 0x30 } else { 0x32 };
        let lo = self.regs[base] as u16;
        let hi = self.regs[base + 1] as u16;
        let enabled = (hi & 0x10) != 0;
        let raw_duty = lo | ((hi & 0x0F) << 8);
        let duty = if enabled {
            (raw_duty as f32 / 4095.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.pwm_duty[ch] = duty;
        self.pwm_freq_hz = u16::from_le_bytes([self.regs[0x34], self.regs[0x35]]).max(1) as u32;
        let virtual_pin = if ch == 0 { 3 } else { 4 };
        actions.push(PeripheralAction::VirtualPwmChanged {
            device: self.id.clone(),
            pin: virtual_pin,
            duty_ratio: duty,
            freq_hz: self.pwm_freq_hz,
        });
    }
}

impl Peripheral for M5pm1 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "m5pm1".to_string(),
            category: "pmic".to_string(),
            description: format!("M5PM1 Power Management IC (0x{:02X})", self.address),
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

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if self.adc_ready_ns > 0 && sim_time_ns >= self.adc_ready_ns {
            self.adc_ready_ns = 0;
            self.regs[0x2A] &= 0x7F;
            let mv = self.battery_mv / 2;
            self.regs[0x28] = (mv & 0xFF) as u8;
            self.regs[0x29] = ((mv >> 8) & 0x0F) as u8;
        }
        // 1 Hz hardware watchdog countdown when WDT_CNT (reg 0x0A) > 0
        if self.regs[0x0A] > 0 {
            if self.wdt_last_sec_ns == 0 {
                self.wdt_last_sec_ns = sim_time_ns;
            } else if sim_time_ns.saturating_sub(self.wdt_last_sec_ns) >= 1_000_000_000 {
                let elapsed_secs =
                    ((sim_time_ns - self.wdt_last_sec_ns) / 1_000_000_000).min(255) as u8;
                self.wdt_last_sec_ns += elapsed_secs as u64 * 1_000_000_000;
                self.regs[0x0A] = self.regs[0x0A].saturating_sub(elapsed_secs);
                if self.regs[0x0A] == 0 {
                    // WDT expired -> record wake/reset source bit 4
                    self.regs[0x05] |= 0x10;
                    actions.push(PeripheralAction::Log {
                        source: self.id.clone(),
                        message: "M5PM1 hardware watchdog expired (WDT_CNT reached 0)".to_string(),
                    });
                }
            }
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = self.reg_ptr.wrapping_add(i as u8);
                match r {
                    0x00..=0x03 | 0x12 | 0x20..=0x29 => {} // read-only
                    0x05 => {
                        // Write 0 clears wake source flags
                        self.regs[0x05] &= b;
                    }
                    0x11 => {
                        self.regs[0x11] = b;
                        self.emit_gpio_changes(actions);
                    }
                    0x13 => {
                        self.regs[0x13] = b;
                        // Bit 5 is LED_EN_PP (red LED on PaperMono)
                        if self.red_led_en {
                            actions.push(PeripheralAction::VirtualPinChanged {
                                device: self.id.clone(),
                                pin: 5, // synthetic LED_EN pin
                                high: (b & 0x20) == 0,
                            });
                        }
                    }
                    0x0A => {
                        // WDT_CNT (seconds): arm / update watchdog countdown anchor
                        self.regs[0x0A] = b;
                        self.wdt_last_sec_ns = req.sim_time_ns;
                    }
                    0x0B if b == 0xA5 => {
                        // Feed watchdog
                        self.wdt_last_sec_ns = req.sim_time_ns;
                    }
                    0x2A => {
                        // ADC_CTRL: real 100 us SAR ADC conversion busy window
                        self.regs[0x2A] = b | 0x80;
                        self.adc_ready_ns = req.sim_time_ns.saturating_add(100_000);
                    }
                    0x30 | 0x31 => {
                        self.regs[r as usize] = b;
                        self.update_pwm(0, actions);
                    }
                    0x32 | 0x33 => {
                        self.regs[r as usize] = b;
                        self.update_pwm(1, actions);
                    }
                    0x34 | 0x35 => {
                        self.regs[r as usize] = b;
                        self.pwm_freq_hz =
                            u16::from_le_bytes([self.regs[0x34], self.regs[0x35]]).max(1) as u32;
                    }
                    _ => {
                        self.regs[r as usize] = b;
                    }
                }
            }
        }
        if self.adc_ready_ns > 0 && req.sim_time_ns >= self.adc_ready_ns {
            self.adc_ready_ns = 0;
            self.regs[0x2A] &= 0x7F;
            let mv = self.battery_mv / 2;
            self.regs[0x28] = (mv & 0xFF) as u8;
            self.regs[0x29] = ((mv >> 8) & 0x0F) as u8;
        }
        self.sync_voltage_regs();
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
            charging,
            vbus_present,
            ..
        } = cmd
        {
            self.battery_mv = voltage_mv;
            self.charging = charging;
            self.vbus_present = vbus_present;
            self.sync_voltage_regs();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let frontlight = self
            .frontlight_pwm_ch
            .and_then(|c| self.pwm_duty.get(c as usize).copied());
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "m5pm1".to_string(),
            category: "pmic".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "device_id": "0x2050",
                "battery_mv": self.battery_mv,
                "battery_capacity_mah": self.battery_capacity_mah,
                "vbus_present": self.vbus_present,
                "charging": self.charging,
                "gpio_out": format!("0x{:02X}", self.regs[0x11] & 0x1F),
                "pwm0_duty": self.pwm_duty[0],
                "pwm1_duty": self.pwm_duty[1],
                "pwm_freq_hz": self.pwm_freq_hz,
                "frontlight_level": frontlight,
                "wdt_cnt_s": self.regs[0x0A],
            }),
        }
    }
}
