use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub bits_per_sample: u8,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            sample_rate_hz: 16_000,
            channels: 1,
            bits_per_sample: 16,
        }
    }
}

/// Bounded PCM sample ring buffer for speaker capture or microphone injection.
#[derive(Debug, Clone)]
pub struct AudioBuffer {
    pub format: AudioFormat,
    samples: VecDeque<i16>,
    max_samples: usize,
    pub total_samples_written: u64,
}

impl AudioBuffer {
    pub fn new(max_samples: usize) -> Self {
        Self {
            format: AudioFormat::default(),
            samples: VecDeque::with_capacity(max_samples.min(65536)),
            max_samples,
            total_samples_written: 0,
        }
    }

    pub fn push_le_bytes(&mut self, bytes: &[u8]) {
        for chunk in bytes.as_chunks::<2>().0 {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]);
            if self.samples.len() >= self.max_samples {
                self.samples.pop_front();
            }
            self.samples.push_back(s);
            self.total_samples_written += 1;
        }
    }

    pub fn push_samples(&mut self, data: &[i16]) {
        for &s in data {
            if self.samples.len() >= self.max_samples {
                self.samples.pop_front();
            }
            self.samples.push_back(s);
            self.total_samples_written += 1;
        }
    }

    pub fn drain_le_bytes(&mut self, max_samples: usize) -> Vec<u8> {
        let n = max_samples.min(self.samples.len());
        let mut out = Vec::with_capacity(n * 2);
        for _ in 0..n {
            if let Some(s) = self.samples.pop_front() {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        out
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn rms_level(&self) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let n = self.samples.len().min(512);
        let sum_sq: f64 = self
            .samples
            .iter()
            .rev()
            .take(n)
            .map(|&s| (s as f64 / 32768.0).powi(2))
            .sum();
        (sum_sq / n as f64).sqrt() as f32
    }
}
