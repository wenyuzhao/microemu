use microemu_core::{
    BusClaims, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction, PeripheralInfo,
    PeripheralSnapshot,
};
use serde_json::json;

/// M5Stack M5IOE1 / PY32IOExpander 14-pin I2C I/O Expander (0x4F on PaperMono/StopWatch, 0x6F on Stack-Chan).
///
/// Full register implementation:
/// - UID (`0x00..0x01`), SW version (`0x02`)
/// - 14 virtual GPIOs (`0x03..0x14`) with live `VirtualPinChanged` propagation
/// - 4 ADC channels (`0x15..0x17`) + internal temperature (`0x18..0x1A`)
/// - 4 12-bit PWM channels (`0x1B..0x22`, mapped to pins 8, 7, 10, 9 -> `VirtualPwmChanged`)
/// - 32x RGB565 NeoPixel LED RAM (`0x30..0x6F`) + refresh trigger (`0x24` bit 6)
/// - 32B retention RTC RAM (`0x70..0x8F`)
/// - AW8737A amplifier pulse control (`0x90`)
pub struct M5ioe1 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    reg_ptr: u8,
    regs: [u8; 256],
    last_out: u16,
    pwm_duty: [f32; 4],
    pwm_freq_hz: u32,
    neopixel_count: u8,
    leds: Vec<[u8; 3]>,
    adc_ready_ns: u64,
    temp_ready_ns: u64,
}

