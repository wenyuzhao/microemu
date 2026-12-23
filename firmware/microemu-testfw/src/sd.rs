use crate::{
    boards::{SdSpec, SpiBusSpec},
    codec::{format_hex, json_escape},
    hw::BoardContext,
};
use alloc::{format, string::String, vec::Vec};
use esp_hal::{
    Blocking,
    dma::aligned::InternalMemory,
    gpio::AnyPin,
    peripherals::{SDHOST, SPI2},
    sdmmc::{
        BusWidth, CommandFlags, Config as SdmmcConfig, ResponseLen, SdHostController,
        SlotConfig,
    },
    spi::{
        Mode as SpiMode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
};

fn with_sd_spi<R>(
    _ctx: &BoardContext,
    bus: SpiBusSpec,
    freq_hz: u32,
    f: impl FnOnce(&mut Spi<'_, Blocking>) -> R,
) -> Result<R, String> {
    unsafe {
        let cfg = SpiConfig::default()
            .with_frequency(Rate::from_hz(freq_hz))
            .with_mode(SpiMode::_0);
        let mut spi = Spi::new(SPI2::steal(), cfg)
            .map_err(|_| String::from("sd spi init failed"))?
            .with_sck(AnyPin::steal(bus.sclk))
            .with_mosi(AnyPin::steal(bus.mosi.unwrap_or(38)))
            .with_miso(AnyPin::steal(bus.miso.unwrap_or(40)));
        Ok(f(&mut spi))
    }
}

fn with_sdmmc_slot<R>(
    clk: u8,
    cmd: u8,
    d0: u8,
    d1: u8,
    d2: u8,
    d3: u8,
    width: BusWidth,
    hz: u32,
    f: impl FnOnce(&mut esp_hal::sdmmc::Slot<'_, 0, Blocking>) -> Result<R, String>,
) -> Result<R, String> {
    unsafe {
        let ctrl = SdHostController::new(SDHOST::steal(), SdmmcConfig::default())
            .map_err(|e| format!("sdmmc ctrl init failed: {:?}", e))?;
        let mut slot = ctrl
            .slot::<0>(SlotConfig::default())
            .map_err(|e| format!("sdmmc slot0 failed: {:?}", e))?
            .with_clk(AnyPin::steal(clk))
            .with_cmd(AnyPin::steal(cmd))
            .with_data0(AnyPin::steal(d0))
            .with_data1(AnyPin::steal(d1))
            .with_data2(AnyPin::steal(d2))
            .with_data3(AnyPin::steal(d3));
        slot.set_bus_low_level(width, hz)
            .map_err(|e| format!("sdmmc bus cfg failed: {:?}", e))?;
        f(&mut slot)
    }
}

fn sd_send_cmd(
    spi: &mut Spi<'_, Blocking>,
    ctx: &BoardContext,
    cs: u8,
    cmd: u8,
    arg: u32,
    crc: u8,
) -> u8 {
    let mut dummy = [0xFFu8; 1];
    ctx.gpio_write(cs, true);
    let _ = spi.transfer(&mut dummy);
    ctx.gpio_write(cs, false);
    let a = arg.to_be_bytes();
    let mut pkt = [0x40 | (cmd & 0x3F), a[0], a[1], a[2], a[3], crc];
    let _ = spi.transfer(&mut pkt);
    for _ in 0..16 {
        let mut b = [0xFFu8; 1];
        let _ = spi.transfer(&mut b);
        if (b[0] & 0x80) == 0 {
            return b[0];
        }
    }
    0xFF
}

fn sd_power_on(ctx: &BoardContext, power: Option<u8>, active_low: bool) {
    if let Some(p) = power {
        let level = !active_low;
        ctx.gpio_write(p, level);
        ctx.delay.delay_millis(5);
    }
}

fn sd_spi_read_block_raw(
    ctx: &BoardContext,
    bus: SpiBusSpec,
    cs: u8,
    is_sdhc: bool,
    lba: u32,
) -> Result<[u8; 512], String> {
    let addr = if is_sdhc { lba } else { lba.saturating_mul(512) };
    with_sd_spi(ctx, bus, 4_000_000, |spi| {
        let r1 = sd_send_cmd(spi, ctx, cs, 17, addr, 0xFF);
        if r1 != 0x00 {
            ctx.gpio_write(cs, true);
            return Err(format!("CMD17 failed r1=0x{:02X}", r1));
        }
        let mut token = 0xFFu8;
        for _ in 0..1024 {
            let mut b = [0xFFu8; 1];
            let _ = spi.transfer(&mut b);
            if b[0] != 0xFF {
                token = b[0];
                break;
            }
        }
        if token != 0xFE {
            ctx.gpio_write(cs, true);
            return Err(format!("CMD17 bad token=0x{:02X}", token));
        }
        let mut buf = [0xFFu8; 512];
        let _ = spi.transfer(&mut buf);
        let mut crc = [0xFFu8; 2];
        let _ = spi.transfer(&mut crc);
        ctx.gpio_write(cs, true);
        Ok(buf)
    })?
}

fn sd_spi_write_block_raw(
    ctx: &BoardContext,
    bus: SpiBusSpec,
    cs: u8,
    is_sdhc: bool,
    lba: u32,
    data: &[u8; 512],
) -> Result<(), String> {
    let addr = if is_sdhc { lba } else { lba.saturating_mul(512) };
    with_sd_spi(ctx, bus, 4_000_000, |spi| {
        let r1 = sd_send_cmd(spi, ctx, cs, 24, addr, 0xFF);
        if r1 != 0x00 {
            ctx.gpio_write(cs, true);
            return Err(format!("CMD24 failed r1=0x{:02X}", r1));
        }
        let mut tok = [0xFFu8, 0xFEu8];
        let _ = spi.transfer(&mut tok);
        let mut tx = *data;
        let _ = spi.transfer(&mut tx);
        let mut crc = [0xFFu8, 0xFFu8];
        let _ = spi.transfer(&mut crc);
        let mut resp = [0xFFu8; 1];
        let _ = spi.transfer(&mut resp);
        if (resp[0] & 0x1F) != 0x05 {
            ctx.gpio_write(cs, true);
            return Err(format!("CMD24 rejected resp=0x{:02X}", resp[0]));
        }
        for _ in 0..4096 {
            let mut b = [0xFFu8; 1];
            let _ = spi.transfer(&mut b);
            if b[0] == 0xFF {
                break;
            }
        }
        ctx.gpio_write(cs, true);
        Ok(())
    })?
}

fn sd_read_block_raw(ctx: &BoardContext, lba: u32) -> Result<[u8; 512], String> {
    let sd = ctx
        .board
        .sd
        .ok_or_else(|| String::from("board has no SD card slot"))?;
    match sd {
        SdSpec::Spi { spi, cs, .. } => {
            sd_spi_read_block_raw(ctx, spi, cs, ctx.sd.is_sdhc, lba)
        }
        SdSpec::Sdmmc {
            clk,
            cmd,
            d0,
            d1,
            d2,
            d3,
            ..
        } => {
            let addr = if ctx.sd.is_sdhc {
                lba
            } else {
                lba.saturating_mul(512)
            };
            with_sdmmc_slot(clk, cmd, d0, d1, d2, d3, BusWidth::Bit4, 20_000_000, |slot| {
                let mut mem = InternalMemory::new([0u8; 512]);
                slot.read_blocks_blocking(17, addr, mem.get_mut().unsize(), 512, 1)
                    .map_err(|e| format!("SDMMC CMD17 failed: {:?}", e))?;
                Ok(*mem.get_ref().into_inner())
            })
        }
    }
}

fn sd_write_block_raw(ctx: &BoardContext, lba: u32, data: &[u8; 512]) -> Result<(), String> {
    let sd = ctx
        .board
        .sd
        .ok_or_else(|| String::from("board has no SD card slot"))?;
    match sd {
        SdSpec::Spi { spi, cs, .. } => {
            sd_spi_write_block_raw(ctx, spi, cs, ctx.sd.is_sdhc, lba, data)
        }
        SdSpec::Sdmmc {
            clk,
            cmd,
            d0,
            d1,
            d2,
            d3,
            ..
        } => {
            let addr = if ctx.sd.is_sdhc {
                lba
            } else {
                lba.saturating_mul(512)
            };
            with_sdmmc_slot(clk, cmd, d0, d1, d2, d3, BusWidth::Bit4, 20_000_000, |slot| {
                let mut mem = InternalMemory::new(*data);
                slot.write_blocks_blocking(24, addr, mem.get_mut().unsize(), 512, 1)
                    .map_err(|e| format!("SDMMC CMD24 failed: {:?}", e))?;
                Ok(())
            })
        }
    }
}

fn sd_mount_fat32(ctx: &mut BoardContext) -> Result<(), String> {
    let mbr = sd_read_block_raw(ctx, 0)?;
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Err(String::from("missing MBR/VBR signature 0x55AA"));
    }
    let part_lba = if mbr[0] == 0xEB || mbr[0] == 0xE9 {
        0
    } else {
        u32::from_le_bytes([mbr[454], mbr[455], mbr[456], mbr[457]])
    };
    let vbr = if part_lba == 0 {
        mbr
    } else {
        sd_read_block_raw(ctx, part_lba)?
    };
    let bps = u16::from_le_bytes([vbr[11], vbr[12]]);
    if bps != 512 {
        return Err(format!("unsupported sector size {}", bps));
    }
    let sec_per_clus = vbr[13];
    let rsvd = u16::from_le_bytes([vbr[14], vbr[15]]) as u32;
    let num_fats = vbr[16] as u32;
    let fat_sz32 = u32::from_le_bytes([vbr[36], vbr[37], vbr[38], vbr[39]]);
    let root_clus = u32::from_le_bytes([vbr[44], vbr[45], vbr[46], vbr[47]]);
    if sec_per_clus == 0 || fat_sz32 == 0 {
        return Err(String::from("volume is not FAT32"));
    }
    ctx.sd.fat_lba = part_lba + rsvd;
    ctx.sd.data_lba = ctx.sd.fat_lba + num_fats * fat_sz32;
    ctx.sd.sec_per_clus = sec_per_clus;
    ctx.sd.root_clus = root_clus;
    ctx.sd.sector_count = u32::from_le_bytes([vbr[32], vbr[33], vbr[34], vbr[35]]);
    Ok(())
}

fn clus_to_lba(ctx: &BoardContext, clus: u32) -> u32 {
    ctx.sd.data_lba + (clus.saturating_sub(2)) * ctx.sd.sec_per_clus as u32
}

pub fn sd_init(ctx: &mut BoardContext) -> Result<String, String> {
    let sd = ctx
        .board
        .sd
        .ok_or_else(|| String::from("board has no SD card slot"))?;
    match sd {
        SdSpec::Spi {
            spi: bus,
            cs,
            power,
            power_active_low,
            ..
        } => {
            sd_power_on(ctx, power, power_active_low);
            let (ok, sdhc, r1_cmd0) = with_sd_spi(ctx, bus, 400_000, |spi| {
                ctx.gpio_write(cs, true);
                let mut idle = [0xFFu8; 10];
                let _ = spi.transfer(&mut idle);
                let r0 = sd_send_cmd(spi, ctx, cs, 0, 0, 0x95);
                if r0 != 0x01 {
                    ctx.gpio_write(cs, true);
                    return (false, false, r0);
                }
                let r8 = sd_send_cmd(spi, ctx, cs, 8, 0x0000_01AA, 0x87);
                let mut r7 = [0xFFu8; 4];
                if r8 == 0x01 {
                    let _ = spi.transfer(&mut r7);
                }
                let mut ready = false;
                for _ in 0..100 {
                    let _ = sd_send_cmd(spi, ctx, cs, 55, 0, 0x65);
                    let ac = sd_send_cmd(spi, ctx, cs, 41, 0x4000_0000, 0x77);
                    if ac == 0x00 {
                        ready = true;
                        break;
                    }
                    ctx.delay.delay_millis(2);
                }
                let mut sdhc = false;
                if ready {
                    let r58 = sd_send_cmd(spi, ctx, cs, 58, 0, 0xFD);
                    let mut ocr = [0u8; 4];
                    if r58 == 0x00 {
                        let _ = spi.transfer(&mut ocr);
                        sdhc = (ocr[0] & 0x40) != 0;
                    }
                }
                ctx.gpio_write(cs, true);
                (ready, sdhc, r0)
            })?;
            if !ok {
                return Err(format!("SD SPI init failed (CMD0 r1=0x{:02X})", r1_cmd0));
            }
            ctx.sd.initialized = true;
            ctx.sd.is_sdhc = sdhc;
            ctx.sd.is_sdmmc = false;
            ctx.sd.rca = 0;
            let fat_ok = sd_mount_fat32(ctx).is_ok();
            Ok(format!(
                "{{\"mode\":\"spi\",\"initialized\":true,\"sdhc\":{},\"fat32\":{},\"sectors\":{}}}",
                sdhc, fat_ok, ctx.sd.sector_count
            ))
        }
        SdSpec::Sdmmc {
            slot: slot_num,
            clk,
            cmd,
            d0,
            d1,
            d2,
            d3,
        } => {
            let (sdhc, rca, bus_bits) =
                with_sdmmc_slot(clk, cmd, d0, d1, d2, d3, BusWidth::Bit1, 400_000, |slot| {
                    slot.send_init_sequence()
                        .map_err(|e| format!("SDMMC init seq failed: {:?}", e))?;
                    let fl = CommandFlags::default();
                    let _ = slot
                        .command_blocking(0, 0, ResponseLen::None, false, fl)
                        .map_err(|e| format!("CMD0 failed: {:?}", e))?;
                    let _ = slot.command_blocking(8, 0x0000_01AA, ResponseLen::Short, true, fl);

                    let mut ocr = 0u32;
                    let mut ready = false;
                    for _ in 0..100 {
                        let _ = slot.command_blocking(55, 0, ResponseLen::Short, true, fl);
                        if let Ok(r) = slot.command_blocking(
                            41,
                            0x40FF_8000,
                            ResponseLen::Short,
                            false,
                            fl,
                        ) {
                            ocr = r[0];
                            if (ocr & 0x8000_0000) != 0 {
                                ready = true;
                                break;
                            }
                        }
                        ctx.delay.delay_millis(2);
                    }
                    if !ready {
                        return Err(String::from("SDMMC ACMD41 timeout"));
                    }
                    let sdhc = (ocr & 0x4000_0000) != 0;

                    let _ = slot
                        .command_blocking(2, 0, ResponseLen::Long, false, fl)
                        .map_err(|e| format!("CMD2 failed: {:?}", e))?;
                    let r3 = slot
                        .command_blocking(3, 0, ResponseLen::Short, true, fl)
                        .map_err(|e| format!("CMD3 failed: {:?}", e))?;
                    let rca = r3[0] & 0xFFFF_0000;

                    let _ = slot
                        .command_blocking(
                            7,
                            rca,
                            ResponseLen::Short,
                            true,
                            CommandFlags {
                                busy: true,
                                ..fl
                            },
                        )
                        .map_err(|e| format!("CMD7 failed: {:?}", e))?;

                    // Switch to 4-bit bus width (ACMD6 arg=2)
                    let mut bus_bits = 1u8;
                    if slot
                        .command_blocking(55, rca, ResponseLen::Short, true, fl)
                        .is_ok()
                        && slot
                            .command_blocking(6, 2, ResponseLen::Short, true, fl)
                            .is_ok()
                    {
                        let _ = slot.set_bus_low_level(BusWidth::Bit4, 20_000_000);
                        bus_bits = 4;
                    }
                    let _ = slot.command_blocking(16, 512, ResponseLen::Short, true, fl);
                    Ok((sdhc, rca, bus_bits))
                })?;

            ctx.sd.initialized = true;
            ctx.sd.is_sdhc = sdhc;
            ctx.sd.is_sdmmc = true;
            ctx.sd.rca = rca;
            let fat_res = sd_mount_fat32(ctx);
            let fat_ok = fat_res.is_ok();
            Ok(format!(
                "{{\"mode\":\"sdmmc\",\"slot\":{},\"clk\":{},\"cmd\":{},\"data\":[{},{},{},{}],\"bus_bits\":{},\"rca\":\"0x{:04X}\",\"initialized\":true,\"sdhc\":{},\"fat32\":{},\"sectors\":{}}}",
                slot_num, clk, cmd, d0, d1, d2, d3, bus_bits, rca >> 16, sdhc, fat_ok, ctx.sd.sector_count
            ))
        }
    }
}

pub fn sd_info(ctx: &BoardContext) -> Result<String, String> {
    let sd = ctx
        .board
        .sd
        .ok_or_else(|| String::from("board has no SD card slot"))?;
    match sd {
        SdSpec::Spi { cs, .. } => Ok(format!(
            "{{\"mode\":\"spi\",\"cs\":{},\"initialized\":{},\"sdhc\":{},\"fat_lba\":{},\"data_lba\":{},\"sectors\":{}}}",
            cs, ctx.sd.initialized, ctx.sd.is_sdhc, ctx.sd.fat_lba, ctx.sd.data_lba, ctx.sd.sector_count
        )),
        SdSpec::Sdmmc {
            slot,
            clk,
            cmd,
            d0,
            d1,
            d2,
            d3,
        } => Ok(format!(
            "{{\"mode\":\"sdmmc\",\"slot\":{},\"clk\":{},\"cmd\":{},\"data\":[{},{},{},{}],\"initialized\":{},\"sdhc\":{},\"rca\":\"0x{:04X}\",\"fat_lba\":{},\"data_lba\":{},\"sectors\":{}}}",
            slot, clk, cmd, d0, d1, d2, d3, ctx.sd.initialized, ctx.sd.is_sdhc, ctx.sd.rca >> 16, ctx.sd.fat_lba, ctx.sd.data_lba, ctx.sd.sector_count
        )),
    }
}

pub fn sd_read_block(ctx: &mut BoardContext, lba: u32) -> Result<String, String> {
    if !ctx.sd.initialized {
        let _ = sd_init(ctx)?;
    }
    let data = sd_read_block_raw(ctx, lba)?;
    Ok(format!(
        "{{\"lba\":{},\"hex\":\"{}\"}}",
        lba,
        format_hex(&data[..64])
    ))
}

pub fn sd_write_block(ctx: &mut BoardContext, lba: u32, payload: &[u8]) -> Result<String, String> {
    if !ctx.sd.initialized {
        let _ = sd_init(ctx)?;
    }
    let mut sector = [0u8; 512];
    let n = payload.len().min(512);
    sector[..n].copy_from_slice(&payload[..n]);
    sd_write_block_raw(ctx, lba, &sector)?;
    Ok(format!("{{\"lba\":{},\"written\":{}}}", lba, n))
}

fn format_short_name(entry: &[u8]) -> String {
    let base = core::str::from_utf8(&entry[0..8]).unwrap_or("").trim_end();
    let ext = core::str::from_utf8(&entry[8..11]).unwrap_or("").trim_end();
    if ext.is_empty() {
        String::from(base)
    } else {
        format!("{}.{}", base, ext)
    }
}

fn encode_short_name(name: &str) -> [u8; 11] {
    let mut out = [b' '; 11];
    let (base, ext) = match name.split_once('.') {
        Some((b, e)) => (b, e),
        None => (name, ""),
    };
    for (i, ch) in base.bytes().take(8).enumerate() {
        out[i] = ch.to_ascii_uppercase();
    }
    for (i, ch) in ext.bytes().take(3).enumerate() {
        out[8 + i] = ch.to_ascii_uppercase();
    }
    out
}

pub fn sd_ls(ctx: &mut BoardContext) -> Result<String, String> {
    if !ctx.sd.initialized || ctx.sd.data_lba == 0 {
        let _ = sd_init(ctx)?;
    }
    if ctx.sd.data_lba == 0 {
        return Err(String::from("no FAT32 filesystem mounted"));
    }
    let root_lba = clus_to_lba(ctx, ctx.sd.root_clus);
    let sector = sd_read_block_raw(ctx, root_lba)?;
    let mut files = Vec::new();
    for ent in sector.chunks_exact(32) {
        if ent[0] == 0x00 {
            break;
        }
        if ent[0] == 0xE5 || ent[11] == 0x0F || (ent[11] & 0x08) != 0 {
            continue;
        }
        let name = format_short_name(ent);
        let size = u32::from_le_bytes([ent[28], ent[29], ent[30], ent[31]]);
        let is_dir = (ent[11] & 0x10) != 0;
        files.push(format!(
            "{{\"name\":\"{}\",\"size\":{},\"dir\":{}}}",
            json_escape(&name),
            size,
            is_dir
        ));
    }
    Ok(format!("{{\"files\":[{}]}}", files.join(",")))
}

pub fn sd_read_file(ctx: &mut BoardContext, name: &str) -> Result<String, String> {
    if !ctx.sd.initialized || ctx.sd.data_lba == 0 {
        let _ = sd_init(ctx)?;
    }
    let target = encode_short_name(name);
    let root_lba = clus_to_lba(ctx, ctx.sd.root_clus);
    let sector = sd_read_block_raw(ctx, root_lba)?;
    for ent in sector.chunks_exact(32) {
        if ent[0] == 0x00 {
            break;
        }
        if ent[0] == 0xE5 || ent[11] == 0x0F {
            continue;
        }
        if ent[0..11] == target {
            let hi = u16::from_le_bytes([ent[20], ent[21]]) as u32;
            let lo = u16::from_le_bytes([ent[26], ent[27]]) as u32;
            let clus = (hi << 16) | lo;
            let size = u32::from_le_bytes([ent[28], ent[29], ent[30], ent[31]]) as usize;
            let data = sd_read_block_raw(ctx, clus_to_lba(ctx, clus))?;
            let slice = &data[..size.min(512)];
            let text = core::str::from_utf8(slice).unwrap_or("");
            return Ok(format!(
                "{{\"name\":\"{}\",\"size\":{},\"text\":\"{}\"}}",
                json_escape(name),
                size,
                json_escape(text)
            ));
        }
    }
    Err(String::from("file not found in FAT32 root dir"))
}

pub fn sd_write_file(ctx: &mut BoardContext, name: &str, text: &str) -> Result<String, String> {
    if !ctx.sd.initialized || ctx.sd.data_lba == 0 {
        let _ = sd_init(ctx)?;
    }
    let target = encode_short_name(name);
    let root_lba = clus_to_lba(ctx, ctx.sd.root_clus);
    let mut root = sd_read_block_raw(ctx, root_lba)?;
    let bytes = text.as_bytes();
    let len = bytes.len().min(512);
    let mut found_idx = None;
    let mut free_idx = None;
    for i in 0..16 {
        let ent = &root[i * 32..i * 32 + 32];
        if ent[0] == 0x00 || ent[0] == 0xE5 {
            if free_idx.is_none() {
                free_idx = Some(i);
            }
            if ent[0] == 0x00 {
                break;
            }
        } else if ent[11] != 0x0F && ent[0..11] == target {
            found_idx = Some(i);
            break;
        }
    }
    let (slot, clus) = if let Some(i) = found_idx {
        let ent = &root[i * 32..i * 32 + 32];
        let hi = u16::from_le_bytes([ent[20], ent[21]]) as u32;
        let lo = u16::from_le_bytes([ent[26], ent[27]]) as u32;
        (i, (hi << 16) | lo)
    } else if let Some(i) = free_idx {
        let mut fat = sd_read_block_raw(ctx, ctx.sd.fat_lba)?;
        let mut alloc = None;
        for c in 3..128usize {
            let v = u32::from_le_bytes([
                fat[c * 4],
                fat[c * 4 + 1],
                fat[c * 4 + 2],
                fat[c * 4 + 3],
            ]) & 0x0FFF_FFFF;
            if v == 0 {
                fat[c * 4..c * 4 + 4].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
                alloc = Some(c as u32);
                break;
            }
        }
        let clus = alloc.ok_or_else(|| String::from("no free FAT32 cluster"))?;
        sd_write_block_raw(ctx, ctx.sd.fat_lba, &fat)?;
        (i, clus)
    } else {
        return Err(String::from("FAT32 root dir full"));
    };

    let mut data_sec = [0u8; 512];
    data_sec[..len].copy_from_slice(&bytes[..len]);
    sd_write_block_raw(ctx, clus_to_lba(ctx, clus), &data_sec)?;

    let ent = &mut root[slot * 32..slot * 32 + 32];
    ent.fill(0);
    ent[0..11].copy_from_slice(&target);
    ent[11] = 0x20;
    ent[20..22].copy_from_slice(&((clus >> 16) as u16).to_le_bytes());
    ent[26..28].copy_from_slice(&((clus & 0xFFFF) as u16).to_le_bytes());
    ent[28..32].copy_from_slice(&(len as u32).to_le_bytes());
    sd_write_block_raw(ctx, root_lba, &root)?;

    Ok(format!(
        "{{\"name\":\"{}\",\"cluster\":{},\"bytes\":{}}}",
        json_escape(name),
        clus,
        len
    ))
}
