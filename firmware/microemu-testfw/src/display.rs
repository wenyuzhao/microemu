use crate::{
    boards::DisplayKind,
    codec::{Sha256, base64_decode, json_escape, uart_emit_chunk},
    font,
    hw::{BoardContext, DisplayRefreshMode, MAX_DISPLAY_TEXT, PatternMode},
};
use alloc::{format, string::String, vec};
use esp_hal::{
    Blocking,
    gpio::AnyPin,
    peripherals::SPI2,
    spi::{
        Mode as SpiMode,
        master::{Address, Command, Config as SpiConfig, DataMode, Spi},
    },
    time::Rate,
    uart::Uart,
};

const BAR_COLORS: [[u8; 3]; 8] = [
    [255, 255, 255], // White
    [255, 255, 0],   // Yellow
    [0, 255, 255],   // Cyan
    [0, 255, 0],     // Green
    [255, 0, 255],   // Magenta
    [255, 0, 0],     // Red
    [0, 0, 255],     // Blue
    [0, 0, 0],       // Black
];

const GRAY_RAMP: [u8; 4] = [0x00, 0x55, 0xAA, 0xFF];
const LINE3_TEXT: &[u8] = b"MICROEMU REPL OK";
const MAX_TEXT_LINES: usize = 16;

// 4x4 Bayer ordered dither matrix (0..15)
const BAYER_4X4: [[i16; 4]; 4] = [
    [0, 8, 2, 10],
    [12, 4, 14, 6],
    [3, 11, 1, 9],
    [15, 7, 13, 5],
];

// E Ink Spectra 6 palette (index, nibble, RGB888)
const SPECTRA6_PALETTE: [(u8, [u8; 3]); 6] = [
    (0x0, [16, 16, 18]),    // Black
    (0x1, [242, 241, 234]), // White
    (0x2, [235, 210, 40]),  // Yellow
    (0x3, [195, 45, 40]),   // Red
    (0x5, [35, 85, 190]),   // Blue
    (0x6, [45, 145, 65]),   // Green
];

const GRAY4_LEVELS: [u8; 4] = [0x10, 0x60, 0xB0, 0xFF];
const PHOTO_W: u16 = 160;
const PHOTO_H: u16 = 120;
const SAMPLE_PHOTO_RGB565: &[u8] = include_bytes!("../assets/sample_photo.rgb565");
pub const MAX_UPLOAD_BYTES: usize = 40_000;

#[derive(Clone, Copy)]
struct LineSpan {
    start: u8,
    len: u8,
}

pub struct RenderSpec<'a> {
    mode: PatternMode,
    kind: DisplayKind,
    refresh_mode: DisplayRefreshMode,
    w: u16,
    h: u16,
    fill_r: u8,
    fill_g: u8,
    fill_b: u8,
    is_round: bool,
    is_color: bool,
    board_upper: [u8; 24],
    board_upper_len: usize,
    line2: [u8; 32],
    line2_len: usize,
    // Testcard geometry
    bar_x0: u16,
    bar_x1: u16,
    y_bar0: u16,
    y_bar1: u16,
    ban_x0: u16,
    ban_x1: u16,
    y_ban0: u16,
    y_ban1: u16,
    lo_x0: u16,
    lo_x1: u16,
    y_lo0: u16,
    y_lo1: u16,
    y_chk: u16,
    s1: u16,
    s2: u16,
    s3: u16,
    y1: u16,
    y2: u16,
    y3: u16,
    marker_y_top: u16,
    marker_y_bot: u16,
    // Text mode geometry
    text_buf: [u8; MAX_DISPLAY_TEXT],
    lines: [LineSpan; MAX_TEXT_LINES],
    line_count: usize,
    text_scale: u16,
    area_x: u16,
    area_w: u16,
    block_y: u16,
    line_step: u16,
    hdr_scale: u16,
    hdr_y: u16,
    rule_y: u16,
    rule_x0: u16,
    rule_x1: u16,
    // Borrowed uploaded raster buffer (RGB565 BE)
    upload_w: u16,
    upload_h: u16,
    upload_buf: &'a [u8],
}

fn display_kind_str(kind: DisplayKind) -> &'static str {
    match kind {
        DisplayKind::Co5300 => "CO5300",
        DisplayKind::Ssd1677 => "SSD1677",
        DisplayKind::Ed2208 => "ED2208",
        DisplayKind::Ili9342c => "ILI9342C",
        DisplayKind::Ed047tc1 => "ED047TC1",
        DisplayKind::Uc8279c => "UC8279C",
    }
}