impl M5ioe1 {
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        neopixel_count: u8,
        uid: Option<u16>,
    ) -> Self {
        let mut regs = [0u8; 256];
        let uid_val = uid.unwrap_or(0xE101);
        regs[0x00] = (uid_val & 0xFF) as u8;
        regs[0x01] = (uid_val >> 8) as u8;
        regs[0x02] = 0x01; // firmware rev
        regs[0x25] = (5000u16 & 0xFF) as u8;
        regs[0x26] = (5000u16 >> 8) as u8;
        // Ref voltage 3300 mV
        regs[0x27] = (3300u16 & 0xFF) as u8;
        regs[0x28] = (3300u16 >> 8) as u8;
        Self {
            id,
            address,
            sda,
            scl,
            reg_ptr: 0,
            regs,
            last_out: 0,
            pwm_duty: [0.0; 4],
            pwm_freq_hz: 5000,
            neopixel_count,
            leds: vec![[0, 0, 0]; neopixel_count as usize],
            adc_ready_ns: 0,
            temp_ready_ns: 0,
        }
    }

    fn emit_gpio_changes(&mut self, actions: &mut Vec<PeripheralAction>) {
        let out = u16::from_le_bytes([self.regs[0x05], self.regs[0x06]]) & 0x3FFF;
        let diff = out ^ self.last_out;
        for pin in 0..14u8 {
            if (diff & (1 << pin)) != 0 {
                actions.push(PeripheralAction::VirtualPinChanged {
                    device: self.id.clone(),
                    pin,
                    high: (out & (1 << pin)) != 0,
                });
            }
        }
        self.last_out = out;
        // Mirror output latch to input regs for output pins
        let mode = u16::from_le_bytes([self.regs[0x03], self.regs[0x04]]) & 0x3FFF;
        let cur_in = u16::from_le_bytes([self.regs[0x07], self.regs[0x08]]);
        let next_in = (out & mode) | (cur_in & !mode);
        let b = next_in.to_le_bytes();
        self.regs[0x07] = b[0];
        self.regs[0x08] = b[1];
    }

    fn update_pwm(&mut self, ch: usize, actions: &mut Vec<PeripheralAction>) {
        let base = 0x1B + ch * 2;
        let lo = self.regs[base] as u16;
        let hi = self.regs[base + 1] as u16;
        let enabled = (hi & 0x80) != 0;
        let invert = (hi & 0x40) != 0;
        let raw = lo | ((hi & 0x0F) << 8);
        let mut duty = if enabled {
            (raw as f32 / 4095.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if enabled && invert {
            duty = 1.0 - duty;
        }
        self.pwm_duty[ch] = duty;
        self.pwm_freq_hz = u16::from_le_bytes([self.regs[0x25], self.regs[0x26]]).max(1) as u32;
        // M5IOE1 PWM channel -> pin index: CH1(0)=IO9(8), CH2(1)=IO8(7), CH3(2)=IO11(10), CH4(3)=IO10(9)
        const PWM_PINS: [u8; 4] = [8, 7, 10, 9];
        actions.push(PeripheralAction::VirtualPwmChanged {
            device: self.id.clone(),
            pin: PWM_PINS[ch],
            duty_ratio: duty,
            freq_hz: self.pwm_freq_hz,
        });
        // Also emit on 1-based / logical pin numbers used by M5IOE1_PIN_8 / M5IOE1_PIN_9
        const ALT_PINS: [u8; 4] = [9, 8, 11, 10];
        actions.push(PeripheralAction::VirtualPwmChanged {
            device: self.id.clone(),
            pin: ALT_PINS[ch],
            duty_ratio: duty,
            freq_hz: self.pwm_freq_hz,
        });
    }

    fn refresh_neopixels(&mut self) {
        let count = (self.regs[0x24] & 0x3F).max(self.neopixel_count).min(32) as usize;
        if self.leds.len() < count {
            self.leds.resize(count, [0, 0, 0]);
        }
        for i in 0..count {
            let base = 0x30 + i * 2;
            let px = u16::from_le_bytes([self.regs[base], self.regs[base + 1]]);
            let r = (((px >> 11) & 0x1F) as u8) << 3;
            let g = (((px >> 5) & 0x3F) as u8) << 2;
            let b = ((px & 0x1F) as u8) << 3;
            self.leds[i] = [r | (r >> 5), g | (g >> 6), b | (b >> 5)];
        }
    }
}

impl Peripheral for M5ioe1 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "m5ioe1".to_string(),
            category: "expander".to_string(),
            description: format!("M5IOE1 / PY32 14-pin I/O Expander (0x{:02X})", self.address),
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
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = self.reg_ptr.wrapping_add(i as u8);
                match r {
                    0x00..=0x02 | 0x07 | 0x08 | 0x16 | 0x17 | 0x19 | 0x1A | 0x27 | 0x28 => {}
                    0x05 | 0x06 => {
                        self.regs[r as usize] = b;
                        self.emit_gpio_changes(actions);
                    }
                    0x15 => {
                        // ADC_CTRL: real 100 us PY32 ADC conversion busy window
                        self.regs[0x15] = (b & 0x3F) | 0x80;
                        self.adc_ready_ns = req.sim_time_ns.saturating_add(100_000);
                    }
                    0x18 => {
                        // TEMP_CTRL: real 200 us internal temperature sensor conversion
                        self.regs[0x18] = (b & 0x3F) | 0x80;
                        self.temp_ready_ns = req.sim_time_ns.saturating_add(200_000);
                    }
                    0x1B..=0x22 => {
                        self.regs[r as usize] = b;
                        let ch = ((r - 0x1B) / 2) as usize;
                        self.update_pwm(ch, actions);
                    }
                    0x24 => {
                        self.regs[0x24] = b & !0x40;
                        if (b & 0x40) != 0 {
                            self.refresh_neopixels();
                        }
                    }
                    0x90 => {
                        // AW8737A pulse trigger
                        self.regs[0x90] = b & !0x80;
                        let pin = b & 0x1F;
                        actions.push(PeripheralAction::VirtualPinChanged {
                            device: self.id.clone(),
                            pin,
                            high: true,
                        });
                    }
                    _ => {
                        self.regs[r as usize] = b;
                    }
                }
            }
        }
        if self.adc_ready_ns > 0 && req.sim_time_ns >= self.adc_ready_ns {
            self.adc_ready_ns = 0;
            self.regs[0x15] &= 0x3F;
            let val = 2048u16.to_le_bytes();
            self.regs[0x16] = val[0];
            self.regs[0x17] = val[1];
        }
        if self.temp_ready_ns > 0 && req.sim_time_ns >= self.temp_ready_ns {
            self.temp_ready_ns = 0;
            self.regs[0x18] &= 0x3F;
            let val = 1500u16.to_le_bytes();
            self.regs[0x19] = val[0];
            self.regs[0x1A] = val[1];
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.regs[self.reg_ptr.wrapping_add(i as u8) as usize]);
        }
        Some(out)
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "m5ioe1".to_string(),
            category: "expander".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "gpio_out": format!("0x{:04X}", self.last_out),
                "pwm_duty": self.pwm_duty,
                "pwm_freq_hz": self.pwm_freq_hz,
                "leds": self.leds,
            }),
        }
    }
}
