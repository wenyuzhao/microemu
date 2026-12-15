use microemu_core::{
    BusClaims, GpioClaimSpec, Peripheral, PeripheralAction, PeripheralInfo, PeripheralSnapshot,
    PinRef,
};
use serde_json::json;

/// Passive PWM Buzzer (used in M5PaperS3 GPIO 21 and M5PaperMono GPIO 42).
pub struct Buzzer {
    id: String,
    pin: PinRef,
    freq_hz: u32,
    duty_ratio: f32,
    tone_count: u64,
}

impl Buzzer {
    pub fn new(id: String, pin: PinRef) -> Self {
        Self {
            id,
            pin,
            freq_hz: 0,
            duty_ratio: 0.0,
            tone_count: 0,
        }
    }
}

impl Peripheral for Buzzer {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "buzzer".to_string(),
            category: "audio".to_string(),
            description: format!("PWM Buzzer ({})", self.pin),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        match &self.pin {
            PinRef::Mcu(p) => gpio.pwm_pins.push(*p),
            PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
        }
        BusClaims {
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn on_pwm(
        &mut self,
        pin: u8,
        freq_hz: u32,
        duty_ratio: f32,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.pin == PinRef::Mcu(pin) {
            if duty_ratio > 0.01 && self.duty_ratio <= 0.01 {
                self.tone_count += 1;
            }
            self.freq_hz = freq_hz;
            self.duty_ratio = duty_ratio;
        }
    }

    fn on_virtual_pwm(
        &mut self,
        device: &str,
        pin: u8,
        duty_ratio: f32,
        freq_hz: u32,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.pin.as_expander() == Some((device, pin)) {
            if duty_ratio > 0.01 && self.duty_ratio <= 0.01 {
                self.tone_count += 1;
            }
            self.freq_hz = freq_hz;
            self.duty_ratio = duty_ratio;
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "buzzer".to_string(),
            category: "audio".to_string(),
            state: json!({
                "pin": self.pin.to_string(),
                "active": self.duty_ratio > 0.01 && self.freq_hz > 0,
                "freq_hz": self.freq_hz,
                "duty_ratio": self.duty_ratio,
                "tone_count": self.tone_count,
            }),
        }
    }
}