fn push_u16_dec(buf: &mut [u8], pos: &mut usize, mut v: u16) {
    let mut tmp = [0u8; 5];
    let mut n = 0usize;
    if v == 0 {
        tmp[0] = b'0';
        n = 1;
    } else {
        while v > 0 && n < tmp.len() {
            tmp[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    while n > 0 && *pos < buf.len() {
        n -= 1;
        buf[*pos] = tmp[n];
        *pos += 1;
    }
}

fn fit_scale(text_len: usize, max_w: u16, preferred: u16) -> u16 {
    let mut s = preferred;
    while s > 1 {
        if font::text_width(text_len, s) <= max_w {
            return s;
        }
        s -= 1;
    }
    1
}

/// Greedy word-wrap of printable ASCII `text` into at most `MAX_TEXT_LINES` lines.
/// Returns `(line_count, truncated)`.
fn wrap_text(text: &[u8], max_cols: usize, out: &mut [LineSpan; MAX_TEXT_LINES]) -> (usize, bool) {
    if max_cols == 0 || text.is_empty() {
        return (0, false);
    }
    let mut count = 0usize;
    let mut pos = 0usize;
    let len = text.len();

    while pos < len {
        // Skip leading spaces on each wrapped line.
        while pos < len && text[pos] == b' ' {
            pos += 1;
        }
        if pos >= len {
            break;
        }
        if count >= MAX_TEXT_LINES {
            return (count, true);
        }
        let remain = len - pos;
        if remain <= max_cols {
            let mut end = len;
            while end > pos && text[end - 1] == b' ' {
                end -= 1;
            }
            out[count] = LineSpan {
                start: pos as u8,
                len: (end - pos) as u8,
            };
            count += 1;
            break;
        }
        // Look for the last space within max_cols.
        let mut split = pos + max_cols;
        let mut last_space = None;
        let mut i = pos;
        while i <= pos + max_cols && i < len {
            if text[i] == b' ' {
                last_space = Some(i);
            }
            i += 1;
        }
        if let Some(sp) = last_space {
            if sp > pos {
                split = sp;
            }
        }
        let mut end = split;
        while end > pos && text[end - 1] == b' ' {
            end -= 1;
        }
        if end > pos {
            out[count] = LineSpan {
                start: pos as u8,
                len: (end - pos) as u8,
            };
            count += 1;
        }
        pos = split;
    }
    (count, false)
}

impl<'a> RenderSpec<'a> {
    pub fn from_ctx(ctx: &'a BoardContext) -> Self {
        let d = ctx.board.display;
        let w = d.width;
        let h = d.height;
        let is_round = d.kind == DisplayKind::Co5300 && w == h;
        let is_color = matches!(
            d.kind,
            DisplayKind::Co5300 | DisplayKind::Ili9342c | DisplayKind::Ed2208
        );

        let mut board_upper = [0u8; 24];
        let mut board_upper_len = 0usize;
        for b in ctx.board.id.bytes() {
            if board_upper_len >= board_upper.len() {
                break;
            }
            board_upper[board_upper_len] = b.to_ascii_uppercase();
            board_upper_len += 1;
        }

        let mut line2 = [0u8; 32];
        let mut line2_len = 0usize;
        push_u16_dec(&mut line2, &mut line2_len, w);
        if line2_len < line2.len() {
            line2[line2_len] = b'x';
            line2_len += 1;
        }
        push_u16_dec(&mut line2, &mut line2_len, h);
        if line2_len < line2.len() {
            line2[line2_len] = b' ';
            line2_len += 1;
        }
        for b in display_kind_str(d.kind).bytes() {
            if line2_len >= line2.len() {
                break;
            }
            line2[line2_len] = b;
            line2_len += 1;
        }

        // Testcard layout
        let (bar_x0, bar_x1, y_bar0, y_bar1) = if is_round {
            (70, w.saturating_sub(70), 80, h * 36 / 100)
        } else {
            let y0 = (h / 10).max(22);
            (4, w.saturating_sub(4), y0, h * 36 / 100)
        };
        let (ban_x0, ban_x1, y_ban0, y_ban1) = if is_round {
            (44, w.saturating_sub(44), h * 38 / 100, h * 70 / 100)
        } else {
            (4, w.saturating_sub(4), h * 38 / 100, h * 70 / 100)
        };
        let (lo_x0, lo_x1, y_lo0, y_lo1) = if is_round {
            (76, w.saturating_sub(76), h * 72 / 100, 392.min(h.saturating_sub(4)))
        } else {
            let y1 = (h * 92 / 100).min(h.saturating_sub(22));
            (4, w.saturating_sub(4), h * 72 / 100, y1)
        };
        let y_chk = y_lo0 + (y_lo1.saturating_sub(y_lo0)) * 6 / 10;

        let ban_w = ban_x1.saturating_sub(ban_x0);
        let ban_h = y_ban1.saturating_sub(y_ban0);
        let max_s1 = if ban_h >= 120 { 4 } else { 3 };
        let pref_s23 = if w >= 600 {
            4
        } else if w >= 380 {
            3
        } else {
            2
        };
        let text_max_w = ban_w.saturating_sub(16);
        let s1 = fit_scale(board_upper_len, text_max_w, max_s1);
        let s2 = fit_scale(line2_len, text_max_w, pref_s23);
        let s3 = fit_scale(LINE3_TEXT.len(), text_max_w, pref_s23);
        let h1 = font::text_height(s1);
        let h2 = font::text_height(s2);
        let h3 = font::text_height(s3);
        let total_th = h1 + h2 + h3;
        let gap = ban_h.saturating_sub(total_th) / 4;
        let y1 = y_ban0 + gap;
        let y2 = y1 + h1 + gap;
        let y3 = y2 + h2 + gap;

        let marker_h = font::text_height(2);
        let marker_y_top = if is_round {
            20
        } else {
            y_bar0.saturating_sub(marker_h) / 2
        };
        let marker_y_bot = if is_round {
            h.saturating_sub(20 + marker_h)
        } else {
            y_lo1 + h.saturating_sub(y_lo1).saturating_sub(marker_h) / 2
        };

        // Text mode layout
        let mut text_buf = [0u8; MAX_DISPLAY_TEXT];
        let text_len = ctx.display.text_len;
        text_buf[..text_len].copy_from_slice(&ctx.display.text[..text_len]);

        let (hdr_scale, hdr_y, rule_y, rule_x0, rule_x1, area_x, area_w, area_y0, area_y1) =
            if is_round {
                let hs = 2u16;
                let hy = 32u16;
                let ry = hy + font::text_height(hs) + 8;
                (hs, hy, ry, 104, w.saturating_sub(104), 72, w.saturating_sub(144), 80, 388)
            } else {
                let hs = fit_scale(board_upper_len, w.saturating_sub(24), if h >= 400 { 3 } else { 2 });
                let hy = 10u16;
                let ry = hy + font::text_height(hs) + 6;
                (hs, hy, ry, 8, w.saturating_sub(8), 16, w.saturating_sub(32), ry + 12, h.saturating_sub(16))
            };
        let area_h = area_y1.saturating_sub(area_y0);
        let mut lines = [LineSpan { start: 0, len: 0 }; MAX_TEXT_LINES];
        let mut line_count = 0usize;
        let mut text_scale = if area_w >= 280 && area_h >= 120 { 3 } else { 2 };
        let text_slice = &text_buf[..text_len];
        while text_scale >= 1 {
            let cell_w = font::CELL_W * text_scale;
            let step = font::CELL_H * text_scale + text_scale;
            let max_cols = (area_w / cell_w) as usize;
            let max_rows = (area_h / step.max(1)).max(1) as usize;
            let (cnt, trunc) = wrap_text(text_slice, max_cols, &mut lines);
            line_count = cnt;
            if (!trunc && cnt <= max_rows) || text_scale == 1 {
                line_count = cnt.min(max_rows);
                break;
            }
            text_scale -= 1;
        }
        let line_step = font::CELL_H * text_scale + text_scale;
        let block_h = if line_count == 0 {
            0
        } else {
            (line_count as u16 - 1) * line_step + font::text_height(text_scale)
        };
        let block_y = area_y0 + area_h.saturating_sub(block_h) / 2;

        Self {
            mode: ctx.display.mode,
            kind: d.kind,
            refresh_mode: ctx.display.refresh_mode,
            w,
            h,
            fill_r: ctx.display.r,
            fill_g: ctx.display.g,
            fill_b: ctx.display.b,
            is_round,
            is_color,
            board_upper,
            board_upper_len,
            line2,
            line2_len,
            bar_x0,
            bar_x1,
            y_bar0,
            y_bar1,
            ban_x0,
            ban_x1,
            y_ban0,
            y_ban1,
            lo_x0,
            lo_x1,
            y_lo0,
            y_lo1,
            y_chk,
            s1,
            s2,
            s3,
            y1,
            y2,
            y3,
            marker_y_top,
            marker_y_bot,
            text_buf,
            lines,
            line_count,
            text_scale,
            area_x,
            area_w,
            block_y,
            line_step,
            hdr_scale,
            hdr_y,
            rule_y,
            rule_x0,
            rule_x1,
            upload_w: ctx.display.upload_w,
            upload_h: ctx.display.upload_h,
            upload_buf: &ctx.display.upload_buf,
        }
    }

    #[inline]
    fn round_ring_hit(&self, x: u16, y: u16) -> bool {
        if !self.is_round {
            return false;
        }
        let cx = (self.w / 2) as i32;
        let cy = (self.h / 2) as i32;
        let dx = x as i32 - cx;
        let dy = y as i32 - cy;
        let d2 = dx * dx + dy * dy;
        let r_out = (self.w / 2).saturating_sub(2) as i32;
        let r_in = r_out.saturating_sub(2);
        d2 >= r_in * r_in && d2 <= r_out * r_out
    }

    #[inline]
    fn testcard_pixel(&self, x: u16, y: u16) -> [u8; 3] {
        let border_col = if self.is_color { [255, 0, 0] } else { [0, 0, 0] };
        let outer_rect = x < 2 || y < 2 || x + 2 >= self.w || y + 2 >= self.h;
        if outer_rect || self.round_ring_hit(x, y) {
            return border_col;
        }

        // Upper band: 8 color/grayscale bars framed with a 1px black border.
        if y >= self.y_bar0 && y < self.y_bar1 && x >= self.bar_x0 && x < self.bar_x1 {
            if y == self.y_bar0
                || y + 1 == self.y_bar1
                || x == self.bar_x0
                || x + 1 == self.bar_x1
            {
                return [0, 0, 0];
            }
            let bw = (self.bar_x1 - self.bar_x0).max(1) as u32;
            let idx = (((x - self.bar_x0) as u32 * 8) / bw).min(7) as usize;
            return BAR_COLORS[idx];
        }

        // Center banner: white background with 2px black border and 3 centered lines of crisp text.
        if y >= self.y_ban0 && y < self.y_ban1 && x >= self.ban_x0 && x < self.ban_x1 {
            if y < self.y_ban0 + 2
                || y + 2 >= self.y_ban1
                || x < self.ban_x0 + 2
                || x + 2 >= self.ban_x1
            {
                return [0, 0, 0];
            }
            let ban_w = self.ban_x1 - self.ban_x0;
            if y >= self.y1 && y < self.y1 + font::text_height(self.s1) {
                if font::text_pixel_centered(
                    &self.board_upper[..self.board_upper_len],
                    x,
                    y,
                    self.ban_x0,
                    ban_w,
                    self.y1,
                    self.s1,
                ) {
                    return [0, 0, 0];
                }
            } else if y >= self.y2 && y < self.y2 + font::text_height(self.s2) {
                if font::text_pixel_centered(
                    &self.line2[..self.line2_len],
                    x,
                    y,
                    self.ban_x0,
                    ban_w,
                    self.y2,
                    self.s2,
                ) {
                    return [0, 0, 0];
                }
            } else if y >= self.y3
                && y < self.y3 + font::text_height(self.s3)
                && font::text_pixel_centered(
                    LINE3_TEXT,
                    x,
                    y,
                    self.ban_x0,
                    ban_w,
                    self.y3,
                    self.s3,
                )
            {
                return [0, 0, 0];
            }
            return [255, 255, 255];
        }

        // Lower band: 4-level grayscale ramp + fine 4px checkerboard strip.
        if y >= self.y_lo0 && y < self.y_lo1 && x >= self.lo_x0 && x < self.lo_x1 {
            if y == self.y_lo0
                || y + 1 == self.y_lo1
                || x == self.lo_x0
                || x + 1 == self.lo_x1
            {
                return [0, 0, 0];
            }
            if y < self.y_chk {
                let lw = (self.lo_x1 - self.lo_x0).max(1) as u32;
                let idx = (((x - self.lo_x0) as u32 * 4) / lw).min(3) as usize;
                let v = GRAY_RAMP[idx];
                return [v, v, v];
            } else {
                let on = ((x / 4) + (y / 4)) & 1 == 0;
                return if on { [255, 255, 255] } else { [0, 0, 0] };
            }
        }

        // Corner / cardinal orientation markers (scaled 2x).
        let mh = font::text_height(2);
        if self.is_round {
            if y >= self.marker_y_top
                && y < self.marker_y_top + mh
                && font::text_pixel_centered(b"TOP", x, y, 0, self.w, self.marker_y_top, 2)
            {
                return [0, 0, 0];
            }
            if y >= self.marker_y_bot
                && y < self.marker_y_bot + mh
                && font::text_pixel_centered(b"BOT", x, y, 0, self.w, self.marker_y_bot, 2)
            {
                return [0, 0, 0];
            }
            let mid_y = self.h / 2 - mh / 2;
            if y >= mid_y && y < mid_y + mh {
                let rw = font::text_width(1, 2);
                if font::text_pixel(b"L", x, y, 18, mid_y, 2)
                    || font::text_pixel(b"R", x, y, self.w.saturating_sub(18 + rw), mid_y, 2)
                {
                    return [0, 0, 0];
                }
            }
        } else {
            let lw = font::text_width(2, 2);
            let rx = self.w.saturating_sub(8 + lw);
            if y >= self.marker_y_top && y < self.marker_y_top + mh {
                if font::text_pixel(b"TL", x, y, 8, self.marker_y_top, 2)
                    || font::text_pixel(b"TR", x, y, rx, self.marker_y_top, 2)
                {
                    return [0, 0, 0];
                }
            } else if y >= self.marker_y_bot
                && y < self.marker_y_bot + mh
                && (font::text_pixel(b"BL", x, y, 8, self.marker_y_bot, 2)
                    || font::text_pixel(b"BR", x, y, rx, self.marker_y_bot, 2))
            {
                return [0, 0, 0];
            }
        }

        [255, 255, 255]
    }

    #[inline]
    fn text_mode_pixel(&self, x: u16, y: u16) -> [u8; 3] {
        let outer_rect = x < 2 || y < 2 || x + 2 >= self.w || y + 2 >= self.h;
        if outer_rect || self.round_ring_hit(x, y) {
            return [0, 0, 0];
        }
        // Header: board ID + 2px horizontal divider rule.
        if y >= self.hdr_y && y < self.hdr_y + font::text_height(self.hdr_scale) {
            if font::text_pixel_centered(
                &self.board_upper[..self.board_upper_len],
                x,
                y,
                0,
                self.w,
                self.hdr_y,
                self.hdr_scale,
            ) {
                return [0, 0, 0];
            }
            return [255, 255, 255];
        }
        if y >= self.rule_y && y < self.rule_y + 2 && x >= self.rule_x0 && x < self.rule_x1 {
            return [0, 0, 0];
        }
        // Centered wrapped custom text block.
        if self.line_count > 0 && y >= self.block_y && x >= self.area_x && x < self.area_x + self.area_w
        {
            let dy = y - self.block_y;
            let li = (dy / self.line_step) as usize;
            if li < self.line_count {
                let ly = self.block_y + (li as u16) * self.line_step;
                if y < ly + font::text_height(self.text_scale) {
                    let span = self.lines[li];
                    let start = span.start as usize;
                    let end = start + span.len as usize;
                    if font::text_pixel_centered(
                        &self.text_buf[start..end],
                        x,
                        y,
                        self.area_x,
                        self.area_w,
                        ly,
                        self.text_scale,
                    ) {
                        return [0, 0, 0];
                    }
                }
            }
        }
        [255, 255, 255]
    }

    fn quantize_for_panel(&self, rgb: [u8; 3], x: u16, y: u16) -> [u8; 3] {
        let bayer = BAYER_4X4[(y & 3) as usize][(x & 3) as usize] - 8; // -8..+7
        match self.kind {
            DisplayKind::Co5300 | DisplayKind::Ili9342c => {
                // Exact RGB565 round-trip
                let r5 = rgb[0] & 0xF8;
                let g6 = rgb[1] & 0xFC;
                let b5 = rgb[2] & 0xF8;
                [r5 | (r5 >> 5), g6 | (g6 >> 6), b5 | (b5 >> 5)]
            }
            DisplayKind::Ed2208 => {
                // 4x4 Bayer dithered nearest Spectra 6 color
                let spread = 24i16;
                let dr = (rgb[0] as i16 + bayer * spread / 8).clamp(0, 255);
                let dg = (rgb[1] as i16 + bayer * spread / 8).clamp(0, 255);
                let db = (rgb[2] as i16 + bayer * spread / 8).clamp(0, 255);
                let mut best = SPECTRA6_PALETTE[1].1;
                let mut best_dist = i32::MAX;
                for &(_, c) in &SPECTRA6_PALETTE {
                    let er = dr - c[0] as i16;
                    let eg = dg - c[1] as i16;
                    let eb = db - c[2] as i16;
                    let d = (er as i32) * (er as i32)
                        + (eg as i32) * (eg as i32)
                        + (eb as i32) * (eb as i32);
                    if d < best_dist {
                        best_dist = d;
                        best = c;
                    }
                }
                best
            }
            DisplayKind::Ssd1677 | DisplayKind::Uc8279c | DisplayKind::Ed047tc1 => {
                let luma = rgb_to_luma(rgb) as i16;
                let dl = (luma + bayer * 32 / 8).clamp(0, 255) as u8;
                if self.refresh_mode == DisplayRefreshMode::Partial
                    && self.kind == DisplayKind::Ssd1677
                {
                    if dl >= 128 {
                        [242, 241, 234]
                    } else {
                        [16, 16, 18]
                    }
                } else {
                    let idx = (dl >> 6).min(3) as usize;
                    let g = GRAY4_LEVELS[idx];
                    [g, g, g]
                }
            }
        }
    }

    fn image_pixel(&self, x: u16, y: u16) -> [u8; 3] {
        let w = self.w.max(1) as i32;
        let h = self.h.max(1) as i32;
        let xi = x as i32;
        let yi = y as i32;

        // Bottom caption band: "<BOARD_ID> IMAGE TEST"
        let cap_h = (h / 10).max(20).min(48);
        let cap_y0 = h - cap_h;
        if yi >= cap_y0 {
            if yi < cap_y0 + 2 {
                return self.quantize_for_panel([255, 210, 40], x, y);
            }
            let suffix = b" IMAGE TEST";
            let mut label = [0u8; 40];
            let mut len = 0usize;
            for &b in &self.board_upper[..self.board_upper_len] {
                if len < label.len() {
                    label[len] = b;
                    len += 1;
                }
            }
            for &b in suffix {
                if len < label.len() {
                    label[len] = b;
                    len += 1;
                }
            }
            let sc = fit_scale(len, (w - 16).max(8) as u16, 2);
            let tw = font::text_width(len, sc) as i32;
            let tx = (w - tw) / 2;
            let ty = cap_y0 + 2 + (cap_h - 2 - (7 * sc as i32)) / 2;
            if xi >= tx && yi >= ty && font::text_pixel(&label[..len], x, y, tx as u16, ty as u16, sc) {
                return [255, 255, 255];
            }
            return [16, 20, 32];
        }

        let scene_h = cap_y0;
        let horizon_y = (scene_h * 58) / 100;

        // 1. Base sky gradient (zenith deep blue -> horizon warm gold/peach)
        let mut rgb = if yi < horizon_y {
            let t = (yi * 255) / horizon_y.max(1);
            let r = (24 + (231 * t) / 255) as u8;
            let g = (62 + (136 * t) / 255) as u8;
            let b = (165 + (15 * t) / 255) as u8;
            [r, g, b]
        } else {
            // Foreground ground gradient (meadow green -> deep olive)
            let gt = ((yi - horizon_y) * 255) / (scene_h - horizon_y).max(1);
            let r = (48 - (18 * gt) / 255).max(0) as u8;
            let g = (145 - (65 * gt) / 255).max(0) as u8;
            let b = (62 - (22 * gt) / 255).max(0) as u8;
            // Subtle 2D diagonal grid across ground
            let diag = ((xi + yi * 2) % 28 == 0) || ((xi - yi * 2).rem_euclid(28) == 0);
            if diag {
                [r.saturating_add(26), g.saturating_add(28), b.saturating_add(16)]
            } else {
                [r, g, b]
            }
        };

        // 2. Shaded sun / sphere with radial highlight (upper right)
        let sun_cx = (w * 72) / 100;
        let sun_cy = (scene_h * 26) / 100;
        let sun_r = (w.min(scene_h) * 14) / 100;
        let dx = xi - sun_cx;
        let dy = yi - sun_cy;
        let d2 = dx * dx + dy * dy;
        let r2 = sun_r * sun_r;
        if d2 <= r2 {
            // Specular highlight offset to upper-left of sphere
            let hx = xi - (sun_cx - sun_r / 3);
            let hy = yi - (sun_cy - sun_r / 3);
            let hd2 = hx * hx + hy * hy;
            let hr = (sun_r * 5) / 4;
            let shade = (255 - (hd2 * 220) / (hr * hr).max(1)).clamp(35, 255);
            rgb = [
                255,
                ((140 + (115 * shade) / 255).min(255)) as u8,
                ((30 + (210 * shade) / 255).min(255)) as u8,
            ];
        } else if yi < horizon_y && d2 <= r2 * 2 {
            // Subtle solar halo
            rgb = [
                rgb[0].saturating_add(28),
                rgb[1].saturating_add(18),
                rgb[2].saturating_sub(10),
            ];
        }

        // 3. Distant mountain silhouette (two peaks, blue-gray with light snow caps)
        let m1_peak = |px: i32| -> i32 {
            let p1 = (px - (w * 28) / 100).abs();
            let p2 = (px - (w * 58) / 100).abs();
            let h1 = ((scene_h * 34) / 100) - (p1 * 62) / 100;
            let h2 = ((scene_h * 28) / 100) - (p2 * 56) / 100;
            horizon_y - h1.max(h2).max(0)
        };
        let my1 = m1_peak(xi);
        if yi >= my1 && yi < horizon_y {
            let snow = (yi - my1) < (scene_h / 18);
            rgb = if snow {
                [245, 245, 248]
            } else {
                [72, 92, 138]
            };
        }

        // 4. Nearer mountain ridge (darker silhouette)
        let m2_peak = |px: i32| -> i32 {
            let p1 = (px - (w * 12) / 100).abs();
            let p2 = (px - (w * 84) / 100).abs();
            let h1 = ((scene_h * 22) / 100) - (p1 * 72) / 100;
            let h2 = ((scene_h * 24) / 100) - (p2 * 65) / 100;
            horizon_y - h1.max(h2).max(0)
        };
        let my2 = m2_peak(xi);
        if yi >= my2 && yi < horizon_y {
            rgb = [32, 42, 68];
        }

        // 5. Geometric house/cabin sprite on left-center foreground
        let hw = (w * 18) / 100;
        let hh = (scene_h * 17) / 100;
        let hx0 = (w * 24) / 100;
        let hy0 = horizon_y + (scene_h / 24);
        let roof_h = hh * 7 / 10;
        if xi >= hx0 && xi < hx0 + hw && yi >= hy0 && yi < hy0 + hh {
            // Walls + door + glowing window
            let door_x0 = hx0 + hw * 42 / 100;
            let door_x1 = hx0 + hw * 62 / 100;
            let door_y0 = hy0 + hh * 46 / 100;
            let win_x0 = hx0 + hw * 14 / 100;
            let win_x1 = hx0 + hw * 34 / 100;
            let win_y0 = hy0 + hh * 26 / 100;
            let win_y1 = hy0 + hh * 56 / 100;
            if xi >= door_x0 && xi < door_x1 && yi >= door_y0 {
                rgb = [90, 46, 22];
            } else if xi >= win_x0 && xi < win_x1 && yi >= win_y0 && yi < win_y1 {
                rgb = [255, 224, 60];
            } else if xi < hx0 + 2 || xi >= hx0 + hw - 2 || yi >= hy0 + hh - 2 {
                rgb = [32, 24, 24];
            } else {
                rgb = [242, 238, 228];
            }
        } else if yi >= hy0 - roof_h && yi < hy0 {
            let progress = (yi - (hy0 - roof_h)) * (hw / 2 + 6) / roof_h.max(1);
            let rcx = hx0 + hw / 2;
            if (xi - rcx).abs() <= progress {
                rgb = [196, 42, 36];
            }
        }

        // 6. Pine tree sprite on right foreground
        let tcx = (w * 64) / 100;
        let tbase = hy0 + hh;
        let trunk_w = (w / 48).max(4);
        let trunk_h = (hh * 36) / 100;
        if (xi - tcx).abs() <= trunk_w / 2 && yi >= tbase - trunk_h && yi < tbase {
            rgb = [88, 52, 24];
        } else {
            for tier in 0..3 {
                let top_y = tbase - trunk_h - (hh * (38 + tier * 24)) / 100;
                let bot_y = top_y + (hh * 42) / 100;
                if yi >= top_y && yi < bot_y {
                    let max_hw = (hw * (52 - tier * 10)) / 100;
                    let cur_hw = ((yi - top_y) * max_hw) / (bot_y - top_y).max(1);
                    if (xi - tcx).abs() <= cur_hw {
                        rgb = if xi < tcx {
                            [38, 138, 58]
                        } else {
                            [22, 92, 42]
                        };
                    }
                }
            }
        }

        // 7. Crisp thin outer frame
        if xi < 2 || yi < 2 || xi + 2 >= w {
            rgb = [18, 18, 22];
        }

        self.quantize_for_panel(rgb, x, y)
    }

    #[inline]
    fn sample_rgb565_px(src: &[u8], w: usize, h: usize, x: usize, y: usize) -> [u8; 3] {
        let cx = x.min(w.saturating_sub(1));
        let cy = y.min(h.saturating_sub(1));
        let o = (cy * w + cx) * 2;
        if o + 1 >= src.len() {
            return [0, 0, 0];
        }
        let v = u16::from_be_bytes([src[o], src[o + 1]]);
        let r5 = ((v >> 11) & 0x1F) as u8;
        let g6 = ((v >> 5) & 0x3F) as u8;
        let b5 = (v & 0x1F) as u8;
        [
            (r5 << 3) | (r5 >> 2),
            (g6 << 2) | (g6 >> 4),
            (b5 << 3) | (b5 >> 2),
        ]
    }

    fn sample_rgb565_bilinear(src: &[u8], sw: u16, sh: u16, x: u16, y: u16, dw: u16, dh: u16) -> [u8; 3] {
        let sw_u = sw.max(1) as u32;
        let sh_u = sh.max(1) as u32;
        let dw_u = dw.max(1) as u32;
        let dh_u = dh.max(1) as u32;
        // 8.8 fixed-point source coordinates
        let fx = (x as u32 * sw_u.saturating_sub(1) * 256) / dw_u.saturating_sub(1).max(1);
        let fy = (y as u32 * sh_u.saturating_sub(1) * 256) / dh_u.saturating_sub(1).max(1);
        let x0 = (fx >> 8) as usize;
        let y0 = (fy >> 8) as usize;
        let x1 = (x0 + 1).min(sw_u as usize - 1);
        let y1 = (y0 + 1).min(sh_u as usize - 1);
        let tx = (fx & 0xFF) as u32;
        let ty = (fy & 0xFF) as u32;

        let p00 = Self::sample_rgb565_px(src, sw_u as usize, sh_u as usize, x0, y0);
        let p10 = Self::sample_rgb565_px(src, sw_u as usize, sh_u as usize, x1, y0);
        let p01 = Self::sample_rgb565_px(src, sw_u as usize, sh_u as usize, x0, y1);
        let p11 = Self::sample_rgb565_px(src, sw_u as usize, sh_u as usize, x1, y1);

        let mut out = [0u8; 3];
        for c in 0..3 {
            let top = p00[c] as u32 * (256 - tx) + p10[c] as u32 * tx;
            let bot = p01[c] as u32 * (256 - tx) + p11[c] as u32 * tx;
            let v = (top * (256 - ty) + bot * ty) >> 16;
            out[c] = v.min(255) as u8;
        }
        out
    }

    fn photo_pixel(&self, x: u16, y: u16) -> [u8; 3] {
        let w = self.w.max(1);
        let h = self.h.max(1);
        let cap_h = (h / 10).max(20).min(42);
        let cap_y0 = h.saturating_sub(cap_h);
        if y >= cap_y0 {
            if y < cap_y0 + 2 {
                return self.quantize_for_panel([255, 210, 40], x, y);
            }
            let suffix = b" PHOTO";
            let mut label = [0u8; 36];
            let mut len = 0usize;
            for &b in &self.board_upper[..self.board_upper_len] {
                if len < label.len() {
                    label[len] = b;
                    len += 1;
                }
            }
            for &b in suffix {
                if len < label.len() {
                    label[len] = b;
                    len += 1;
                }
            }
            let sc = fit_scale(len, w.saturating_sub(16).max(8), 2);
            let tw = font::text_width(len, sc);
            let tx = w.saturating_sub(tw) / 2;
            let ty = cap_y0 + 2 + cap_h.saturating_sub(2 + 7 * sc) / 2;
            if font::text_pixel(&label[..len], x, y, tx, ty, sc) {
                return [255, 255, 255];
            }
            return [16, 20, 32];
        }
        if x < 2 || y < 2 || x + 2 >= w {
            return [24, 24, 28];
        }
        let rgb = Self::sample_rgb565_bilinear(SAMPLE_PHOTO_RGB565, PHOTO_W, PHOTO_H, x, y, w, cap_y0.max(1));
        self.quantize_for_panel(rgb, x, y)
    }

    fn uploaded_pixel(&self, x: u16, y: u16) -> [u8; 3] {
        if self.upload_w == 0 || self.upload_h == 0 || self.upload_buf.is_empty() {
            return [0, 0, 0];
        }
        let rgb = Self::sample_rgb565_bilinear(
            self.upload_buf,
            self.upload_w,
            self.upload_h,
            x,
            y,
            self.w.max(1),
            self.h.max(1),
        );
        self.quantize_for_panel(rgb, x, y)
    }

    #[inline]
    pub fn pixel_rgb888(&self, x: u16, y: u16) -> [u8; 3] {
        match self.mode {
            PatternMode::Bars => {
                let idx = ((x as u32 * 8) / self.w.max(1) as u32).min(7) as usize;
                BAR_COLORS[idx]
            }
            PatternMode::Checker => {
                let cell = 32u16;
                let on = ((x / cell) + (y / cell)) & 1 == 0;
                if on { [255, 255, 255] } else { [24, 24, 28] }
            }
            PatternMode::Boxes => {
                let w = self.w;
                let h = self.h;
                let border = x < 4 || y < 4 || x + 4 >= w || y + 4 >= h;
                let cross = (x as i32 - (w / 2) as i32).abs() < 2
                    || (y as i32 - (h / 2) as i32).abs() < 2;
                let box_a = x >= w / 8 && x < (w * 3) / 8 && y >= h / 8 && y < (h * 3) / 8;
                let box_b = x >= (w * 5) / 8 && x < (w * 7) / 8 && y >= h / 8 && y < (h * 3) / 8;
                let box_c = x >= w / 8 && x < (w * 3) / 8 && y >= (h * 5) / 8 && y < (h * 7) / 8;
                let box_d =
                    x >= (w * 5) / 8 && x < (w * 7) / 8 && y >= (h * 5) / 8 && y < (h * 7) / 8;
                if border {
                    [255, 64, 64]
                } else if cross {
                    [64, 255, 64]
                } else if box_a {
                    [255, 0, 0]
                } else if box_b {
                    [0, 255, 0]
                } else if box_c {
                    [0, 0, 255]
                } else if box_d {
                    [255, 255, 0]
                } else {
                    [240, 240, 240]
                }
            }
            PatternMode::Fill => [self.fill_r, self.fill_g, self.fill_b],
            PatternMode::Testcard => self.testcard_pixel(x, y),
            PatternMode::Text => self.text_mode_pixel(x, y),
            PatternMode::Image => self.image_pixel(x, y),
            PatternMode::Photo => self.photo_pixel(x, y),
            PatternMode::Uploaded => self.uploaded_pixel(x, y),
        }
    }
}

fn rgb_to_565_be(rgb: [u8; 3]) -> [u8; 2] {
    let v = (((rgb[0] as u16) & 0xF8) << 8)
        | (((rgb[1] as u16) & 0xFC) << 3)
        | (((rgb[2] as u16) >> 3) & 0x1F);
    v.to_be_bytes()
}

fn rgb_to_luma(rgb: [u8; 3]) -> u8 {
    (((rgb[0] as u16) * 77 + (rgb[1] as u16) * 150 + (rgb[2] as u16) * 29) >> 8) as u8
}

/// Nearest E Ink Spectra 6 palette nibble (ED2208: 0=Black, 1=White, 2=Yellow, 3=Red, 5=Blue, 6=Green).
fn rgb_to_spectra6(rgb: [u8; 3]) -> u8 {
    let mut best_code = 0x1u8;
    let mut best_dist = i32::MAX;
    for &(code, c) in &SPECTRA6_PALETTE {
        let er = rgb[0] as i32 - c[0] as i32;
        let eg = rgb[1] as i32 - c[1] as i32;
        let eb = rgb[2] as i32 - c[2] as i32;
        let d = er * er + eg * eg + eb * eb;
        if d < best_dist {
            best_dist = d;
            best_code = code;
        }
    }
    best_code
}

fn co5300_cmd(spi: &mut Spi<'_, Blocking>, cs: u8, ctx: &BoardContext, cmd: u8, params: &[u8]) {
    ctx.gpio_write(cs, false);
    let _ = spi.half_duplex_write(
        DataMode::Single,
        Command::_8Bit(0x02, DataMode::Single),
        Address::_24Bit((cmd as u32) << 8, DataMode::Single),
        0,
        params,
    );
    ctx.gpio_write(cs, true);
}

fn spi_dc_cmd(spi: &mut Spi<'_, Blocking>, cs: u8, dc: u8, ctx: &BoardContext, cmd: u8, data: &[u8]) {
    ctx.gpio_write(dc, false);
    ctx.gpio_write(cs, false);
    let _ = spi.write(&[cmd]);
    ctx.gpio_write(cs, true);
    if !data.is_empty() {
        ctx.gpio_write(dc, true);
        ctx.gpio_write(cs, false);
        let _ = spi.write(data);
        ctx.gpio_write(cs, true);
    }
}

pub fn display_init(ctx: &mut BoardContext) -> Result<String, String> {
    let d = ctx.board.display;
    if let Some(pwr) = d.power {
        let _ = ctx.set_pin_ref(pwr, true);
        ctx.delay.delay_millis(5);
    }
    if let Some(rst) = d.rst {
        let _ = ctx.set_pin_ref_raw(rst, false);
        ctx.delay.delay_millis(10);
        let _ = ctx.set_pin_ref_raw(rst, true);
        ctx.delay.delay_millis(10);
    }

    match d.kind {
        DisplayKind::Co5300 => {
            let bus = d.spi.ok_or_else(|| String::from("missing qspi bus"))?;
            let cs = d.cs.unwrap_or(39);
            ctx.gpio_write(cs, true);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(20))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("qspi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_sio0(AnyPin::steal(bus.mosi.unwrap_or(41)))
                    .with_sio1(AnyPin::steal(bus.miso.unwrap_or(42)))
                    .with_sio2(AnyPin::steal(bus.io2.unwrap_or(46)))
                    .with_sio3(AnyPin::steal(bus.io3.unwrap_or(45)));
                co5300_cmd(&mut spi, cs, ctx, 0x01, &[]); // SWRESET
                ctx.delay.delay_millis(5);
                co5300_cmd(&mut spi, cs, ctx, 0x11, &[]); // SLPOUT
                ctx.delay.delay_millis(120); // MIPI DCS wake settle
                co5300_cmd(&mut spi, cs, ctx, 0x3A, &[0x55]); // RGB565
                co5300_cmd(&mut spi, cs, ctx, 0x51, &[0xFF]); // Max brightness
                co5300_cmd(&mut spi, cs, ctx, 0x29, &[]); // DISPON
            }
        }
        DisplayKind::Ili9342c => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(3);
            let dc = d.dc.unwrap_or(35);
            ctx.gpio_write(cs, true);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(20))
                    .with_mode(SpiMode::_0);
                // Note: on m5-stackchan, GPIO35 is shared between SPI MISO and LCD DC,
                // so attach only SCK + MOSI for LCD writes.
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("lcd spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(37)));
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x01, &[]); // SWRESET
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x11, &[]); // SLPOUT
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x3A, &[0x55]); // RGB565
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x29, &[]); // DISPON
            }
        }
        DisplayKind::Ssd1677 => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(16);
            let dc = d.dc.unwrap_or(17);
            ctx.gpio_write(cs, true);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("epd spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(14)));
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x12, &[]); // SWRESET
                ctx.delay.delay_millis(5);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x11, &[0x03]); // X inc, Y inc
                let x_end = d.width.saturating_sub(1).to_le_bytes();
                let y_end = d.height.saturating_sub(1).to_le_bytes();
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x44, &[0, 0, x_end[0], x_end[1]]);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x45, &[0, 0, y_end[0], y_end[1]]);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x4E, &[0, 0]);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x4F, &[0, 0]);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x21, &[0x00]); // 4-gray mode
            }
        }
        DisplayKind::Ed2208 => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(44);
            let dc = d.dc.unwrap_or(43);
            ctx.gpio_write(cs, true);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("ed2208 spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(13)));
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x04, &[]); // POWER_ON
                ctx.delay.delay_millis(5);
            }
        }
        DisplayKind::Uc8279c => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(21);
            let dc = d.dc.unwrap_or(14);
            ctx.gpio_write(cs, true);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("uc8279c spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(45)));
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x04, &[]); // POWER_ON
                ctx.delay.delay_millis(5);
            }
        }
        DisplayKind::Ed047tc1 => {
            if let Some(p) = d.par_pwr {
                ctx.gpio_write(p, false);
            }
            if let Some(p) = d.par_oe {
                ctx.gpio_write(p, false);
            }
            if let Some(p) = d.par_spv {
                ctx.gpio_write(p, true);
            }
            if let Some(p) = d.par_ckv {
                ctx.gpio_write(p, false);
            }
            if let Some(p) = d.par_sph {
                ctx.gpio_write(p, true);
            }
            if let Some(p) = d.par_le {
                ctx.gpio_write(p, false);
            }
            if let Some(p) = d.par_cl {
                ctx.gpio_write(p, false);
            }
        }
    }

    ctx.display.initialized = true;
    Ok(format!(
        "{{\"board\":\"{}\",\"width\":{},\"height\":{},\"initialized\":true}}",
        ctx.board.id, d.width, d.height
    ))
}

