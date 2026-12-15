use super::synth_sine_pcm;
use microemu_core::{
    AudioBuffer, BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest,
    I2sClaimSpec, Peripheral, PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Everest ES7210 4-Channel Microphone ADC (I2C 0x40 + I2S DIN, M5PaperColor & M5Stack-Chan).
pub struct Es7210 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    data_in: Option<u8>,
    power: Option<PinRef>,
    powered: bool,
    reg_ptr: u8,
    regs: [u8; 128],
    mic_buf: AudioBuffer,
    active: bool,
    last_push_ns: u64,
}

impl Es7210 {
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        data_in: Option<u8>,
        power: Option<PinRef>,
    ) -> Self {
        let mut regs = [0u8; 128];
        regs[0x3D] = 0x72; // Chip ID1
        regs[0x3E] = 0x10; // Chip ID0
        Self {
            id,
            address,
            sda,
            scl,
            data_in,
            power,
            powered: true,
            reg_ptr: 0,
            regs,
            mic_buf: AudioBuffer::new(48_000),
            active: false,
            last_push_ns: 0,
        }
    }
}

impl Peripheral for Es7210 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "es7210".to_string(),
            category: "audio".to_string(),
            description: format!("ES7210 4-Ch Mic ADC (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(PinRef::Mcu(p)) = self.power {
            gpio.watch_pins.push(p);
        }
        let mut i2s = Vec::new();
        if self.data_in.is_some() {
            i2s.push(I2sClaimSpec {
                data_out: None,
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
            ..Default::default()
        }
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(din) = self.data_in {
            if self.active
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

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = (self.reg_ptr as usize + i) & 0x7F;
                if !matches!(r, 0x3D | 0x3E) {
                    self.regs[r] = b;
                }
            }
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.regs[(self.reg_ptr as usize + i) & 0x7F]);
        }
        Some(out)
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
            kind: "es7210".to_string(),
            category: "audio".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "powered": self.powered,
                "active": self.active,
                "queued_mic_samples": self.mic_buf.len(),
            }),
        }
    }
}
