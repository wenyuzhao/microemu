use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisplayKind {
    EpdMono,
    EpdGray4,
    EpdGray16,
    EpdSpectra6,
    LcdRgb,
    AmoledRgb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DisplayShape {
    #[default]
    Rect,
    Round,
    RoundedRect,
}

/// E Ink Spectra 6 6-color pigment palette (ED2208 / EL040EF1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spectra6Color {
    Black = 0x0,
    White = 0x1,
    Yellow = 0x2,
    Red = 0x3,
    Blue = 0x5,
    Green = 0x6,
}

impl Spectra6Color {
    pub fn from_nibble(n: u8) -> Self {
        match n & 0x0F {
            0x0 => Self::Black,
            0x1 => Self::White,
            0x2 => Self::Yellow,
            0x3 => Self::Red,
            0x5 => Self::Blue,
            0x6 => Self::Green,
            _ => Self::White,
        }
    }

    pub fn to_rgb(self) -> [u8; 3] {
        match self {
            Self::Black => [0x14, 0x14, 0x14],
            Self::White => [0xF2, 0xF1, 0xEC],
            Self::Yellow => [0xF0, 0xD8, 0x30],
            Self::Red => [0xC8, 0x28, 0x28],
            Self::Blue => [0x24, 0x52, 0xA8],
            Self::Green => [0x28, 0x7A, 0x42],
        }
    }
}

/// RGB888 display framebuffer with dirty generation tracking, physical refresh telemetry, and PNG export.
#[derive(Debug, Clone)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub kind: DisplayKind,
    pub shape: DisplayShape,
    /// RGB888 tightly packed (`width * height * 3` bytes).
    pub rgb: Vec<u8>,
    pub generation: u64,
    pub refresh_count: u64,
    pub busy: bool,
    /// Progress of an in-flight physical refresh (`0.0..=1.0`, `1.0` when settled).
    pub refresh_progress: f32,
    /// Physical duration of the most recent (or active) refresh in nanoseconds.
    pub last_refresh_duration_ns: u64,
    /// Measured panel refresh rate in emulated time (frames per simulated second).
    pub measured_fps: f32,
    recent_frame_times_ns: VecDeque<u64>,
}

impl Framebuffer {
    pub fn new(width: u32, height: u32, kind: DisplayKind, shape: DisplayShape) -> Self {
        let fill = match kind {
            DisplayKind::EpdMono
            | DisplayKind::EpdGray4
            | DisplayKind::EpdGray16
            | DisplayKind::EpdSpectra6 => 0xF2, // paper white
            DisplayKind::LcdRgb | DisplayKind::AmoledRgb => 0x00, // black
        };
        Self {
            width,
            height,
            kind,
            shape,
            rgb: vec![fill; (width as usize) * (height as usize) * 3],
            generation: 0,
            refresh_count: 0,
            busy: false,
            refresh_progress: 1.0,
            last_refresh_duration_ns: 0,
            measured_fps: 0.0,
            recent_frame_times_ns: VecDeque::with_capacity(64),
        }
    }

    #[inline]
    pub fn set_pixel_rgb(&mut self, x: u32, y: u32, r: u8, g: u8, b: u8) {
        if x < self.width && y < self.height {
            let idx = ((y * self.width + x) as usize) * 3;
            self.rgb[idx] = r;
            self.rgb[idx + 1] = g;
            self.rgb[idx + 2] = b;
        }
    }

    #[inline]
    pub fn set_pixel_gray(&mut self, x: u32, y: u32, luma: u8) {
        if matches!(
            self.kind,
            DisplayKind::EpdMono | DisplayKind::EpdGray4 | DisplayKind::EpdGray16
        ) {
            let r = ((luma as u16) * 242 / 255) as u8;
            let g = ((luma as u16) * 241 / 255) as u8;
            let b = ((luma as u16) * 234 / 255) as u8;
            self.set_pixel_rgb(x, y, r, g, b);
        } else {
            self.set_pixel_rgb(x, y, luma, luma, luma);
        }
    }

    #[inline]
    pub fn set_pixel_rgb565(&mut self, x: u32, y: u32, px: u16) {
        let r = (((px >> 11) & 0x1F) as u8) << 3;
        let g = (((px >> 5) & 0x3F) as u8) << 2;
        let b = ((px & 0x1F) as u8) << 3;
        self.set_pixel_rgb(x, y, r | (r >> 5), g | (g >> 6), b | (b >> 5));
    }

    pub fn clear(&mut self, r: u8, g: u8, b: u8) {
        for px in self.rgb.as_chunks_mut::<3>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
        self.generation += 1;
    }

    pub fn mark_refreshed(&mut self) {
        self.generation += 1;
        self.refresh_count += 1;
    }

    pub fn record_frame_at(&mut self, sim_time_ns: u64, duration_ns: u64) {
        self.generation += 1;
        self.refresh_count += 1;
        self.last_refresh_duration_ns = duration_ns;
        self.recent_frame_times_ns.push_back(sim_time_ns);
        while self.recent_frame_times_ns.len() > 60 {
            self.recent_frame_times_ns.pop_front();
        }
        if self.recent_frame_times_ns.len() >= 2 {
            let first = *self.recent_frame_times_ns.front().unwrap();
            let last = *self.recent_frame_times_ns.back().unwrap();
            let span = last.saturating_sub(first);
            if span > 0 {
                let intervals = (self.recent_frame_times_ns.len() - 1) as f64;
                self.measured_fps = (intervals * 1_000_000_000.0 / span as f64) as f32;
            }
        }
    }

    pub fn encode_png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&self.rgb)?;
        }
        Ok(out)
    }
}