fn push_frame(ctx: &BoardContext, spec: &RenderSpec) -> Result<(), String> {
    let d = ctx.board.display;
    let w = d.width;
    let h = d.height;

    match d.kind {
        DisplayKind::Co5300 => {
            let bus = d.spi.ok_or_else(|| String::from("missing qspi bus"))?;
            let cs = d.cs.unwrap_or(39);
            let xs = d.offset_x;
            let xe = d.offset_x + w.saturating_sub(1);
            let ys = d.offset_y;
            let ye = d.offset_y + h.saturating_sub(1);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(20))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("qspi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_sio0(AnyPin::steal(bus.mosi.unwrap_or(41)))
                    .with_sio1(AnyPin::steal(bus.miso.unwrap_or(42)))
                    .with_sio2(AnyPin::steal(bus.io2.unwrap_or(46)))
                    .with_sio3(AnyPin::steal(bus.io3.unwrap_or(45)));
                co5300_cmd(
                    &mut spi,
                    cs,
                    ctx,
                    0x2A,
                    &[
                        (xs >> 8) as u8,
                        xs as u8,
                        (xe >> 8) as u8,
                        xe as u8,
                    ],
                );
                co5300_cmd(
                    &mut spi,
                    cs,
                    ctx,
                    0x2B,
                    &[
                        (ys >> 8) as u8,
                        ys as u8,
                        (ye >> 8) as u8,
                        ye as u8,
                    ],
                );
                let mut row_buf = vec![0u8; w as usize * 2];
                for y in 0..h {
                    for x in 0..w {
                        let px = rgb_to_565_be(spec.pixel_rgb888(x, y));
                        let o = x as usize * 2;
                        row_buf[o] = px[0];
                        row_buf[o + 1] = px[1];
                    }
                    // Chunk QSPI non-DMA half_duplex_write to <= 64 bytes (32 RGB565 pixels),
                    // matching the ESP32-S3 SPI FIFO depth.
                    let mut first_in_frame = y == 0;
                    for chunk in row_buf.chunks(64) {
                        let dcs = if first_in_frame { 0x2Cu32 } else { 0x3Cu32 };
                        first_in_frame = false;
                        ctx.gpio_write(cs, false);
                        let _ = spi.half_duplex_write(
                            DataMode::Quad,
                            Command::_8Bit(0x32, DataMode::Single),
                            Address::_24Bit(dcs << 8, DataMode::Single),
                            0,
                            chunk,
                        );
                        ctx.gpio_write(cs, true);
                    }
                }
                co5300_cmd(&mut spi, cs, ctx, 0x29, &[]); // DISPON
            }
        }
        DisplayKind::Ili9342c => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(3);
            let dc = d.dc.unwrap_or(35);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(20))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("lcd spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(37)));
                let xe = w.saturating_sub(1);
                let ye = h.saturating_sub(1);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x2A, &[0, 0, (xe >> 8) as u8, xe as u8]);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x2B, &[0, 0, (ye >> 8) as u8, ye as u8]);
                ctx.gpio_write(dc, false);
                ctx.gpio_write(cs, false);
                let _ = spi.write(&[0x2C]);
                ctx.gpio_write(cs, true);
                let mut row_buf = vec![0u8; w as usize * 2];
                ctx.gpio_write(dc, true);
                ctx.gpio_write(cs, false);
                for y in 0..h {
                    for x in 0..w {
                        let px = rgb_to_565_be(spec.pixel_rgb888(x, y));
                        let o = x as usize * 2;
                        row_buf[o] = px[0];
                        row_buf[o + 1] = px[1];
                    }
                    let _ = spi.write(&row_buf);
                }
                ctx.gpio_write(cs, true);
            }
        }
        DisplayKind::Ssd1677 => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(16);
            let dc = d.dc.unwrap_or(17);
            let row_bytes = (w as usize).div_ceil(8);
            let mut row_buf = vec![0u8; row_bytes];
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("epd spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(14)));
                let is_partial = spec.refresh_mode == DisplayRefreshMode::Partial;
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x21, &[if is_partial { 0x40 } else { 0x00 }]);
                let planes = if is_partial { 1u8 } else { 2u8 };
                for plane in 0..planes {
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x4E, &[0, 0]);
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x4F, &[0, 0]);
                    let cmd = if plane == 0 { 0x24 } else { 0x26 };
                    ctx.gpio_write(dc, false);
                    ctx.gpio_write(cs, false);
                    let _ = spi.write(&[cmd]);
                    ctx.gpio_write(cs, true);
                    ctx.gpio_write(dc, true);
                    ctx.gpio_write(cs, false);
                    for y in 0..h {
                        row_buf.fill(0);
                        for x in 0..w {
                            let luma = rgb_to_luma(spec.pixel_rgb888(x, y));
                            let bit = if is_partial {
                                u8::from(luma >= 128)
                            } else {
                                let g2 = luma >> 6;
                                if plane == 0 { g2 & 1 } else { (g2 >> 1) & 1 }
                            };
                            if bit != 0 {
                                row_buf[x as usize / 8] |= 1 << (7 - (x & 7));
                            }
                        }
                        let _ = spi.write(&row_buf);
                    }
                    ctx.gpio_write(cs, true);
                }
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x22, &[if is_partial { 0xFF } else { 0xF7 }]);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x20, &[]); // MASTER_ACTIVATION
            }
        }
        DisplayKind::Ed2208 => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(44);
            let dc = d.dc.unwrap_or(43);
            let row_bytes = (w as usize).div_ceil(2);
            let mut row_buf = vec![0u8; row_bytes];
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("ed2208 spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(13)));
                ctx.gpio_write(dc, false);
                ctx.gpio_write(cs, false);
                let _ = spi.write(&[0x10]);
                ctx.gpio_write(cs, true);
                ctx.gpio_write(dc, true);
                ctx.gpio_write(cs, false);
                for y in 0..h {
                    for xb in 0..row_bytes {
                        let x0 = (xb * 2) as u16;
                        let c0 = rgb_to_spectra6(spec.pixel_rgb888(x0, y));
                        let c1 = if x0 + 1 < w {
                            rgb_to_spectra6(spec.pixel_rgb888(x0 + 1, y))
                        } else {
                            0x1
                        };
                        row_buf[xb] = (c0 << 4) | c1;
                    }
                    let _ = spi.write(&row_buf);
                }
                ctx.gpio_write(cs, true);
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x12, &[]); // DISPLAY_REFRESH
            }
        }
        DisplayKind::Uc8279c => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(21);
            let dc = d.dc.unwrap_or(14);
            let row_bytes = (w as usize).div_ceil(8);
            let mut row_buf = vec![0u8; row_bytes];
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("uc8279c spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(45)));
                let gray4 = spec.refresh_mode == DisplayRefreshMode::Gray4;
                let cmds: &[u8] = if gray4 { &[0x10, 0x13] } else { &[0x13] };
                for &cmd in cmds {
                    ctx.gpio_write(dc, false);
                    ctx.gpio_write(cs, false);
                    let _ = spi.write(&[cmd]);
                    ctx.gpio_write(cs, true);
                    ctx.gpio_write(dc, true);
                    ctx.gpio_write(cs, false);
                    for y in 0..h {
                        row_buf.fill(0);
                        for x in 0..w {
                            let luma = rgb_to_luma(spec.pixel_rgb888(x, y));
                            let bit = if gray4 {
                                let g2 = luma >> 6;
                                if cmd == 0x10 { g2 & 1 } else { (g2 >> 1) & 1 }
                            } else {
                                u8::from(luma >= 128)
                            };
                            if bit != 0 {
                                row_buf[x as usize / 8] |= 1 << (7 - (x & 7));
                            }
                        }
                        let _ = spi.write(&row_buf);
                    }
                    ctx.gpio_write(cs, true);
                }
                spi_dc_cmd(&mut spi, cs, dc, ctx, 0x12, &[]); // DISPLAY_REFRESH
            }
        }
        DisplayKind::Ed047tc1 => {
            if let (Some(pwr), Some(spv), Some(ckv), Some(oe), Some(le), Some(cl), Some(sph)) = (
                d.par_pwr, d.par_spv, d.par_ckv, d.par_oe, d.par_le, d.par_cl, d.par_sph,
            ) {
                // Fast GPIO direct-register helper (only touches changed bits!)
                #[inline]
                fn set_pin_fast(pin: u8, high: bool) {
                    let gpio = esp_hal::peripherals::GPIO::regs();
                    if pin < 32 {
                        let mask = 1u32 << pin;
                        if high {
                            gpio.out_w1ts().write(|w| unsafe { w.bits(mask) });
                        } else {
                            gpio.out_w1tc().write(|w| unsafe { w.bits(mask) });
                        }
                    } else {
                        let mask = 1u32 << (pin - 32);
                        if high {
                            gpio.out1_w1ts().write(|w| unsafe { w.bits(mask) });
                        } else {
                            gpio.out1_w1tc().write(|w| unsafe { w.bits(mask) });
                        }
                    }
                }
                let data_pins = d.par_data;
                // Initialize all ED047TC1 pins as push-pull outputs once
                for &p in &data_pins {
                    ctx.gpio_write(p, false);
                }
                ctx.gpio_write(oe, false);
                ctx.gpio_write(spv, true);
                ctx.gpio_write(ckv, false);
                ctx.gpio_write(sph, true);
                ctx.gpio_write(le, false);
                ctx.gpio_write(cl, false);
                ctx.gpio_write(pwr, false);
                ctx.delay.delay_micros(2);
                set_pin_fast(pwr, true);
                set_pin_fast(oe, true);

                // Frame pass: clear to white (0b10), then darken pixels proportional to luma.
                // 4 pixels/byte, 240 bytes/row x 540 rows. Keep one real clocked pass per refresh
                // so cosim GpioLevel finishes in a few seconds while exercising all 15 pins.
                let row_bytes = (w as usize).div_ceil(4);
                let mut last_byte = 0u8;
                set_pin_fast(spv, false);
                set_pin_fast(ckv, true);
                set_pin_fast(ckv, false);
                set_pin_fast(spv, true);
                for y in 0..h {
                    set_pin_fast(sph, false);
                    set_pin_fast(le, true);
                    set_pin_fast(le, false);
                    for xb in 0..row_bytes {
                        let mut b = 0u8;
                        for sub in 0..4 {
                            let x = (xb * 4 + sub) as u16;
                            let luma = if x < w {
                                rgb_to_luma(spec.pixel_rgb888(x, y))
                            } else {
                                255
                            };
                            let code = if luma < 128 { 0b01u8 } else { 0b10u8 };
                            b |= code << (6 - sub * 2);
                        }
                        let diff = b ^ last_byte;
                        if diff != 0 {
                            for bit in 0..8 {
                                if (diff & (1 << bit)) != 0 {
                                    set_pin_fast(data_pins[bit], (b & (1 << bit)) != 0);
                                }
                            }
                            last_byte = b;
                        }
                        set_pin_fast(cl, true);
                        set_pin_fast(cl, false);
                    }
                    set_pin_fast(sph, true);
                    set_pin_fast(ckv, true);
                    set_pin_fast(ckv, false);
                }
                set_pin_fast(oe, false);
                set_pin_fast(pwr, false);
            }
        }
    }

    Ok(())
}

