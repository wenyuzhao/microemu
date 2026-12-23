use crate::bus::{BusClaims, I2cTransferRequest, PeripheralAction, SpiTransferRequest};
use crate::framebuffer::Framebuffer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Static metadata describing a peripheral instance on a board.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeripheralInfo {
    pub id: String,
    pub kind: String,
    pub category: String,
    pub description: String,
}

/// Snapshot of a peripheral's current observable state (for UI / REST API / tests).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeripheralSnapshot {
    pub id: String,
    pub kind: String,
    pub category: String,
    pub state: Value,
}

/// Interactive command sent by the host (UI, CLI, test harness) to a specific peripheral.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HostCommand {
    /// Touch panel interaction (down/move/up/tap).
    TouchDown {
        x: u16,
        y: u16,
        id: u8,
    },
    TouchMove {
        x: u16,
        y: u16,
        id: u8,
    },
    TouchUp {
        id: u8,
    },
    TouchTap {
        x: u16,
        y: u16,
        duration_ms: u32,
    },
    /// Multi-zone capacitive touch (e.g. Stack-Chan Si12T zones 0..2).
    TouchZone {
        zone: u8,
        intensity: u8,
    },
    /// Physical push button control.
    ButtonPress,
    ButtonRelease,
    ButtonClick {
        duration_ms: u32,
    },
    /// IMU sensor overrides (accel in g, gyro in dps).
    SetImu {
        ax: f32,
        ay: f32,
        az: f32,
        gx: f32,
        gy: f32,
        gz: f32,
    },
    /// Magnetometer override (microtesla).
    SetMag {
        mx: f32,
        my: f32,
        mz: f32,
    },
    /// Temperature & humidity sensor override.
    SetEnvironment {
        temp_c: f32,
        humidity_pct: f32,
    },
    /// Ambient light (lux) & proximity override.
    SetLightProx {
        lux: f32,
        proximity: u16,
    },
    /// Battery state override (millivolts, percent, charging).
    SetBattery {
        voltage_mv: u16,
        percent: u8,
        charging: bool,
        vbus_present: bool,
    },
    /// Inject a LoRa packet into SX1262 RX buffer and raise DIO1 IRQ.
    LoraInjectRx {
        payload: Vec<u8>,
        rssi: i16,
        snr: i8,
    },
    /// Present or remove an NFC tag to ST25R3916.
    NfcTagPresent {
        uid: Vec<u8>,
        ndef_text: Option<String>,
    },
    NfcTagRemove,
    /// Inject an IR NEC frame (address, command) into an IR receiver.
    IrSendNec {
        address: u16,
        command: u8,
    },
    /// Inject audio samples (PCM i16 mono) into a microphone peripheral.
    MicInjectTone {
        freq_hz: f32,
        duration_ms: u32,
    },
    /// Set camera synthetic pattern or raw RGB565 frame.
    CameraSetPattern {
        pattern: String,
    },
    /// Generic JSON parameter command for extensibility.
    Custom {
        action: String,
        args: Value,
    },
}

/// Core abstraction implemented by every virtual peripheral IC in `microemu`.
///
/// Peripherals are completely decoupled from any specific board TOML or CPU architecture.
/// They declare their bus claims via `claims()` and react to bus transactions, GPIO edges,
/// PWM changes, UART bytes, I2S audio, virtual expander pins, and host UI commands.
pub trait Peripheral: Send {
    fn info(&self) -> PeripheralInfo;

    fn claims(&self) -> BusClaims;

    /// Called once on initial connect and on every chip reset.
    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let _ = (sim_time_ns, actions);
    }

    /// Periodic tick synchronized with `esp-emu`'s virtual `ClockSync` time.
    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        let _ = (sim_time_ns, actions);
    }

    /// Handle an I2C transaction directed to a claimed `(sda, scl, address)`.
    /// Returns `Some(read_bytes)` to ACK, or `None` to NACK.
    fn on_i2c(
        &mut self,
        _req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        None
    }

    /// Handle an SPI / QSPI transfer directed to a claimed chip select.
    /// Returns `Some(rx_bytes)` to answer.
    fn on_spi(
        &mut self,
        _req: &SpiTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        None
    }

    /// Called when a watched MCU GPIO changes level.
    fn on_gpio(
        &mut self,
        _pin: u8,
        _high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when a run of edges (e.g. RMT WS2812 / IR TX / 1-Wire) arrives on an edge pin.
    fn on_gpio_edges(
        &mut self,
        _pin: u8,
        _initial_high: bool,
        _durations_ns: &[u32],
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when PWM state changes on a claimed `pwm_pins` pad.
    fn on_pwm(
        &mut self,
        _pin: u8,
        _freq_hz: u32,
        _duty_ratio: f32,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when the MCU transmits bytes on a claimed UART TX pin.
    fn on_uart_tx(
        &mut self,
        _tx_pin: u8,
        _data: &[u8],
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when I2S format changes on a claimed I2S pad.
    fn on_i2s_format(
        &mut self,
        _data_pin: u8,
        _sample_rate_hz: u32,
        _bits_per_sample: u8,
        _channels: u8,
        _active: bool,
    ) {
    }

    /// Called when the MCU outputs I2S PCM bytes to a claimed `data_out` pad.
    fn on_i2s_out(
        &mut self,
        _data_out_pin: u8,
        _pcm_bytes: &[u8],
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when the MCU DVP camera receiver starts/stops capturing.
    fn on_dvp_format(
        &mut self,
        _pclk_pin: u8,
        _active: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when a parallel LCD bus write arrives (e.g. ED047TC1 8-bit parallel EPD).
    fn on_parallel_write(
        &mut self,
        _data: &[u8],
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when an upstream PMIC or I/O expander changes a virtual pin this peripheral listens to.
    fn on_virtual_pin(
        &mut self,
        _device: &str,
        _pin: u8,
        _high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Called when an upstream PMIC or I/O expander changes a virtual PWM output.
    fn on_virtual_pwm(
        &mut self,
        _device: &str,
        _pin: u8,
        _duty_ratio: f32,
        _freq_hz: u32,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Handle an interactive command from the host UI, CLI, or test suite.
    fn on_host_command(
        &mut self,
        _cmd: HostCommand,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
    }

    /// Optional display framebuffer exposed by display peripherals.
    fn framebuffer(&self) -> Option<&Framebuffer> {
        None
    }

    /// Current observable state for UI / diagnostics / assertions.
    fn snapshot(&self) -> PeripheralSnapshot;
}
