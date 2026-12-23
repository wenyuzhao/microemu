use super::synth_sine_pcm;
use microemu_core::{
    AudioBuffer, BusClaims, GpioClaimSpec, HostCommand, I2sClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

const DEFAULT_SAMPLE_RATE_HZ: u32 = 16_000;

/// Digital PDM Microphone on I2S (used in M5PaperMono with M5IOE1 pin 12 enable
/// and Seeed reTerminal Sticky with MCU GPIO 38 enable).
pub struct PdmMic {
    id: String,
    data_in: Option<u8>,
    power: Option<PinRef>,
    powered: bool,
    active: bool,
    mic_buf: AudioBuffer,
    last_push_ns: u64,
}

impl PdmMic {
    pub fn new(id: String, data_in: Option<u8>, power: Option<PinRef>) -> Self {
        let powered = !matches!(power, Some(PinRef::Expander { .. }));
        Self {
            id,
            data_in,
            power,
            powered,
            active: false,
            mic_buf: AudioBuffer::new(32_000),
            last_push_ns: 0,
        }
    }

    fn effective_sample_rate(&self) -> u32 {
        if self.mic_buf.format.sample_rate_hz == 0 {
            DEFAULT_SAMPLE_RATE_HZ
        } else {
            self.mic_buf.format.sample_rate_hz
        }
    }
}

impl Peripheral for PdmMic {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "pdm-mic".to_string(),
            category: "audio".to_string(),
            description: "Digital PDM Microphone".to_string(),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        match &self.power {
            Some(PinRef::Mcu(p)) => gpio.watch_pins.push(*p),
            Some(PinRef::Expander { device, pin }) => {
                virtual_inputs.push((device.clone(), *pin));
            }
            None => {}
        }
        let mut i2s = Vec::new();
        if self.data_in.is_some() {
            i2s.push(I2sClaimSpec {
                data_out: None,
                data_in: self.data_in,
            });
        }
        BusClaims {
            i2s,
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(din) = self.data_in
            && self.powered
            && self.active
            && !self.mic_buf.is_empty()
            && (self.last_push_ns == 0
                || sim_time_ns.saturating_sub(self.last_push_ns) >= 10_000_000)
        {
            let sr = self.effective_sample_rate();
            let chunk_samples = if self.last_push_ns == 0 {
                (sr / 100).max(160) as usize
            } else {
                let elapsed_ns = sim_time_ns.saturating_sub(self.last_push_ns);
                let due = ((elapsed_ns as u128 * sr as u128) / 1_000_000_000) as usize;
                due.max((sr / 100).max(160) as usize)
                    .min((sr / 5).max(3200) as usize)
            };
            self.last_push_ns = sim_time_ns;
            let pcm_bytes = self.mic_buf.drain_le_bytes(chunk_samples);
            if !pcm_bytes.is_empty() {
                actions.push(PeripheralAction::I2sIn {
                    data_in_pin: din,
                    pcm_bytes,
                    at_ns: sim_time_ns,
                });
            }
        }
    }

    fn on_i2s_format(
        &mut self,
        _data_pin: u8,
        sample_rate_hz: u32,
        bits_per_sample: u8,
        channels: u8,
        active: bool,
    ) {
        if sample_rate_hz > 0 {
            self.mic_buf.format.sample_rate_hz = sample_rate_hz;
        }
        if bits_per_sample > 0 {
            self.mic_buf.format.bits_per_sample = bits_per_sample;
        }
        if channels > 0 {
            self.mic_buf.format.channels = channels;
        }
        self.active = active;
        if active {
            self.last_push_ns = 0;
        }
    }

    fn on_gpio(
        &mut self,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.power == Some(PinRef::Mcu(pin)) {
            self.powered = high;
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
        if self.power.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.powered = high;
        }
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::MicInjectTone {
            freq_hz,
            duration_ms,
        } = cmd
        {
            let pcm = synth_sine_pcm(freq_hz, self.effective_sample_rate(), duration_ms);
            self.mic_buf.push_samples(&pcm);
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "pdm-mic".to_string(),
            category: "audio".to_string(),
            state: json!({
                "powered": self.powered,
                "active": self.active,
                "sample_rate_hz": self.effective_sample_rate(),
                "queued_samples": self.mic_buf.len(),
            }),
        }
    }
}