pub fn display_pattern(
    ctx: &mut BoardContext,
    mode: PatternMode,
    r: u8,
    g: u8,
    b: u8,
) -> Result<String, String> {
    if !ctx.display.initialized {
        let _ = display_init(ctx)?;
    }
    ctx.display.mode = mode;
    ctx.display.r = r;
    ctx.display.g = g;
    ctx.display.b = b;
    let spec = RenderSpec::from_ctx(ctx);
    push_frame(ctx, &spec)?;

    let mode_name = match mode {
        PatternMode::Bars => "bars",
        PatternMode::Checker => "checker",
        PatternMode::Boxes => "boxes",
        PatternMode::Fill => "fill",
        PatternMode::Testcard => "testcard",
        PatternMode::Text => "text",
        PatternMode::Image => "image",
        PatternMode::Photo => "photo",
        PatternMode::Uploaded => "uploaded",
    };
    Ok(format!(
        "{{\"pattern\":\"{}\",\"width\":{},\"height\":{},\"rgb\":[{},{},{}]}}",
        mode_name, spec.w, spec.h, r, g, b
    ))
}

pub fn display_text(ctx: &mut BoardContext, text: &str) -> Result<String, String> {
    if !ctx.display.initialized {
        let _ = display_init(ctx)?;
    }
    ctx.display.set_text(text);
    ctx.display.mode = PatternMode::Text;
    let spec = RenderSpec::from_ctx(ctx);
    push_frame(ctx, &spec)?;
    let stored = core::str::from_utf8(ctx.display.text_bytes()).unwrap_or("");
    Ok(format!(
        "{{\"pattern\":\"text\",\"width\":{},\"height\":{},\"text\":\"{}\"}}",
        spec.w,
        spec.h,
        json_escape(stored)
    ))
}

