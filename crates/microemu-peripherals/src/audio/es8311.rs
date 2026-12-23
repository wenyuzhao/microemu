use super::synth_sine_pcm;
use microemu_core::{
    AudioBuffer, BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest,
    I2sClaimSpec, Peripheral, PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Everest ES8311 Low-Power Mono Audio Codec (I2C 0x18/0x19 + I2S DAC/ADC, M5PaperColor & M5StopWatch).
pub struct Es8311 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    data_out: Option<u8>,
    data_in: Option<u8>,
    power: Option<PinRef>,
    pa_en: Option<PinRef>,
    powered: bool,
    pa_enabled: bool,
    reg_ptr: u8,
    regs: [u8; 256],
    speaker_buf: AudioBuffer,
    mic_buf: AudioBuffer,
    i2s_rx_active: bool,
    last_mic_push_ns: u64,
}

impl Es8311 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        data_out: Option<u8>,
        data_in: Option<u8>,
        power: Option<PinRef>,
        pa_en: Option<PinRef>,
    ) -> Self {
        let mut regs = [0u8; 256];
        regs[0xFD] = 0x83; // Chip ID1
        regs[0xFE] = 0x11; // Chip ID2
        regs[0xFF] = 0x00; // Chip version
        regs[0x32] = 0xBF; // 0 dB DAC volume
        Self {
            id,
            address,
            sda,
            scl,
            data_out,
            data_in,
            power,
            pa_en,
            powered: true,
            pa_enabled: false,
            reg_ptr: 0,
            regs,
            speaker_buf: AudioBuffer::new(48_000),
            mic_buf: AudioBuffer::new(48_000),
            i2s_rx_active: false,
            last_mic_push_ns: 0,
        }
    }
}

impl Peripheral for Es8311 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "es8311".to_string(),
            category: "audio".to_string(),
            description: format!("ES8311 Audio Codec (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        for p in [&self.power, &self.pa_en].into_iter().flatten() {
            match p {
                PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
            }
        }
        let mut i2s = Vec::new();
        if self.data_out.is_some() || self.data_in.is_some() {
            i2s.push(I2sClaimSpec {
                data_out: self.data_out,
                data_in: self.data_in,
            });
        }
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            i2s,
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(din) = self.data_in
            && self.powered
            && self.i2s_rx_active
            && !self.mic_buf.is_empty()
            && (self.last_mic_push_ns == 0
                || sim_time_ns.saturating_sub(self.last_mic_push_ns) >= 10_000_000)
        {
            let sr = if self.mic_buf.format.sample_rate_hz == 0 {
                16_000
            } else {
                self.mic_buf.format.sample_rate_hz
            };
            let samples = if self.last_mic_push_ns == 0 {
                (sr / 100).max(160) as usize
            } else {
                let elapsed_ns = sim_time_ns.saturating_sub(self.last_mic_push_ns);
                let due = ((elapsed_ns as u128 * sr as u128) / 1_000_000_000) as usize;
                due.max((sr / 100).max(160) as usize)
                    .min((sr / 5).max(3200) as usize)
            };
            self.last_mic_push_ns = sim_time_ns;
            let mut pcm_bytes = self.mic_buf.drain_le_bytes(samples);
            if self.mic_buf.format.channels == 2 {
                let mut stereo = Vec::with_capacity(pcm_bytes.len() * 2);
                for frame in pcm_bytes.as_chunks::<2>().0 {
                    stereo.extend_from_slice(frame);
                    stereo.extend_from_slice(frame);
                }
                pcm_bytes = stereo;
            }
            if !pcm_bytes.is_empty() {
                actions.push(PeripheralAction::I2sIn {
                    data_in_pin: din,
                    pcm_bytes,
                    at_ns: sim_time_ns,
                });
            }
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = self.reg_ptr.wrapping_add(i as u8);
                if r < 0xFD {
                    self.regs[r as usize] = b;
                }
            }
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.regs[self.reg_ptr.wrapping_add(i as u8) as usize]);
        }
        Some(out)
    }

    fn on_i2s_format(
        &mut self,
        data_pin: u8,
        sample_rate_hz: u32,
        bits_per_sample: u8,
        channels: u8,
        active: bool,
    ) {
        if Some(data_pin) == self.data_out {
            self.speaker_buf.format.sample_rate_hz = sample_rate_hz;
            self.speaker_buf.format.bits_per_sample = bits_per_sample;
            self.speaker_buf.format.channels = channels;
        }
        if Some(data_pin) == self.data_in {
            if sample_rate_hz > 0 {
                self.mic_buf.format.sample_rate_hz = sample_rate_hz;
            }
            if bits_per_sample > 0 {
                self.mic_buf.format.bits_per_sample = bits_per_sample;
            }
            if channels > 0 {
                self.mic_buf.format.channels = channels;
            }
            self.i2s_rx_active = active;
            if active {
                self.last_mic_push_ns = 0;
            }
        }
    }

    fn on_i2s_out(
        &mut self,
        _data_out_pin: u8,
        pcm_bytes: &[u8],
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        self.speaker_buf.push_le_bytes(pcm_bytes);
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
        if self.pa_en == Some(PinRef::Mcu(pin)) {
            self.pa_enabled = high;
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
        if self.pa_en.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.pa_enabled = high;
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
            let sr = if self.mic_buf.format.sample_rate_hz == 0 {
                16_000
            } else {
                self.mic_buf.format.sample_rate_hz
            };
            let pcm = synth_sine_pcm(freq_hz, sr, duration_ms);
            self.mic_buf.push_samples(&pcm);
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "es8311".to_string(),
            category: "audio".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "powered": self.powered,
                "pa_enabled": self.pa_enabled,
                "dac_volume_reg": self.regs[0x32],
                "speaker_rms": self.speaker_buf.rms_level(),
                "speaker_samples": self.speaker_buf.total_samples_written,
                "sample_rate_hz": self.speaker_buf.format.sample_rate_hz,
                "i2s_rx_active": self.i2s_rx_active,
                "queued_mic_samples": self.mic_buf.len(),
            }),
        }
    }
}
