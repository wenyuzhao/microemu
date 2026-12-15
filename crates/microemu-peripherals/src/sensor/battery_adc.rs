use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, Peripheral, PeripheralAction, PeripheralInfo,
    PeripheralSnapshot,
};
use serde_json::json;

/// Resistive Voltage-Divider Battery ADC + Charger Status GPIO (M5PaperS3, EEGOREAD A4 fallback).
pub struct BatteryAdc {
    id: String,
    adc_pin: u8,
    divider: f32,
    battery_mv: u16,
    chg_stat_pin: Option<u8>,
    chg_stat_active_high: bool,
    charging: bool,
}

impl BatteryAdc {
    pub fn new(
        id: String,
        adc_pin: u8,
        divider: f32,
        battery_mv: u16,
        chg_stat_pin: Option<u8>,
        chg_stat_active_high: bool,
        charging: bool,
    ) -> Self {
        Self {
            id,
            adc_pin,
            divider: divider.max(0.1),
            battery_mv,
            chg_stat_pin,
            chg_stat_active_high,
            charging,
        }
    }

    fn drive_outputs(&self, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let pin_mv = ((self.battery_mv as f32) / self.divider).round() as u32;
        actions.push(PeripheralAction::DriveAnalogMv {
            pin: self.adc_pin,
            mv: pin_mv,
            at_ns,
        });
        if let Some(pin) = self.chg_stat_pin {
            let level = if self.chg_stat_active_high {
                self.charging
            } else {
                !self.charging
            };
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: level,
                at_ns,
            });
        }
    }
}

impl Peripheral for BatteryAdc {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "battery-adc".to_string(),
            category: "pmic".to_string(),
            description: format!("Battery ADC (GPIO {}) + Charger Status", self.adc_pin),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(p) = self.chg_stat_pin {
            gpio.drive_pins.push(p);
        }
        BusClaims {
            analog_pins: vec![self.adc_pin],
            gpio,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.drive_outputs(sim_time_ns, actions);
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::SetBattery {
            voltage_mv,
            charging,
            ..
        } = cmd
        {
            self.battery_mv = voltage_mv;
            self.charging = charging;
            self.drive_outputs(sim_time_ns, actions);
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "battery-adc".to_string(),
            category: "pmic".to_string(),
            state: json!({
                "adc_pin": self.adc_pin,
                "battery_mv": self.battery_mv,
                "pin_mv": ((self.battery_mv as f32) / self.divider).round() as u32,
                "charging": self.charging,
            }),
        }
    }
}