/// Stream the firmware's logical rendered image row-by-row over UART as base64 RGB888 chunks.
/// Zero full-frame RAM allocation!
pub fn display_dump(
    ctx: &BoardContext,
    uart: &mut Uart<'_, Blocking>,
    scale: u16,
) -> Result<String, String> {
    let scale = scale.max(1);
    let spec = RenderSpec::from_ctx(ctx);
    let src_w = spec.w;
    let src_h = spec.h;
    let out_w = src_w.div_ceil(scale);
    let out_h = src_h.div_ceil(scale);

    let mut hasher = Sha256::new();
    let mut b64_buf = String::with_capacity(700);
    let mut chunk = [0u8; 480]; // multiple of 3 -> no mid-stream '=' padding
    let mut chunk_len = 0usize;
    let mut seq = 0usize;
    let mut total_bytes = 0usize;

    for oy in 0..out_h {
        let sy = (oy * scale).min(src_h.saturating_sub(1));
        for ox in 0..out_w {
            let sx = (ox * scale).min(src_w.saturating_sub(1));
            let px = spec.pixel_rgb888(sx, sy);
            chunk[chunk_len..chunk_len + 3].copy_from_slice(&px);
            chunk_len += 3;
            if chunk_len == chunk.len() {
                hasher.update(&chunk);
                uart_emit_chunk(uart, seq, &chunk, &mut b64_buf);
                seq += 1;
                total_bytes += chunk.len();
                chunk_len = 0;
            }
        }
    }
    if chunk_len > 0 {
        hasher.update(&chunk[..chunk_len]);
        uart_emit_chunk(uart, seq, &chunk[..chunk_len], &mut b64_buf);
        total_bytes += chunk_len;
    }
    let sha = hasher.finalize_hex();
    Ok(format!(
        "{{\"kind\":\"image\",\"width\":{},\"height\":{},\"format\":\"rgb888\",\"scale\":{},\"mode\":\"{}\",\"brightness\":{},\"sleeping\":{},\"bytes\":{},\"sha256\":\"{}\"}}",
        out_w, out_h, scale, refresh_mode_str(ctx.display.refresh_mode), ctx.display.brightness, ctx.display.sleeping, total_bytes, sha
    ))
}

