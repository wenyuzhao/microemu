use microemu_core::{
    BusClaims, GpioClaimSpec, Peripheral, PeripheralAction, PeripheralInfo, PeripheralSnapshot,
    PinRef,
};
use serde_json::json;

/// Generic PWM/Digital Output Peripheral: status LED, haptic vibration motor, frontlight, or power latch.
pub struct PwmOutput {
    id: String,
    pin: PinRef,
    role: String,
    active_low: bool,
    duty_ratio: f32,
    freq_hz: u32,
    digital_high: bool,
}

impl PwmOutput {
    pub fn new(id: String, pin: PinRef, role: String, active_low: bool) -> Self {
        Self {
            id,
            pin,
            role,
            active_low,
            duty_ratio: 0.0,
            freq_hz: 0,
            digital_high: false,
        }
    }

    fn effective_level(&self) -> f32 {
        let base = if self.freq_hz > 0 {
            self.duty_ratio
        } else if self.digital_high {
            1.0
        } else {
            0.0
        };
        if self.active_low { 1.0 - base } else { base }
    }
}

impl Peripheral for PwmOutput {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "pwm-output".to_string(),
            category: self.role.clone(),
            description: format!("{} ({})", self.role, self.pin),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        match &self.pin {
            PinRef::Mcu(p) => {
                gpio.watch_pins.push(*p);
                gpio.pwm_pins.push(*p);
            }
            PinRef::Expander { device, pin } => {
                virtual_inputs.push((device.clone(), *pin));
            }
        }
        BusClaims {
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn on_gpio(
        &mut self,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.pin == PinRef::Mcu(pin) {
            self.digital_high = high;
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
            self.freq_hz = freq_hz;
            self.duty_ratio = duty_ratio.clamp(0.0, 1.0);
        }
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.pin.as_expander() == Some((device, pin)) {
            self.digital_high = high;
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
            self.duty_ratio = duty_ratio.clamp(0.0, 1.0);
            self.freq_hz = freq_hz;
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "pwm-output".to_string(),
            category: self.role.clone(),
            state: json!({
                "pin": self.pin.to_string(),
                "role": self.role,
                "level": self.effective_level(),
                "freq_hz": self.freq_hz,
            }),
        }
    }
}

/// Composite 3-channel RGB LED driven across separate PMIC/IOE pins (used in M5PaperMono).
pub struct RgbCompositeLed {
    id: String,
    red: Option<PinRef>,
    green: Option<PinRef>,
    blue: Option<PinRef>,
    rgb: [u8; 3],
}

impl RgbCompositeLed {
    pub fn new(
        id: String,
        red: Option<PinRef>,
        green: Option<PinRef>,
        blue: Option<PinRef>,
    ) -> Self {
        Self {
            id,
            red,
            green,
            blue,
            rgb: [0, 0, 0],
        }
    }
}

impl Peripheral for RgbCompositeLed {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "rgb-composite-led".to_string(),
            category: "led".to_string(),
            description: "Composite RGB Status LED".to_string(),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut virtual_inputs = Vec::new();
        for opt in [&self.red, &self.green, &self.blue] {
            if let Some(PinRef::Expander { device, pin }) = opt {
                virtual_inputs.push((device.clone(), *pin));
            }
        }
        BusClaims {
            virtual_inputs,
            ..Default::default()
        }
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        let v = if high { 255 } else { 0 };
        if self.red.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.rgb[0] = v;
        }
        if self.green.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.rgb[1] = v;
        }
        if self.blue.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.rgb[2] = v;
        }
    }

    fn on_virtual_pwm(
        &mut self,
        device: &str,
        pin: u8,
        duty_ratio: f32,
        _freq_hz: u32,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        let v = (duty_ratio.clamp(0.0, 1.0) * 255.0).round() as u8;
        if self.red.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.rgb[0] = v;
        }
        if self.green.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.rgb[1] = v;
        }
        if self.blue.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.rgb[2] = v;
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "rgb-composite-led".to_string(),
            category: "led".to_string(),
            state: json!({
                "leds": [self.rgb],
            }),
        }
    }
}
