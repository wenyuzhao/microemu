use crate::{
    boards::{CodecKind, MicKind},
    codec::{isqrt_u64, sin_q15, uart_emit_chunk},
    hw::BoardContext,
};
use alloc::{format, string::String};
use esp_hal::{
    Blocking,
    dma::{DmaDescriptor, DmaRxBuf, DmaTxBuf, aligned::DmaAlignedMut},
    gpio::AnyPin,
    i2s::{
        master::{Channels, DataFormat, I2s, TdmConfig},
        pdm::{PdmConfig, PdmRxConfig, PdmSlotMode},
    },
    peripherals::{DMA_CH0, I2S0},
    time::Rate,
    uart::Uart,
};

const SAMPLE_RATE: u32 = 16_000;
const MAX_SAMPLES: usize = 8_000; // 16 KiB @ 16-bit mono = 500 ms
const DMA_BYTES: usize = 1024;

#[repr(align(4))]
struct AlignedBytes([u8; DMA_BYTES]);
#[repr(align(4))]
struct AlignedDesc([DmaDescriptor; 2]);

static mut DMA_TX_MEM: AlignedBytes = AlignedBytes([0; DMA_BYTES]);
static mut DMA_TX_DESC: AlignedDesc = AlignedDesc([DmaDescriptor::EMPTY; 2]);
static mut DMA_RX_MEM: AlignedBytes = AlignedBytes([0; DMA_BYTES]);
static mut DMA_RX_DESC: AlignedDesc = AlignedDesc([DmaDescriptor::EMPTY; 2]);

fn init_codec_i2c(ctx: &BoardContext) -> Result<(), String> {
    let c = ctx
        .board
        .codec
        .ok_or_else(|| String::from("board has no audio codec"))?;
    if let Some(pwr) = c.power {
        let _ = ctx.set_pin_ref(pwr, true);
        ctx.delay.delay_millis(2);
    }
    if let Some(pa) = c.pa_en {
        let _ = ctx.set_pin_ref(pa, true);
    }
    match c.kind {
        CodecKind::Es8311 => {
            let _ = ctx.i2c_write_reg(c.i2c_bus, c.addr, 0x00, &[0x80]); // CSM power on
            let _ = ctx.i2c_write_reg(c.i2c_bus, c.addr, 0x01, &[0xBF]); // Clocks on
            let _ = ctx.i2c_write_reg(c.i2c_bus, c.addr, 0x12, &[0x00]); // DAC power on
            let _ = ctx.i2c_write_reg(c.i2c_bus, c.addr, 0x32, &[0xBF]); // 0 dB volume
        }
        CodecKind::Aw88298 => {
            let _ = ctx.i2c_write_reg(c.i2c_bus, c.addr, 0x04, &[0x40, 0x40]);
        }
    }
    Ok(())
}

fn init_mic_i2c(ctx: &BoardContext) -> Result<(), String> {
    let m = ctx
        .board
        .mic
        .ok_or_else(|| String::from("board has no microphone"))?;
    if let Some(pwr) = m.power {
        let _ = ctx.set_pin_ref(pwr, true);
        ctx.delay.delay_millis(2);
    }
    match m.kind {
        MicKind::Es7210 => {
            if let (Some(bus), Some(addr)) = (m.i2c_bus, m.addr) {
                let _ = ctx.i2c_write_reg(bus, addr, 0x00, &[0x32]);
                let _ = ctx.i2c_write_reg(bus, addr, 0x01, &[0x20]);
                let _ = ctx.i2c_write_reg(bus, addr, 0x40, &[0x42]);
            }
        }
        MicKind::Es8311 => {
            if let (Some(bus), Some(addr)) = (m.i2c_bus, m.addr) {
                let _ = ctx.i2c_write_reg(bus, addr, 0x00, &[0x80]);
                let _ = ctx.i2c_write_reg(bus, addr, 0x14, &[0x1A]);
            }
        }
        MicKind::PdmMic => {}
    }
    Ok(())
}

fn compute_stats(samples: &[i16]) -> (u32, u16) {
    if samples.is_empty() {
        return (0, 0);
    }
    let mut sum_sq: u64 = 0;
    let mut peak: u16 = 0;
    for &s in samples {
        let a = s.unsigned_abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (a as u64) * (a as u64);
    }
    let rms = isqrt_u64(sum_sq / samples.len() as u64) as u32;
    (rms, peak)
}