fn refresh_mode_str(m: DisplayRefreshMode) -> &'static str {
    match m {
        DisplayRefreshMode::Full => "full",
        DisplayRefreshMode::Partial => "partial",
        DisplayRefreshMode::Gray4 => "gray4",
    }
}

pub fn display_mode(ctx: &mut BoardContext, mode_str: &str) -> Result<String, String> {
    let mode = match mode_str {
        "full" => DisplayRefreshMode::Full,
        "partial" => DisplayRefreshMode::Partial,
        "gray4" => DisplayRefreshMode::Gray4,
        _ => return Err(String::from("usage: display mode <full|partial|gray4>")),
    };
    ctx.display.refresh_mode = mode;
    if ctx.display.initialized {
        let spec = RenderSpec::from_ctx(ctx);
        push_frame(ctx, &spec)?;
    }
    Ok(format!(
        "{{\"mode\":\"{}\",\"display\":\"{}\"}}",
        refresh_mode_str(mode),
        display_kind_str(ctx.board.display.kind)
    ))
}

pub fn display_brightness(ctx: &mut BoardContext, level: u8) -> Result<String, String> {
    if !ctx.display.initialized {
        let _ = display_init(ctx)?;
    }
    ctx.display.brightness = level;
    let d = ctx.board.display;
    if d.kind == DisplayKind::Co5300 {
        let bus = d.spi.ok_or_else(|| String::from("missing qspi bus"))?;
        let cs = d.cs.unwrap_or(39);
        unsafe {
            let cfg = SpiConfig::default()
                .with_frequency(Rate::from_mhz(20))
                .with_mode(SpiMode::_0);
            let mut spi = Spi::new(SPI2::steal(), cfg)
                .map_err(|_| String::from("qspi init failed"))?
                .with_sck(AnyPin::steal(bus.sclk))
                .with_sio0(AnyPin::steal(bus.mosi.unwrap_or(41)))
                .with_sio1(AnyPin::steal(bus.miso.unwrap_or(42)))
                .with_sio2(AnyPin::steal(bus.io2.unwrap_or(46)))
                .with_sio3(AnyPin::steal(bus.io3.unwrap_or(45)));
            co5300_cmd(&mut spi, cs, ctx, 0x51, &[level]);
        }
    }
    Ok(format!(
        "{{\"brightness\":{},\"display\":\"{}\"}}",
        level,
        display_kind_str(d.kind)
    ))
}

