pub mod aw88298;
pub mod buzzer;
pub mod es7210;
pub mod es8311;
pub mod pdm_mic;

pub use aw88298::Aw88298;
pub use buzzer::Buzzer;
pub use es7210::Es7210;
pub use es8311::Es8311;
pub use pdm_mic::PdmMic;

pub(crate) fn synth_sine_pcm(freq_hz: f32, sample_rate_hz: u32, duration_ms: u32) -> Vec<i16> {
    let count = ((sample_rate_hz as u64) * (duration_ms as u64) / 1000) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let t = i as f32 / sample_rate_hz.max(1) as f32;
        let v = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * 12000.0;
        out.push(v as i16);
    }
    out
}
