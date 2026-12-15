use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, Peripheral, PeripheralAction, PeripheralInfo,
    PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Physical Pushbutton wired to an MCU GPIO (active-low or active-high).
pub struct Button {
    id: String,
    label: String,
    pin: PinRef,
    active_high: bool,
    pressed: bool,
    release_at_ns: Option<u64>,
}

impl Button {
    pub fn new(id: String, label: Option<String>, pin: PinRef, active_high: bool) -> Self {
        let label = label.unwrap_or_else(|| id.clone());
        Self {
            id,
            label,
            pin,
            active_high,
            pressed: false,
            release_at_ns: None,
        }
    }

    fn drive_state(&self, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let level = if self.active_high {
            self.pressed
        } else {
            !self.pressed
        };
        if let PinRef::Mcu(p) = self.pin {
            actions.push(PeripheralAction::DriveGpio {
                pin: p,
                high: level,
                at_ns,
            });
        }
    }
}

impl Peripheral for Button {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "button".to_string(),
            category: "button".to_string(),
            description: format!("{} ({})", self.label, self.pin),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let PinRef::Mcu(p) = self.pin {
            gpio.drive_pins.push(p);
        }
        BusClaims {
            gpio,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.pressed = false;
        self.release_at_ns = None;
        self.drive_state(sim_time_ns, actions);
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if self.pressed {
            if let Some(t) = self.release_at_ns {
                if sim_time_ns >= t {
                    self.pressed = false;
                    self.release_at_ns = None;
                    self.drive_state(sim_time_ns, actions);
                }
            }
        }
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        match cmd {
            HostCommand::ButtonPress => {
                self.pressed = true;
                self.release_at_ns = None;
                self.drive_state(sim_time_ns, actions);
            }
            HostCommand::ButtonRelease => {
                self.pressed = false;
                self.release_at_ns = None;
                self.drive_state(sim_time_ns, actions);
            }
            HostCommand::ButtonClick { duration_ms } => {
                self.pressed = true;
                self.release_at_ns = Some(sim_time_ns + (duration_ms as u64) * 1_000_000);
                self.drive_state(sim_time_ns, actions);
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "button".to_string(),
            category: "button".to_string(),
            state: json!({
                "label": self.label,
                "pin": self.pin.to_string(),
                "active_high": self.active_high,
                "pressed": self.pressed,
            }),
        }
    }
}