pub fn display_sleep(ctx: &mut BoardContext, sleep: bool) -> Result<String, String> {
    if !ctx.display.initialized {
        let _ = display_init(ctx)?;
    }
    let d = ctx.board.display;
    match d.kind {
        DisplayKind::Co5300 => {
            let bus = d.spi.ok_or_else(|| String::from("missing qspi bus"))?;
            let cs = d.cs.unwrap_or(39);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(20))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("qspi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_sio0(AnyPin::steal(bus.mosi.unwrap_or(41)))
                    .with_sio1(AnyPin::steal(bus.miso.unwrap_or(42)))
                    .with_sio2(AnyPin::steal(bus.io2.unwrap_or(46)))
                    .with_sio3(AnyPin::steal(bus.io3.unwrap_or(45)));
                if sleep {
                    co5300_cmd(&mut spi, cs, ctx, 0x28, &[]); // DISPOFF
                    co5300_cmd(&mut spi, cs, ctx, 0x10, &[]); // SLPIN
                } else {
                    co5300_cmd(&mut spi, cs, ctx, 0x11, &[]); // SLPOUT
                    ctx.delay.delay_millis(120);
                    co5300_cmd(&mut spi, cs, ctx, 0x29, &[]); // DISPON
                }
            }
        }
        DisplayKind::Ili9342c => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(3);
            let dc = d.dc.unwrap_or(35);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(20))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("lcd spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(37)));
                if sleep {
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x28, &[]); // DISPOFF
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x10, &[]); // SLPIN
                } else {
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x11, &[]); // SLPOUT
                    ctx.delay.delay_millis(120);
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x29, &[]); // DISPON
                }
            }
        }
        DisplayKind::Ssd1677 => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(16);
            let dc = d.dc.unwrap_or(17);
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("epd spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(14)));
                if sleep {
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x10, &[0x01]); // deep sleep
                } else {
                    if let Some(rst) = d.rst {
                        let _ = ctx.set_pin_ref_raw(rst, false);
                        ctx.delay.delay_millis(5);
                        let _ = ctx.set_pin_ref_raw(rst, true);
                        ctx.delay.delay_millis(5);
                    }
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x12, &[]); // SWRESET wake
                    ctx.delay.delay_millis(10);
                }
            }
        }
        DisplayKind::Ed2208 | DisplayKind::Uc8279c => {
            let bus = d.spi.ok_or_else(|| String::from("missing spi bus"))?;
            let cs = d.cs.unwrap_or(if d.kind == DisplayKind::Ed2208 { 44 } else { 21 });
            let dc = d.dc.unwrap_or(if d.kind == DisplayKind::Ed2208 { 43 } else { 14 });
            let mosi = bus.mosi.unwrap_or(if d.kind == DisplayKind::Ed2208 { 13 } else { 45 });
            unsafe {
                let cfg = SpiConfig::default()
                    .with_frequency(Rate::from_mhz(10))
                    .with_mode(SpiMode::_0);
                let mut spi = Spi::new(SPI2::steal(), cfg)
                    .map_err(|_| String::from("epd spi init failed"))?
                    .with_sck(AnyPin::steal(bus.sclk))
                    .with_mosi(AnyPin::steal(mosi));
                if sleep {
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x02, &[]); // POWER_OFF
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x07, &[0xA5]); // DEEP_SLEEP
                } else {
                    if let Some(rst) = d.rst {
                        let _ = ctx.set_pin_ref_raw(rst, false);
                        ctx.delay.delay_millis(5);
                        let _ = ctx.set_pin_ref_raw(rst, true);
                        ctx.delay.delay_millis(5);
                    }
                    spi_dc_cmd(&mut spi, cs, dc, ctx, 0x04, &[]); // POWER_ON
                    ctx.delay.delay_millis(10);
                }
            }
        }
        DisplayKind::Ed047tc1 => {
            if let Some(p) = d.par_pwr {
                ctx.gpio_write(p, !sleep);
            }
        }
    }
    ctx.display.sleeping = sleep;
    Ok(format!(
        "{{\"sleeping\":{},\"display\":\"{}\"}}",
        sleep,
        display_kind_str(d.kind)
    ))
}

