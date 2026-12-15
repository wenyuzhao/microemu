use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A reference to either a native MCU GPIO pin or a virtual pin on an I/O expander / PMIC.
///
/// In TOML configs, this accepts either an integer (`16`) or a string (`"gpio:16"`, `"ioe1:5"`, `"pm1:2"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PinRef {
    Mcu(u8),
    Expander { device: String, pin: u8 },
}

impl PinRef {
    pub fn as_mcu(&self) -> Option<u8> {
        match self {
            PinRef::Mcu(p) => Some(*p),
            PinRef::Expander { .. } => None,
        }
    }

    pub fn as_expander(&self) -> Option<(&str, u8)> {
        match self {
            PinRef::Expander { device, pin } => Some((device.as_str(), *pin)),
            PinRef::Mcu(_) => None,
        }
    }
}

impl fmt::Display for PinRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PinRef::Mcu(p) => write!(f, "gpio:{p}"),
            PinRef::Expander { device, pin } => write!(f, "{device}:{pin}"),
        }
    }
}

impl FromStr for PinRef {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if let Ok(pin) = s.parse::<u8>() {
            return Ok(PinRef::Mcu(pin));
        }
        if let Some((prefix, rest)) = s.split_once(':') {
            let pin = rest
                .trim()
                .parse::<u8>()
                .map_err(|e| format!("invalid pin number in '{s}': {e}"))?;
            if prefix.eq_ignore_ascii_case("gpio") || prefix.eq_ignore_ascii_case("mcu") {
                return Ok(PinRef::Mcu(pin));
            }
            if prefix.is_empty() {
                return Err(format!("empty expander name in '{s}'"));
            }
            return Ok(PinRef::Expander {
                device: prefix.to_string(),
                pin,
            });
        }
        Err(format!(
            "invalid pin ref '{s}': expected integer GPIO or '<device>:<pin>'"
        ))
    }
}

impl Serialize for PinRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            PinRef::Mcu(p) => serializer.serialize_u8(*p),
            PinRef::Expander { device, pin } => serializer.serialize_str(&format!("{device}:{pin}")),
        }
    }
}

impl<'de> Deserialize<'de> for PinRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct PinRefVisitor;
        impl<'de> serde::de::Visitor<'de> for PinRefVisitor {
            type Value = PinRef;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "an integer GPIO number or '<device>:<pin>' string")
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<PinRef, E> {
                u8::try_from(v)
                    .map(PinRef::Mcu)
                    .map_err(|_| E::custom(format!("GPIO number out of range: {v}")))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<PinRef, E> {
                u8::try_from(v)
                    .map(PinRef::Mcu)
                    .map_err(|_| E::custom(format!("GPIO number out of range: {v}")))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<PinRef, E> {
                PinRef::from_str(v).map_err(E::custom)
            }
        }
        deserializer.deserialize_any(PinRefVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I2cClaimSpec {
    pub address: u8,
    pub sda: u8,
    pub scl: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiClaimSpec {
    pub cs: u8,
    pub clk: Option<u8>,
    pub mosi: Option<u8>,
    pub miso: Option<u8>,
    pub wp: Option<u8>,
    pub hd: Option<u8>,
    pub cs_active_high: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UartClaimSpec {
    pub tx: u8,
    pub rx: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I2sClaimSpec {
    pub data_out: Option<u8>,
    pub data_in: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvpClaimSpec {
    pub data_pins: [u8; 8],
    pub pclk: u8,
    pub vsync: u8,
    pub href: u8,
    pub xclk: Option<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpioClaimSpec {
    pub drive_pins: Vec<u8>,
    pub watch_pins: Vec<u8>,
    pub pwm_pins: Vec<u8>,
    pub edge_pins: Vec<u8>,
}

/// Hardware bus claims a peripheral declares during machine wiring.
#[derive(Debug, Clone, Default)]
pub struct BusClaims {
    pub i2c: Vec<I2cClaimSpec>,
    pub spi: Vec<SpiClaimSpec>,
    pub uart: Vec<UartClaimSpec>,
    pub i2s: Vec<I2sClaimSpec>,
    pub dvp: Vec<DvpClaimSpec>,
    pub gpio: GpioClaimSpec,
    pub analog_pins: Vec<u8>,
    pub claim_en: bool,
    /// Virtual pins on PMIC / I/O expanders that this peripheral listens to.
    pub virtual_inputs: Vec<(String, u8)>,
}

/// Normalized I2C transaction passed from the bus transport to a peripheral.
#[derive(Debug, Clone)]
pub struct I2cTransferRequest {
    pub address: u8,
    pub sda: u8,
    pub scl: u8,
    pub write: Vec<u8>,
    pub read_len: usize,
    pub sim_time_ns: u64,
}

/// Normalized SPI / QSPI transfer passed from the bus transport to a peripheral.
#[derive(Debug, Clone)]
pub struct SpiTransferRequest {
    pub cs_pin: u8,
    pub tx: Vec<u8>,
    pub rx_len: usize,
    pub gpio_levels: u64,
    pub cmd: Option<u32>,
    pub cmd_bits: u32,
    pub addr: Option<u64>,
    pub addr_bits: u32,
    pub dummy_bits: u32,
    pub cs_held: bool,
    pub sim_time_ns: u64,
}

/// Outbound actions a peripheral emits back to the emulator bus or virtual expander graph.
#[derive(Debug, Clone)]
pub enum PeripheralAction {
    /// Drive a native MCU GPIO pin (`level`: true=high, false=low).
    DriveGpio {
        pin: u8,
        high: bool,
        at_ns: u64,
    },
    /// Emit a timed pulse train (e.g. IR NEC signal) on a native MCU GPIO pin.
    DrivePulses {
        pin: u8,
        initial_high: bool,
        durations_ns: Vec<u32>,
        at_ns: u64,
    },
    /// Drive an analog voltage (in millivolts) onto an ADC GPIO pin.
    DriveAnalogMv {
        pin: u8,
        mv: u32,
        at_ns: u64,
    },
    /// Send bytes into an MCU UART RX line (e.g. SCS0009 servo reply packet).
    UartRx {
        rx_pin: u8,
        data: Vec<u8>,
        at_ns: u64,
    },
    /// Push PCM audio samples (16-bit LE) into an MCU I2S data_in pad.
    I2sIn {
        data_in_pin: u8,
        pcm_bytes: Vec<u8>,
        at_ns: u64,
    },
    /// Push a video frame to the MCU DVP camera receiver.
    CamFrame {
        pclk_pin: u8,
        width: u32,
        height: u32,
        fourcc: [u8; 4],
        data: Vec<u8>,
        at_ns: u64,
    },
    /// Drive the chip's EN (CHIP_PU) reset pin.
    DriveEn {
        high: bool,
        at_ns: u64,
    },
    /// Propagate a virtual pin state change from an I/O expander or PMIC to downstream peripherals.
    VirtualPinChanged {
        device: String,
        pin: u8,
        high: bool,
    },
    /// Propagate a virtual PWM duty/frequency change from an I/O expander or PMIC.
    VirtualPwmChanged {
        device: String,
        pin: u8,
        duty_ratio: f32,
        freq_hz: u32,
    },
    /// Log a structured hardware event (for UI event log / tracing).
    Log {
        source: String,
        message: String,
    },
}
