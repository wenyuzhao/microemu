use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, Peripheral, PeripheralAction, PeripheralInfo,
    PeripheralSnapshot,
};
use serde_json::json;

/// Infrared TX/RX Transceiver (NEC protocol encode/decode via GPIO edges & PulseDrive).
/// Used in M5PaperColor (IR TX) and M5Stack-Chan (IR TX GPIO 5, IRM56384 RX GPIO 10).
pub struct IrTransceiver {
    id: String,
    tx_pin: Option<u8>,
    rx_pin: Option<u8>,
    tx_frames: Vec<String>,
    rx_frames: Vec<String>,
}

impl IrTransceiver {
    pub fn new(id: String, tx_pin: Option<u8>, rx_pin: Option<u8>) -> Self {
        Self {
            id,
            tx_pin,
            rx_pin,
            tx_frames: Vec::new(),
            rx_frames: Vec::new(),
        }
    }

    /// Build NEC demodulated active-low pulse widths (in nanoseconds) for IRM56384 / VS1838B.
    pub fn encode_nec_pulses(address: u16, command: u8) -> Vec<u32> {
        let mut widths = Vec::with_capacity(68);
        // 9 ms mark (low), 4.5 ms space (high)
        widths.push(9_000_000);
        widths.push(4_500_000);

        let bytes = if address <= 0xFF {
            let a = address as u8;
            [a, !a, command, !command]
        } else {
            [
                (address & 0xFF) as u8,
                (address >> 8) as u8,
                command,
                !command,
            ]
        };

        for b in bytes {
            for bit in 0..8 {
                widths.push(562_500); // 562.5 us mark
                if ((b >> bit) & 1) != 0 {
                    widths.push(1_687_500); // logic '1': 1.6875 ms space
                } else {
                    widths.push(562_500); // logic '0': 562.5 us space
                }
            }
        }
        widths.push(562_500); // trailing stop mark
        widths
    }
}

impl Peripheral for IrTransceiver {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ir-transceiver".to_string(),
            category: "wireless".to_string(),
            description: format!(
                "IR Transceiver (TX={:?}, RX={:?})",
                self.tx_pin, self.rx_pin
            ),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(p) = self.tx_pin {
            gpio.edge_pins.push(p);
        }
        if let Some(p) = self.rx_pin {
            gpio.drive_pins.push(p);
        }
        BusClaims {
            gpio,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        // Demodulating IR receivers idle HIGH
        if let Some(rx) = self.rx_pin {
            actions.push(PeripheralAction::DriveGpio {
                pin: rx,
                high: true,
                at_ns: sim_time_ns,
            });
        }
    }

    fn on_gpio_edges(
        &mut self,
        pin: u8,
        _initial_high: bool,
        durations_ns: &[u32],
        _sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if self.tx_pin == Some(pin) && !durations_ns.is_empty() {
            let summary = format!(
                "{} edges ({} us total)",
                durations_ns.len(),
                durations_ns.iter().map(|&d| d as u64).sum::<u64>() / 1000
            );
            if self.tx_frames.len() >= 16 {
                self.tx_frames.remove(0);
            }
            self.tx_frames.push(summary.clone());
            actions.push(PeripheralAction::Log {
                source: self.id.clone(),
                message: format!("IR TX captured: {summary}"),
            });
        }
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::IrSendNec { address, command } = cmd
            && let Some(rx) = self.rx_pin
        {
            let durations_ns = Self::encode_nec_pulses(address, command);
            actions.push(PeripheralAction::DrivePulses {
                pin: rx,
                initial_high: false, // active-low mark first
                durations_ns,
                at_ns: sim_time_ns,
            });
            let desc = format!("NEC addr=0x{address:04X} cmd=0x{command:02X}");
            if self.rx_frames.len() >= 16 {
                self.rx_frames.remove(0);
            }
            self.rx_frames.push(desc);
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ir-transceiver".to_string(),
            category: "wireless".to_string(),
            state: json!({
                "tx_pin": self.tx_pin,
                "rx_pin": self.rx_pin,
                "tx_frames": self.tx_frames,
                "rx_frames": self.rx_frames,
            }),
        }
    }
}
