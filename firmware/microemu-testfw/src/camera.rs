use crate::{
    codec::{Sha256, uart_emit_chunk},
    hw::BoardContext,
};
use alloc::{format, string::String};
use esp_hal::{
    Blocking,
    dma::{DmaDescriptor, DmaRxStreamBuf, aligned::DmaAlignedMut},
    gpio::AnyPin,
    lcd_cam::{
        LcdCam,
        cam::{Camera, Config as CamConfig, EofMode, VhdeMode},
    },
    peripherals::{DMA_CH0, LCD_CAM},
    time::{Duration, Instant, Rate},
    uart::Uart,
};

const CAP_W: usize = 80;
const CAP_H: usize = 60;
const CAM_DMA_BYTES: usize = 8 * 1024;
const CAM_DMA_CHUNK: usize = 1024;
const CAM_DMA_DESCS: usize = CAM_DMA_BYTES / CAM_DMA_CHUNK;

#[repr(align(4))]
struct AlignedCamBuf(#[allow(dead_code)] [u8; CAM_DMA_BYTES]);
#[repr(align(4))]
struct AlignedCamDesc(#[allow(dead_code)] [DmaDescriptor; CAM_DMA_DESCS]);

static mut CAM_DMA_MEM: AlignedCamBuf = AlignedCamBuf([0u8; CAM_DMA_BYTES]);
static mut CAM_DMA_DESC: AlignedCamDesc = AlignedCamDesc([DmaDescriptor::EMPTY; CAM_DMA_DESCS]);
static mut CAM_FRAME: [u16; CAP_W * CAP_H] = [0u16; CAP_W * CAP_H];

#[inline]
fn rgb565_to_rgb888(px: u16) -> [u8; 3] {
    let r5 = ((px >> 11) & 0x1F) as u8;
    let g6 = ((px >> 5) & 0x3F) as u8;
    let b5 = (px & 0x1F) as u8;
    [
        (r5 << 3) | (r5 >> 2),
        (g6 << 2) | (g6 >> 4),
        (b5 << 3) | (b5 >> 2),
    ]
}

pub fn camera_capture(ctx: &mut BoardContext) -> Result<String, String> {
    let cam_spec = ctx
        .board
        .camera
        .ok_or_else(|| String::from("board has no camera"))?;

    if let Some(rst) = cam_spec.rst {
        let _ = ctx.set_pin_ref_raw(rst, false);
        ctx.delay.delay_millis(2);
        let _ = ctx.set_pin_ref_raw(rst, true);
        ctx.delay.delay_millis(5);
    }

    let mut pid = [0u8; 1];
    ctx.i2c_read_reg(cam_spec.i2c_bus, cam_spec.addr, 0x00, &mut pid)?;
    if pid[0] != 0x9B {
        return Err(format!("unexpected camera PID 0x{:02X}", pid[0]));
    }

    let src_w = cam_spec.width.max(1) as usize;
    let src_h = cam_spec.height.max(1) as usize;
    let expected_bytes = src_w * src_h * 2;
    let x_step = (src_w / CAP_W).max(1);
    let y_step = (src_h / CAP_H).max(1);

    let mut bytes_received = 0usize;
    let mut odd_byte: Option<u8> = None;
    let mut px_idx = 0usize;
    let mut tmp = [0u8; 1024];

    unsafe {
        let frame_ptr = core::ptr::addr_of_mut!(CAM_FRAME) as *mut u16;
        for i in 0..(CAP_W * CAP_H) {
            frame_ptr.add(i).write(0);
        }

        let buf_slice: &'static mut [u8] =
            core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(CAM_DMA_MEM) as *mut u8, CAM_DMA_BYTES);
        let desc_slice: &'static mut [DmaDescriptor] =
            core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(CAM_DMA_DESC) as *mut DmaDescriptor, CAM_DMA_DESCS);
        let dma_buf = DmaRxStreamBuf::new(
            DmaAlignedMut::new_unchecked(desc_slice),
            DmaAlignedMut::new_unchecked(buf_slice),
        )
        .map_err(|_| String::from("cam dma buf init failed"))?;

        let cfg = CamConfig::default()
            .with_frequency(Rate::from_mhz(20))
            .with_vh_de_mode(VhdeMode::De)
            .with_eof_mode(EofMode::VsyncSignal);
        let lcd_cam = LcdCam::new(LCD_CAM::steal());
        let camera = Camera::new(lcd_cam.cam, DMA_CH0::steal(), cfg)
            .map_err(|_| String::from("lcd_cam init failed"))?
            .with_pixel_clock(AnyPin::steal(cam_spec.pclk))
            .with_vsync(AnyPin::steal(cam_spec.vsync))
            .with_h_enable(AnyPin::steal(cam_spec.href))
            .with_data0(AnyPin::steal(cam_spec.data_pins[0]))
            .with_data1(AnyPin::steal(cam_spec.data_pins[1]))
            .with_data2(AnyPin::steal(cam_spec.data_pins[2]))
            .with_data3(AnyPin::steal(cam_spec.data_pins[3]))
            .with_data4(AnyPin::steal(cam_spec.data_pins[4]))
            .with_data5(AnyPin::steal(cam_spec.data_pins[5]))
            .with_data6(AnyPin::steal(cam_spec.data_pins[6]))
            .with_data7(AnyPin::steal(cam_spec.data_pins[7]));

        let mut xfer = camera
            .receive(dma_buf)
            .map_err(|_| String::from("camera receive start failed"))?;
        LCD_CAM::regs().cam_ctrl().modify(|_, w| w.cam_stop_en().clear_bit());

        let start = Instant::now();
        let timeout = Duration::from_millis(1200);
        while bytes_received < expected_bytes && start.elapsed() < timeout {
            let avail = xfer.available_bytes();
            if avail == 0 {
                continue;
            }
            let want = avail.min(tmp.len()).min(expected_bytes - bytes_received);
            let n = xfer.pop(&mut tmp[..want]);
            if n == 0 {
                continue;
            }
            bytes_received += n;

            let mut i = 0usize;
            if let Some(hi) = odd_byte.take() {
                let lo = tmp[0];
                i = 1;
                let y = px_idx / src_w;
                let x = px_idx % src_w;
                if y % y_step == 0 && x % x_step == 0 {
                    let dy = y / y_step;
                    let dx = x / x_step;
                    if dy < CAP_H && dx < CAP_W {
                        frame_ptr
                            .add(dy * CAP_W + dx)
                            .write(u16::from_be_bytes([hi, lo]));
                    }
                }
                px_idx += 1;
            }
            while i + 1 < n {
                let hi = tmp[i];
                let lo = tmp[i + 1];
                i += 2;
                let y = px_idx / src_w;
                let x = px_idx % src_w;
                if y % y_step == 0 && x % x_step == 0 {
                    let dy = y / y_step;
                    let dx = x / x_step;
                    if dy < CAP_H && dx < CAP_W {
                        frame_ptr
                            .add(dy * CAP_W + dx)
                            .write(u16::from_be_bytes([hi, lo]));
                    }
                }
                px_idx += 1;
            }
            if i < n {
                odd_byte = Some(tmp[i]);
            }
        }

        let _ = xfer.stop();
    }

    let mut unique: [u16; 32] = [0; 32];
    let mut unique_count = 0usize;
    let mut bars = [0u16; 8];
    unsafe {
        let frame_ptr = core::ptr::addr_of!(CAM_FRAME) as *const u16;
        for i in 0..(CAP_W * CAP_H) {
            let px = frame_ptr.add(i).read();
            let mut seen = false;
            for &u in &unique[..unique_count] {
                if u == px {
                    seen = true;
                    break;
                }
            }
            if !seen && unique_count < unique.len() {
                unique[unique_count] = px;
                unique_count += 1;
            }
        }
        let rows_cap = (bytes_received / (src_w * 2) / y_step).max(1).min(CAP_H);
        let mid_y = rows_cap / 2;
        for (bi, slot) in bars.iter_mut().enumerate() {
            let sx = (bi * CAP_W + CAP_W / 2) / 8;
            *slot = frame_ptr.add(mid_y * CAP_W + sx).read();
        }
    }

    ctx.camera.captured = bytes_received > 0;
    ctx.camera.width = CAP_W as u16;
    ctx.camera.height = CAP_H as u16;
    ctx.camera.bytes_received = bytes_received as u32;
    ctx.camera.unique_colors = unique_count as u32;

    if bytes_received == 0 {
        return Err(String::from("no DVP bytes received from camera"));
    }

    let mut bar_hex = String::new();
    for (i, &c) in bars.iter().enumerate() {
        if i > 0 {
            bar_hex.push(',');
        }
        bar_hex.push_str(&format!("\"0x{:04X}\"", c));
    }

    Ok(format!(
        "{{\"pid\":\"0x{:02X}\",\"src_width\":{},\"src_height\":{},\"width\":{},\"height\":{},\"bytes_received\":{},\"expected_bytes\":{},\"unique_colors\":{},\"bar_colors\":[{}]}}",
        pid[0], src_w, src_h, CAP_W, CAP_H, bytes_received, expected_bytes, unique_count, bar_hex
    ))
}

pub fn camera_dump(
    ctx: &BoardContext,
    uart: &mut Uart<'_, Blocking>,
) -> Result<String, String> {
    if !ctx.camera.captured {
        return Err(String::from("no camera frame captured yet (run camera capture first)"));
    }
    let mut hasher = Sha256::new();
    let mut b64_buf = String::with_capacity(700);
    let mut chunk = [0u8; 480];
    let mut chunk_len = 0usize;
    let mut seq = 0usize;
    let mut total_bytes = 0usize;

    unsafe {
        let frame_ptr = core::ptr::addr_of!(CAM_FRAME) as *const u16;
        for i in 0..(CAP_W * CAP_H) {
            let rgb = rgb565_to_rgb888(frame_ptr.add(i).read());
            chunk[chunk_len..chunk_len + 3].copy_from_slice(&rgb);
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

    let hex = hasher.finalize_hex();
    Ok(format!(
        "{{\"kind\":\"image\",\"source\":\"camera\",\"width\":{},\"height\":{},\"format\":\"rgb888\",\"bytes\":{},\"sha256\":\"{}\"}}",
        CAP_W, CAP_H, total_bytes, hex
    ))
}