pub fn display_upload_begin(ctx: &mut BoardContext, w: u16, h: u16) -> Result<String, String> {
    if w == 0 || h == 0 {
        return Err(String::from("upload width and height must be > 0"));
    }
    let expected = (w as usize).saturating_mul(h as usize).saturating_mul(2);
    if expected > MAX_UPLOAD_BYTES {
        return Err(format!(
            "upload image too large ({} bytes > max {})",
            expected, MAX_UPLOAD_BYTES
        ));
    }
    ctx.display.upload_buf.clear();
    ctx.display.upload_buf.reserve(expected);
    ctx.display.upload_w = w;
    ctx.display.upload_h = h;
    ctx.display.upload_expected = expected;
    Ok(format!(
        "{{\"upload\":\"ready\",\"width\":{},\"height\":{},\"expected_bytes\":{}}}",
        w, h, expected
    ))
}

pub fn display_upload_chunk(ctx: &mut BoardContext, b64: &str) -> Result<String, String> {
    if ctx.display.upload_expected == 0 {
        return Err(String::from("no upload active (run display upload begin <w> <h>)"));
    }
    let before = ctx.display.upload_buf.len();
    base64_decode(b64, &mut ctx.display.upload_buf).map_err(String::from)?;
    if ctx.display.upload_buf.len() > ctx.display.upload_expected {
        ctx.display.upload_buf.truncate(before);
        return Err(String::from("upload chunk exceeds expected byte count"));
    }
    Ok(format!(
        "{{\"received\":{},\"expected\":{}}}",
        ctx.display.upload_buf.len(),
        ctx.display.upload_expected
    ))
}

pub fn display_upload_show(ctx: &mut BoardContext) -> Result<String, String> {
    if ctx.display.upload_expected == 0 || ctx.display.upload_buf.len() != ctx.display.upload_expected {
        return Err(format!(
            "upload incomplete ({} / {} bytes)",
            ctx.display.upload_buf.len(),
            ctx.display.upload_expected
        ));
    }
    if !ctx.display.initialized {
        let _ = display_init(ctx)?;
    }
    ctx.display.mode = PatternMode::Uploaded;
    let spec = RenderSpec::from_ctx(ctx);
    push_frame(ctx, &spec)?;
    Ok(format!(
        "{{\"pattern\":\"uploaded\",\"src_width\":{},\"src_height\":{},\"width\":{},\"height\":{},\"bytes\":{}}}",
        ctx.display.upload_w,
        ctx.display.upload_h,
        spec.w,
        spec.h,
        ctx.display.upload_buf.len()
    ))
}
