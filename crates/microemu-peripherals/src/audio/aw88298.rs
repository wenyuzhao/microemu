use microemu_core::{
    AudioBuffer, BusClaims, I2cClaimSpec, I2cTransferRequest, I2sClaimSpec, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// Awinic AW88298 16-bit I2S Smart Audio Amplifier (I2C 0x36, Chip ID 0x1852, M5Stack-Chan / CoreS3).
pub struct Aw88298 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    data_out: Option<u8>,
    reg_ptr: u8,
    regs: [u16; 128],
    speaker_buf: AudioBuffer,
}

impl Aw88298 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, data_out: Option<u8>) -> Self {
        let mut regs = [0u16; 128];
        regs[0x00] = 0x1852; // AW88298 Chip ID
        regs[0x01] = 0x0331; // SYSST: PLL locked, ready
        Self {
            id,
            address,
            sda,
            scl,
            data_out,
            reg_ptr: 0,
            regs,
            speaker_buf: AudioBuffer::new(48_000),
        }
    }
}

impl Peripheral for Aw88298 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "aw88298".to_string(),
            category: "audio".to_string(),
            description: format!("AW88298 Smart I2S Amplifier (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut i2s = Vec::new();
        if self.data_out.is_some() {
            i2s.push(I2sClaimSpec {
                data_out: self.data_out,
                data_in: None,
            });
        }
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            i2s,
            ..Default::default()
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            if req.write.len() >= 3 {
                let r = (self.reg_ptr as usize) & 0x7F;
                if r != 0x00 && r != 0x01 {
                    self.regs[r] = u16::from_be_bytes([req.write[1], req.write[2]]);
                }
            }
        }
        if req.read_len == 0 {
            return Some(Vec::new());
        }
        let b = self.regs[(self.reg_ptr as usize) & 0x7F].to_be_bytes();
        let mut out = vec![0u8; req.read_len];
        for (i, dst) in out.iter_mut().enumerate() {
            *dst = b[i % 2];
        }
        Some(out)
    }

    fn on_i2s_format(
        &mut self,
        _data_pin: u8,
        sample_rate_hz: u32,
        bits_per_sample: u8,
        channels: u8,
        _active: bool,
    ) {
        self.speaker_buf.format.sample_rate_hz = sample_rate_hz;
        self.speaker_buf.format.bits_per_sample = bits_per_sample;
        self.speaker_buf.format.channels = channels;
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

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "aw88298".to_string(),
            category: "audio".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "speaker_rms": self.speaker_buf.rms_level(),
                "speaker_samples": self.speaker_buf.total_samples_written,
                "sample_rate_hz": self.speaker_buf.format.sample_rate_hz,
            }),
        }
    }
}
