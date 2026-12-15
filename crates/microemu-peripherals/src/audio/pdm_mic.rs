use super::synth_sine_pcm;
use microemu_core::{
    AudioBuffer, BusClaims, HostCommand, I2sClaimSpec, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Digital PDM Microphone on I2S (used in M5PaperMono with M5IOE1 pin 12 enable).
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
        Self {
            id,
            data_in,
            power,
            powered: false,
            active: false,
            mic_buf: AudioBuffer::new(32_000),
            last_push_ns: 0,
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
        let mut virtual_inputs = Vec::new();
        if let Some(PinRef::Expander { device, pin }) = &self.power {
            virtual_inputs.push((device.clone(), *pin));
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
            virtual_inputs,
            ..Default::default()
        }
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(din) = self.data_in {
            if self.powered
                && self.active
                && !self.mic_buf.is_empty()
                && sim_time_ns.saturating_sub(self.last_push_ns) >= 10_000_000
            {
                self.last_push_ns = sim_time_ns;
                let samples = (self.mic_buf.format.sample_rate_hz / 100).max(160) as usize;
                let pcm_bytes = self.mic_buf.drain_le_bytes(samples);
                if !pcm_bytes.is_empty() {
                    actions.push(PeripheralAction::I2sIn {
                        data_in_pin: din,
                        pcm_bytes,
                        at_ns: sim_time_ns,
                    });
                }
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
        self.mic_buf.format.sample_rate_hz = sample_rate_hz;
        self.mic_buf.format.bits_per_sample = bits_per_sample;
        self.mic_buf.format.channels = channels;
        self.active = active;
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
            let pcm = synth_sine_pcm(freq_hz, self.mic_buf.format.sample_rate_hz, duration_ms);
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
                "queued_samples": self.mic_buf.len(),
            }),
        }
    }
}