pub fn audio_tone(ctx: &mut BoardContext, freq_hz: u32, duration_ms: u32) -> Result<String, String> {
    let codec = ctx
        .board
        .codec
        .ok_or_else(|| String::from("board has no audio codec"))?;
    let dout = codec
        .i2s
        .dout
        .ok_or_else(|| String::from("codec has no I2S DOUT pin"))?;
    let bclk = codec
        .i2s
        .bclk
        .ok_or_else(|| String::from("codec has no I2S BCLK pin"))?;
    let freq = freq_hz.clamp(20, 8_000);
    let n_samples = ((SAMPLE_RATE as u64 * duration_ms as u64) / 1000)
        .clamp(160, MAX_SAMPLES as u64) as usize;

    init_codec_i2c(ctx)?;

    ctx.audio.sample_rate = SAMPLE_RATE;
    ctx.audio.tx_freq_hz = freq;
    ctx.audio.tx_samples.clear();
    ctx.audio.tx_samples.reserve(n_samples);
    let phase_step = ((freq as u64) << 16) / SAMPLE_RATE as u64;
    let mut phase: u64 = 0;
    for _ in 0..n_samples {
        let s = ((sin_q15((phase & 0xFFFF) as u16) as i32 * 16_000) / 32_767) as i16;
        ctx.audio.tx_samples.push(s);
        phase = phase.wrapping_add(phase_step);
    }
    let (rms, peak) = compute_stats(&ctx.audio.tx_samples);

    // SAFETY: Single-threaded bare-metal REPL; DMA transfer completes synchronously before return.
    unsafe {
        let desc = DmaAlignedMut::new_unchecked(&mut (&mut (*(&raw mut DMA_TX_DESC)).0)[..]);
        let mem = DmaAlignedMut::new_unchecked(&mut (&mut (*(&raw mut DMA_TX_MEM)).0)[..]);
        let mut dma_tx =
            DmaTxBuf::new(desc, mem).map_err(|_| String::from("dma tx buf failed"))?;

        let cfg = TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(SAMPLE_RATE))
            .with_channels(Channels::STEREO)
            .with_data_format(DataFormat::Data16Channel16);
        let i2s = I2s::new(I2S0::steal(), DMA_CH0::steal(), cfg)
            .map_err(|_| String::from("i2s init failed"))?;
        let i2s = if let Some(mclk) = codec.i2s.mclk {
            i2s.with_mclk(AnyPin::steal(mclk))
        } else {
            i2s
        };
        let mut tx = i2s
            .i2s_tx
            .with_bclk(AnyPin::steal(bclk))
            .with_ws(AnyPin::steal(codec.i2s.ws))
            .with_dout(AnyPin::steal(dout))
            .build();

        let mut idx = 0usize;
        while idx < ctx.audio.tx_samples.len() {
            let chunk_frames = (ctx.audio.tx_samples.len() - idx).min(DMA_BYTES / 4);
            let slice = dma_tx.as_mut_slice();
            for f in 0..chunk_frames {
                let b = ctx.audio.tx_samples[idx + f].to_le_bytes();
                let o = f * 4;
                slice[o] = b[0];
                slice[o + 1] = b[1];
                slice[o + 2] = b[0];
                slice[o + 3] = b[1];
            }
            dma_tx.set_length(chunk_frames * 4);
            let xfer = tx
                .write(dma_tx)
                .map_err(|_| String::from("i2s tx start failed"))?;
            let (_res, next_tx, next_buf) = xfer.wait();
            tx = next_tx;
            dma_tx = next_buf;
            idx += chunk_frames;
        }
    }

    Ok(format!(
        "{{\"freq_hz\":{},\"sample_rate\":{},\"samples\":{},\"rms\":{},\"peak\":{}}}",
        freq, SAMPLE_RATE, n_samples, rms, peak
    ))
}

pub fn audio_record(ctx: &mut BoardContext, duration_ms: u32) -> Result<String, String> {
    let mic = ctx
        .board
        .mic
        .ok_or_else(|| String::from("board has no microphone"))?;
    let din = mic
        .i2s
        .din
        .ok_or_else(|| String::from("mic has no I2S DIN pin"))?;
    let n_samples = ((SAMPLE_RATE as u64 * duration_ms as u64) / 1000)
        .clamp(160, MAX_SAMPLES as u64) as usize;

    init_mic_i2c(ctx)?;
    ctx.audio.sample_rate = SAMPLE_RATE;
    ctx.audio.rx_samples.clear();
    ctx.audio.rx_samples.reserve(n_samples);

    unsafe {
        let desc = DmaAlignedMut::new_unchecked(&mut (&mut (*(&raw mut DMA_RX_DESC)).0)[..]);
        let mem = DmaAlignedMut::new_unchecked(&mut (&mut (*(&raw mut DMA_RX_MEM)).0)[..]);
        let mut dma_rx =
            DmaRxBuf::new(desc, mem).map_err(|_| String::from("dma rx buf failed"))?;

        let mut rx = match mic.kind {
            MicKind::PdmMic => {
                let pdm_cfg = PdmConfig::rx_only(PdmRxConfig::new_pcm_default(
                    Rate::from_hz(SAMPLE_RATE),
                    PdmSlotMode::Mono,
                ));
                let i2s = I2s::new_pdm(I2S0::steal(), DMA_CH0::steal(), pdm_cfg)
                    .map_err(|_| String::from("i2s pdm init failed"))?;
                i2s.i2s_rx
                    .with_clk(AnyPin::steal(mic.i2s.ws))
                    .with_din(AnyPin::steal(din))
                    .build()
            }
            MicKind::Es7210 | MicKind::Es8311 => {
                let cfg = TdmConfig::new_tdm_philips()
                    .with_sample_rate(Rate::from_hz(SAMPLE_RATE))
                    .with_channels(Channels::STEREO)
                    .with_data_format(DataFormat::Data16Channel16);
                let i2s = I2s::new(I2S0::steal(), DMA_CH0::steal(), cfg)
                    .map_err(|_| String::from("i2s rx init failed"))?;
                let i2s = if let Some(mclk) = mic.i2s.mclk {
                    i2s.with_mclk(AnyPin::steal(mclk))
                } else {
                    i2s
                };
                let bclk = mic.i2s.bclk.unwrap_or(mic.i2s.ws);
                i2s.i2s_rx
                    .with_bclk(AnyPin::steal(bclk))
                    .with_ws(AnyPin::steal(mic.i2s.ws))
                    .with_din(AnyPin::steal(din))
                    .build()
            }
        };

        let is_mono = matches!(mic.kind, MicKind::PdmMic);
        let bytes_per_frame = if is_mono { 2usize } else { 4usize };
        while ctx.audio.rx_samples.len() < n_samples {
            let need = n_samples - ctx.audio.rx_samples.len();
            let chunk_frames = need.min(DMA_BYTES / bytes_per_frame);
            dma_rx.set_length(chunk_frames * bytes_per_frame);
            let xfer = rx
                .read(dma_rx)
                .map_err(|_| String::from("i2s rx start failed"))?;
            let (_res, next_rx, next_buf) = xfer.wait();
            rx = next_rx;
            dma_rx = next_buf;
            let slice = &dma_rx.as_slice()[..chunk_frames * bytes_per_frame];
            for frame in slice.chunks_exact(bytes_per_frame) {
                ctx.audio.rx_samples.push(i16::from_le_bytes([frame[0], frame[1]]));
            }
        }
    }

    let (rms, peak) = compute_stats(&ctx.audio.rx_samples);
    ctx.audio.rx_rms = rms;
    ctx.audio.rx_peak = peak;
    Ok(format!(
        "{{\"sample_rate\":{},\"sample_count\":{},\"rms\":{},\"peak\":{}}}",
        SAMPLE_RATE,
        ctx.audio.rx_samples.len(),
        rms,
        peak
    ))
}

fn build_wav_header(num_samples: usize, sample_rate: u32) -> [u8; 44] {
    let data_bytes = (num_samples * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate * 2;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff_size.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&1u16.to_le_bytes());
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

pub fn audio_dump(
    ctx: &BoardContext,
    uart: &mut Uart<'_, Blocking>,
    dir: &str,
) -> Result<String, String> {
    let (samples, freq_hz) = match dir {
        "tx" => (&ctx.audio.tx_samples, ctx.audio.tx_freq_hz),
        "rx" => (&ctx.audio.rx_samples, 0),
        _ => return Err(String::from("usage: audio dump <tx|rx>")),
    };
    if samples.is_empty() {
        return Err(String::from("no cached audio samples for this direction"));
    }
    let (rms, peak) = compute_stats(samples);
    let hdr = build_wav_header(samples.len(), ctx.audio.sample_rate);
    let mut b64_buf = String::with_capacity(700);
    let mut chunk = [0u8; 480];
    let mut chunk_len = 0usize;
    let mut seq = 0usize;

    let mut push_byte = |b: u8| {
        chunk[chunk_len] = b;
        chunk_len += 1;
        if chunk_len == chunk.len() {
            uart_emit_chunk(uart, seq, &chunk, &mut b64_buf);
            seq += 1;
            chunk_len = 0;
        }
    };

    for &b in &hdr {
        push_byte(b);
    }
    for &s in samples.iter() {
        let le = s.to_le_bytes();
        push_byte(le[0]);
        push_byte(le[1]);
    }
    if chunk_len > 0 {
        uart_emit_chunk(uart, seq, &chunk[..chunk_len], &mut b64_buf);
    }

    let wav_bytes = 44 + samples.len() * 2;
    Ok(format!(
        "{{\"kind\":\"audio\",\"dir\":\"{}\",\"sample_rate\":{},\"channels\":1,\"bits\":16,\"samples\":{},\"wav_bytes\":{},\"rms\":{},\"peak\":{},\"freq_hz\":{}}}",
        dir, ctx.audio.sample_rate, samples.len(), wav_bytes, rms, peak, freq_hz
    ))
}
