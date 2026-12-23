use crate::{
    boards::{
        CodecKind, ExpanderKind, FrontlightSpec, ImuKind, LedSpec, PmicKind, RtcKind, TouchKind,
    },
    codec::{format_hex, json_escape},
    hw::BoardContext,
};
use alloc::{format, string::String, vec, vec::Vec};
use core::fmt::Write;
use esp_hal::{
    analog::adc::{Adc, AdcConfig, Attenuation},
    gpio::{AnyPin, DriveMode, Level, Pull},
    ledc::{
        LSGlobalClkSource, Ledc, LowSpeed,
        channel::{self, ChannelIFace},
        timer::{self, TimerIFace},
    },
    peripherals::{ADC1, GPIO3, GPIO10, LEDC, RMT, RMT_CH0, RMT_CH1, RMT_CH4, SPI2, UART1},
    rmt::{CarrierConfig, PulseCode, Rmt, RmtConfig, RxConfig, TxConfig},
    spi::{
        Mode as SpiMode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
    uart::{Config as UartConfig, Uart},
};

fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

fn from_bcd(v: u8) -> u8 {
    ((v >> 4) * 10) + (v & 0x0F)
}

pub fn pmic_read(ctx: &BoardContext) -> Result<String, String> {
    let pmic = ctx
        .board
        .pmic
        .ok_or_else(|| String::from("board has no PMIC/fuel gauge"))?;
    let mut s = String::new();
    match pmic.kind {
        PmicKind::M5Pm1 => {
            let mut id = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x00, &mut id)?;
            let mut st = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x04, &mut st)?;
            let mut vref = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x20, &mut vref)?;
            let mut vbat = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x22, &mut vbat)?;
            let mut vin = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x24, &mut vin)?;
            let mut gpio = [0u8; 3];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x10, &mut gpio)?;
            let _ = write!(
                s,
                "{{\"type\":\"m5pm1\",\"addr\":\"0x{:02X}\",\"id\":\"0x{:04X}\",\"pwr_src\":{},\"wake_src\":{},\"vref_mv\":{},\"vbat_mv\":{},\"vin_mv\":{},\"gpio_mode\":\"0x{:02X}\",\"gpio_out\":\"0x{:02X}\",\"gpio_in\":\"0x{:02X}\"",
                pmic.addr,
                u16::from_le_bytes(id),
                st[0],
                st[1],
                u16::from_le_bytes(vref),
                u16::from_le_bytes(vbat),
                u16::from_le_bytes(vin),
                gpio[0],
                gpio[1],
                gpio[2]
            );
            if let Some(chg) = ctx.board.charger {
                let mut r01 = [0u8; 1];
                let mut rc7 = [0u8; 1];
                if ctx.i2c_read_reg(chg.i2c_bus, chg.addr, 0x01, &mut r01).is_ok()
                    && ctx.i2c_read_reg(chg.i2c_bus, chg.addr, 0xC7, &mut rc7).is_ok()
                {
                    let _ = write!(
                        s,
                        ",\"charger\":{{\"type\":\"ip2315\",\"addr\":\"0x{:02X}\",\"en\":{},\"charging\":{}}}",
                        chg.addr,
                        (r01[0] & 1) != 0,
                        (rc7[0] & 0x80) != 0
                    );
                }
            }
            s.push('}');
        }
        PmicKind::Axp2101 => {
            let mut id = [0u8; 1];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x03, &mut id)?;
            let mut st = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x00, &mut st)?;
            let mut vb = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x34, &mut vb)?;
            let mut vbus = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x38, &mut vbus)?;
            let mut pct = [0u8; 1];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0xA4, &mut pct)?;
            let vbat_mv = (((vb[0] & 0x3F) as u16) << 8) | vb[1] as u16;
            let vbus_mv = (((vbus[0] & 0x3F) as u16) << 8) | vbus[1] as u16;
            let _ = write!(
                s,
                "{{\"type\":\"axp2101\",\"addr\":\"0x{:02X}\",\"chip_id\":\"0x{:02X}\",\"vbus_good\":{},\"charging\":{},\"vbat_mv\":{},\"vbus_mv\":{},\"percent\":{}",
                pmic.addr,
                id[0],
                (st[0] & 0x20) != 0,
                (st[1] & 0x20) != 0,
                vbat_mv,
                vbus_mv,
                pct[0]
            );
            if let Some(mon) = ctx.board.power_mon {
                let mut mfr = [0u8; 2];
                let mut die = [0u8; 2];
                let mut bus = [0u8; 2];
                let mut cur = [0u8; 2];
                if ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0xFE, &mut mfr).is_ok()
                    && ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0xFF, &mut die).is_ok()
                {
                    let _ = ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0x02, &mut bus);
                    let _ = ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0x04, &mut cur);
                    let bus_mv = (u16::from_be_bytes(bus) as u32 * 5) / 4; // 1.25 mV/LSB
                    let cur_ma = i16::from_be_bytes(cur);
                    let _ = write!(
                        s,
                        ",\"power_mon\":{{\"type\":\"ina226\",\"addr\":\"0x{:02X}\",\"mfr\":\"0x{:04X}\",\"die\":\"0x{:04X}\",\"bus_mv\":{},\"current_ma\":{}}}",
                        mon.addr,
                        u16::from_be_bytes(mfr),
                        u16::from_be_bytes(die),
                        bus_mv,
                        cur_ma
                    );
                }
            }
            s.push('}');
        }
        PmicKind::Cw2015 => {
            let mut ver = [0u8; 1];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x00, &mut ver)?;
            let mut vc = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x02, &mut vc)?;
            let mut soc = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x04, &mut soc)?;
            let raw_vcell = u16::from_be_bytes(vc) as u32;
            let mv = (raw_vcell * 305) / 1000;
            let _ = write!(
                s,
                "{{\"type\":\"cw2015\",\"addr\":\"0x{:02X}\",\"version\":\"0x{:02X}\",\"vbat_mv\":{},\"percent\":{}}}",
                pmic.addr, ver[0], mv, soc[0]
            );
        }
        PmicKind::Bq27220 => {
            let mut temp = [0u8; 2];
            let mut volt = [0u8; 2];
            let mut status = [0u8; 2];
            let mut soc = [0u8; 2];
            let mut cur = [0u8; 2];
            let mut dcap = [0u8; 2];
            let mut opst = [0u8; 2];
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x06, &mut temp)?;
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x08, &mut volt)?;
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x0A, &mut status)?;
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x0C, &mut cur)?;
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x2C, &mut soc)?;
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x3A, &mut opst)?;
            ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x3C, &mut dcap)?;
            let temp_dk = u16::from_le_bytes(temp) as i32;
            let temp_c_x10 = temp_dk - 2731;
            let _ = write!(
                s,
                "{{\"type\":\"bq27220\",\"addr\":\"0x{:02X}\",\"vbat_mv\":{},\"percent\":{},\"current_ma\":{},\"temp_c_x10\":{},\"status\":\"0x{:04X}\",\"op_status\":\"0x{:04X}\",\"design_cap_mah\":{}}}",
                pmic.addr,
                u16::from_le_bytes(volt),
                u16::from_le_bytes(soc),
                i16::from_le_bytes(cur),
                temp_c_x10,
                u16::from_le_bytes(status),
                u16::from_le_bytes(opst),
                u16::from_le_bytes(dcap)
            );
        }
    }
    Ok(s)
}

pub fn pmic_gpio(ctx: &BoardContext, pin: u8, high: bool) -> Result<String, String> {
    let pmic = ctx
        .board
        .pmic
        .ok_or_else(|| String::from("board has no PMIC"))?;
    if pmic.kind != PmicKind::M5Pm1 {
        return Err(String::from("PMIC GPIO only supported on M5PM1"));
    }
    ctx.expander_set_gpio(ExpanderKind::M5Pm1, pmic.i2c_bus, pmic.addr, pin, high)?;
    Ok(format!("{{\"pin\":{},\"high\":{}}}", pin, high))
}

pub fn pmic_wdt(ctx: &BoardContext, sec: u8) -> Result<String, String> {
    let pmic = ctx
        .board
        .pmic
        .ok_or_else(|| String::from("board has no PMIC"))?;
    if pmic.kind != PmicKind::M5Pm1 {
        return Err(String::from("WDT only supported on M5PM1"));
    }
    ctx.i2c_write_reg(pmic.i2c_bus, pmic.addr, 0x0A, &[sec])?;
    let mut rb = [0u8; 1];
    ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x0A, &mut rb)?;
    Ok(format!("{{\"wdt_cnt_s\":{}}}", rb[0]))
}

pub fn pmic_wdt_feed(ctx: &BoardContext) -> Result<String, String> {
    let pmic = ctx
        .board
        .pmic
        .ok_or_else(|| String::from("board has no PMIC"))?;
    if pmic.kind != PmicKind::M5Pm1 {
        return Err(String::from("WDT only supported on M5PM1"));
    }
    ctx.i2c_write_reg(pmic.i2c_bus, pmic.addr, 0x0B, &[0xA5])?;
    let mut rb = [0u8; 1];
    ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x0A, &mut rb)?;
    Ok(format!("{{\"fed\":true,\"wdt_cnt_s\":{}}}", rb[0]))
}

pub fn pmic_charger(ctx: &BoardContext) -> Result<String, String> {
    let mut fields: Vec<String> = Vec::new();
    if let Some(pmic) = ctx.board.pmic {
        match pmic.kind {
            PmicKind::M5Pm1 => {
                let mut pwr = [0u8; 1];
                let mut wdt = [0u8; 1];
                ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x04, &mut pwr)?;
                ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x0A, &mut wdt)?;
                let vbus = (pwr[0] & 0x02) != 0;
                fields.push(format!(
                    "\"m5pm1\":{{\"vbus_present\":{},\"charging\":{},\"wdt_cnt_s\":{}}}",
                    vbus, vbus, wdt[0]
                ));
            }
            PmicKind::Axp2101 => {
                let mut st = [0u8; 2];
                let mut dcdc = [0u8; 1];
                let mut aldo = [0u8; 1];
                ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x00, &mut st)?;
                ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x80, &mut dcdc)?;
                ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, 0x90, &mut aldo)?;
                fields.push(format!(
                    "\"axp2101\":{{\"vbus_present\":{},\"charging\":{},\"dcdc_en\":\"0x{:02X}\",\"aldo_en\":\"0x{:02X}\"}}",
                    (st[0] & 0x20) != 0,
                    (st[1] & 0x20) != 0,
                    dcdc[0],
                    aldo[0]
                ));
            }
            _ => {}
        }
    }
    if let Some(chg) = ctx.board.charger {
        let mut r01 = [0u8; 1];
        let mut rc7 = [0u8; 1];
        ctx.i2c_read_reg(chg.i2c_bus, chg.addr, 0x01, &mut r01)?;
        ctx.i2c_read_reg(chg.i2c_bus, chg.addr, 0xC7, &mut rc7)?;
        fields.push(format!(
            "\"ip2315\":{{\"addr\":\"0x{:02X}\",\"charge_enabled\":{},\"charging\":{}}}",
            chg.addr,
            (r01[0] & 0x01) != 0,
            (rc7[0] & 0x80) != 0
        ));
    }
    if let Some(mon) = ctx.board.power_mon {
        let mut mfr = [0u8; 2];
        let mut die = [0u8; 2];
        let mut bus = [0u8; 2];
        let mut cur = [0u8; 2];
        ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0xFE, &mut mfr)?;
        ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0xFF, &mut die)?;
        ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0x02, &mut bus)?;
        ctx.i2c_read_reg(mon.i2c_bus, mon.addr, 0x04, &mut cur)?;
        let bus_mv = (u16::from_be_bytes(bus) as u32 * 5) / 4;
        let cur_ma = i16::from_be_bytes(cur);
        let power_mw = (bus_mv * cur_ma.unsigned_abs() as u32) / 1000;
        fields.push(format!(
            "\"ina226\":{{\"addr\":\"0x{:02X}\",\"mfr_id\":\"0x{:04X}\",\"die_id\":\"0x{:04X}\",\"bus_mv\":{},\"current_ma\":{},\"power_mw\":{}}}",
            mon.addr,
            u16::from_be_bytes(mfr),
            u16::from_be_bytes(die),
            bus_mv,
            cur_ma,
            power_mw
        ));
    }
    if fields.is_empty() {
        return Err(String::from("board has no charger/PMIC/power monitor"));
    }
    Ok(format!("{{{}}}", fields.join(",")))
}

pub fn pmic_rail(ctx: &BoardContext, reg: u8, val: u8) -> Result<String, String> {
    let pmic = ctx
        .board
        .pmic
        .ok_or_else(|| String::from("board has no PMIC"))?;
    if !matches!(pmic.kind, PmicKind::Axp2101 | PmicKind::M5Pm1) {
        return Err(String::from("pmic rail only supported on AXP2101/M5PM1"));
    }
    ctx.i2c_write_reg(pmic.i2c_bus, pmic.addr, reg, &[val])?;
    let mut rb = [0u8; 1];
    ctx.i2c_read_reg(pmic.i2c_bus, pmic.addr, reg, &mut rb)?;
    Ok(format!(
        "{{\"reg\":\"0x{:02X}\",\"written\":\"0x{:02X}\",\"readback\":\"0x{:02X}\"}}",
        reg, val, rb[0]
    ))
}

pub fn pmic_bqdm(ctx: &BoardContext) -> Result<String, String> {
    let pmic = ctx
        .board
        .pmic
        .ok_or_else(|| String::from("board has no fuel gauge"))?;
    if pmic.kind != PmicKind::Bq27220 {
        return Err(String::from("pmic bqdm only supported on BQ27220"));
    }
    let bus = pmic.i2c_bus;
    let addr = pmic.addr;
    let read_u16 = |reg: u8| -> Result<u16, String> {
        let mut b = [0u8; 2];
        ctx.i2c_read_reg(bus, addr, reg, &mut b)?;
        Ok(u16::from_le_bytes(b))
    };
    let send_ctrl = |subcmd: u16| -> Result<(), String> {
        ctx.i2c_write_reg(bus, addr, 0x00, &subcmd.to_le_bytes())
    };
    let mac_select = |dm_addr: u16| -> Result<(), String> {
        ctx.i2c_write_reg(bus, addr, 0x3E, &dm_addr.to_le_bytes())
    };
    let mac_write = |dm_addr: u16, data: &[u8]| -> Result<(), String> {
        let mut pkt = Vec::with_capacity(2 + data.len());
        pkt.extend_from_slice(&dm_addr.to_le_bytes());
        pkt.extend_from_slice(data);
        ctx.i2c_write_reg(bus, addr, 0x3E, &pkt)
    };

    // 1. Check initial SEC state & Unseal (0x0414 -> 0x3672)
    let op_before = read_u16(0x3A)?;
    send_ctrl(0x0414)?;
    send_ctrl(0x3672)?;
    let op_unsealed = read_u16(0x3A)?;
    let sec_unsealed = (op_unsealed >> 1) & 0x03;

    // 2. Enter CFG_UPDATE (0x0090)
    send_ctrl(0x0090)?;
    let op_cfg = read_u16(0x3A)?;
    let cfg_update_entered = (op_cfg & (1 << 10)) != 0;

    // 3. Write & read back 1-byte Data Memory (0x92B2 = 99)
    mac_write(0x92B2, &[99])?;
    mac_select(0x92B2)?;
    let mut b1 = [0u8; 1];
    ctx.i2c_read_reg(bus, addr, 0x40, &mut b1)?;

    // 4. Write & read back 2-byte Data Memory (0x929F DesignCapacity = 750 BE)
    let target_cap: u16 = 750;
    mac_write(0x929F, &target_cap.to_be_bytes())?;
    mac_select(0x929F)?;
    let mut b2 = [0u8; 2];
    ctx.i2c_read_reg(bus, addr, 0x40, &mut b2)?;
    let dm_cap_readback = u16::from_be_bytes(b2);
    let std_design_cap = read_u16(0x3C)?;

    // 5. Exit CFG_UPDATE (0x0092) & Re-Seal (0x0030)
    send_ctrl(0x0092)?;
    let op_exit = read_u16(0x3A)?;
    send_ctrl(0x0030)?;
    let op_sealed = read_u16(0x3A)?;
    let sec_final = (op_sealed >> 1) & 0x03;

    Ok(format!(
        "{{\"op_before\":\"0x{:04X}\",\"sec_unsealed\":{},\"unsealed\":{},\"cfg_update_entered\":{},\"dm_1b_addr\":\"0x92B2\",\"dm_1b_val\":{},\"dm_2b_addr\":\"0x929F\",\"dm_2b_val\":{},\"std_design_cap_mah\":{},\"cfg_update_exited\":{},\"sec_final\":{},\"resealed\":{}}}",
        op_before,
        sec_unsealed,
        sec_unsealed == 2,
        cfg_update_entered,
        b1[0],
        dm_cap_readback,
        std_design_cap,
        (op_exit & (1 << 10)) == 0,
        sec_final,
        sec_final == 3
    ))
}

pub fn ioe_info(ctx: &BoardContext) -> Result<String, String> {
    let mut parts = Vec::new();
    for spec in [ctx.board.ioe1, ctx.board.ioe2].into_iter().flatten() {
        match spec.kind {
            ExpanderKind::M5Ioe1 => {
                let mut uid = [0u8; 2];
                let mut ver = [0u8; 1];
                let mut gpio_out = [0u8; 2];
                ctx.i2c_read_reg(spec.i2c_bus, spec.addr, 0x00, &mut uid)?;
                ctx.i2c_read_reg(spec.i2c_bus, spec.addr, 0x02, &mut ver)?;
                ctx.i2c_read_reg(spec.i2c_bus, spec.addr, 0x05, &mut gpio_out)?;
                parts.push(format!(
                    "{{\"type\":\"m5ioe1\",\"addr\":\"0x{:02X}\",\"uid\":\"0x{:04X}\",\"fw\":{},\"gpio_out\":\"0x{:04X}\",\"neopixels\":{}}}",
                    spec.addr,
                    u16::from_le_bytes(uid),
                    ver[0],
                    u16::from_le_bytes(gpio_out),
                    spec.neopixels
                ));
            }
            ExpanderKind::Aw9523 => {
                let mut id = [0u8; 1];
                let mut out = [0u8; 2];
                ctx.i2c_read_reg(spec.i2c_bus, spec.addr, 0x10, &mut id)?;
                ctx.i2c_read_reg(spec.i2c_bus, spec.addr, 0x02, &mut out)?;
                parts.push(format!(
                    "{{\"type\":\"aw9523\",\"addr\":\"0x{:02X}\",\"chip_id\":\"0x{:02X}\",\"port0_out\":\"0x{:02X}\",\"port1_out\":\"0x{:02X}\"}}",
                    spec.addr, id[0], out[0], out[1]
                ));
            }
            ExpanderKind::M5Pm1 => {}
        }
    }
    if parts.is_empty() {
        return Err(String::from("board has no IO expander"));
    }
    Ok(format!("{{\"expanders\":[{}]}}", parts.join(",")))
}

pub fn ioe_gpio(ctx: &BoardContext, pin: u8, high: bool) -> Result<String, String> {
    let spec = ctx
        .board
        .ioe1
        .or(ctx.board.ioe2)
        .ok_or_else(|| String::from("board has no IO expander"))?;
    ctx.expander_set_gpio(spec.kind, spec.i2c_bus, spec.addr, pin, high)?;
    Ok(format!(
        "{{\"addr\":\"0x{:02X}\",\"pin\":{},\"high\":{}}}",
        spec.addr, pin, high
    ))
}

pub fn ioe_pwm(ctx: &BoardContext, ch: u8, pct: u8) -> Result<String, String> {
    let spec = ctx
        .board
        .ioe1
        .filter(|s| s.kind == ExpanderKind::M5Ioe1)
        .or_else(|| ctx.board.ioe2.filter(|s| s.kind == ExpanderKind::M5Ioe1))
        .ok_or_else(|| String::from("board has no M5IOE1 PWM expander"))?;
    if ch > 3 {
        return Err(String::from("pwm channel must be 0..3"));
    }
    let pct = pct.min(100);
    let raw = ((pct as u32) * 4095 / 100) as u16;
    let lo = (raw & 0xFF) as u8;
    let hi = ((raw >> 8) as u8 & 0x0F) | if pct > 0 { 0x80 } else { 0x00 };
    let reg = 0x1B + ch * 2;
    ctx.i2c_write_reg(spec.i2c_bus, spec.addr, reg, &[lo, hi])?;
    Ok(format!(
        "{{\"addr\":\"0x{:02X}\",\"ch\":{},\"pct\":{},\"raw\":{}}}",
        spec.addr, ch, pct, raw
    ))
}

pub fn rtc_read(ctx: &BoardContext) -> Result<String, String> {
    let rtc = ctx
        .board
        .rtc
        .ok_or_else(|| String::from("board has no RTC"))?;
    match rtc.kind {
        RtcKind::Rx8130 => {
            let mut b = [0u8; 7];
            ctx.i2c_read_reg(rtc.i2c_bus, rtc.addr, 0x10, &mut b)?;
            let sec = from_bcd(b[0] & 0x7F);
            let min = from_bcd(b[1] & 0x7F);
            let hour = from_bcd(b[2] & 0x3F);
            let day = from_bcd(b[4] & 0x3F);
            let mon = from_bcd(b[5] & 0x1F);
            let year = 2000u16 + from_bcd(b[6]) as u16;
            Ok(format!(
                "{{\"type\":\"rx8130\",\"addr\":\"0x{:02X}\",\"datetime\":\"{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z\"}}",
                rtc.addr, year, mon, day, hour, min, sec
            ))
        }
        RtcKind::Bm8563 => {
            let mut b = [0u8; 7];
            ctx.i2c_read_reg(rtc.i2c_bus, rtc.addr, 0x02, &mut b)?;
            let sec = from_bcd(b[0] & 0x7F);
            let min = from_bcd(b[1] & 0x7F);
            let hour = from_bcd(b[2] & 0x3F);
            let day = from_bcd(b[3] & 0x3F);
            let mon = from_bcd(b[5] & 0x1F);
            let year = 2000u16 + from_bcd(b[6]) as u16;
            Ok(format!(
                "{{\"type\":\"bm8563\",\"addr\":\"0x{:02X}\",\"datetime\":\"{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z\"}}",
                rtc.addr, year, mon, day, hour, min, sec
            ))
        }
    }
}

pub fn rtc_set(
    ctx: &BoardContext,
    year: u16,
    mon: u8,
    day: u8,
    hour: u8,
    min: u8,
    sec: u8,
) -> Result<String, String> {
    let rtc = ctx
        .board
        .rtc
        .ok_or_else(|| String::from("board has no RTC"))?;
    let yy = (year % 100) as u8;
    match rtc.kind {
        RtcKind::Rx8130 => {
            let buf = [
                to_bcd(sec.min(59)),
                to_bcd(min.min(59)),
                to_bcd(hour.min(23)),
                0x01,
                to_bcd(day.clamp(1, 31)),
                to_bcd(mon.clamp(1, 12)),
                to_bcd(yy),
            ];
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x10, &buf)?;
        }
        RtcKind::Bm8563 => {
            let buf = [
                to_bcd(sec.min(59)),
                to_bcd(min.min(59)),
                to_bcd(hour.min(23)),
                to_bcd(day.clamp(1, 31)),
                0x00,
                to_bcd(mon.clamp(1, 12)),
                to_bcd(yy),
            ];
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x02, &buf)?;
        }
    }
    Ok(format!(
        "{{\"set\":\"{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z\"}}",
        year, mon, day, hour, min, sec
    ))
}

pub fn rtc_ram(ctx: &BoardContext, write_data: Option<&[u8]>) -> Result<String, String> {
    let rtc = ctx
        .board
        .rtc
        .ok_or_else(|| String::from("board has no RTC"))?;
    match rtc.kind {
        RtcKind::Rx8130 => {
            if let Some(data) = write_data {
                let n = data.len().min(4);
                ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x20, &data[..n])?;
                Ok(format!("{{\"written\":\"{}\"}}", format_hex(&data[..n])))
            } else {
                let mut ram = [0u8; 4];
                ctx.i2c_read_reg(rtc.i2c_bus, rtc.addr, 0x20, &mut ram)?;
                Ok(format!("{{\"ram\":\"{}\"}}", format_hex(&ram)))
            }
        }
        RtcKind::Bm8563 => Err(String::from("BM8563 has no user RAM registers")),
    }
}

pub fn rtc_alarm_set(ctx: &BoardContext, hour: u8, min: u8) -> Result<String, String> {
    let rtc = ctx
        .board
        .rtc
        .ok_or_else(|| String::from("board has no RTC"))?;
    let h = hour.min(23);
    let m = min.min(59);
    match rtc.kind {
        RtcKind::Rx8130 => {
            // AE bit 7 = 0 enables matching; FLAG=0x1D (AF=bit3), CTRL0=0x1E (AIE=bit3)
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x17, &[to_bcd(m), to_bcd(h), 0x80])?;
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x1D, &[0x00])?;
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x1E, &[0x08])?;
        }
        RtcKind::Bm8563 => {
            // AE bit 7 = 0 enables matching; CTRL2=0x01 (AIE=bit1, AF=bit3)
            ctx.i2c_write_reg(
                rtc.i2c_bus,
                rtc.addr,
                0x09,
                &[to_bcd(m), to_bcd(h), 0x80, 0x80],
            )?;
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x01, &[0x02])?;
        }
    }
    Ok(format!(
        "{{\"hour\":{},\"minute\":{},\"enabled\":true}}",
        h, m
    ))
}

pub fn rtc_alarm_status(ctx: &BoardContext) -> Result<String, String> {
    let rtc = ctx
        .board
        .rtc
        .ok_or_else(|| String::from("board has no RTC"))?;
    let af = match rtc.kind {
        RtcKind::Rx8130 => {
            let mut r = [0u8; 1];
            ctx.i2c_read_reg(rtc.i2c_bus, rtc.addr, 0x1D, &mut r)?;
            (r[0] & 0x08) != 0
        }
        RtcKind::Bm8563 => {
            let mut r = [0u8; 1];
            ctx.i2c_read_reg(rtc.i2c_bus, rtc.addr, 0x01, &mut r)?;
            (r[0] & 0x08) != 0
        }
    };
    let (int_pin_json, int_level_json, int_active_json) = if let Some(p) = rtc.int {
        let lvl = u8::from(ctx.gpio_read_raw(p));
        let active = lvl == 0; // active-low INT on both RX8130 and BM8563
        (
            format!("{}", p),
            format!("{}", lvl),
            format!("{}", active),
        )
    } else {
        (
            String::from("null"),
            String::from("null"),
            String::from("null"),
        )
    };
    Ok(format!(
        "{{\"alarm_flag\":{},\"int_pin\":{},\"int_level\":{},\"int_active\":{}}}",
        af, int_pin_json, int_level_json, int_active_json
    ))
}

pub fn rtc_alarm_clear(ctx: &BoardContext) -> Result<String, String> {
    let rtc = ctx
        .board
        .rtc
        .ok_or_else(|| String::from("board has no RTC"))?;
    match rtc.kind {
        RtcKind::Rx8130 => {
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x1E, &[0x00])?;
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x1D, &[0x00])?;
        }
        RtcKind::Bm8563 => {
            ctx.i2c_write_reg(rtc.i2c_bus, rtc.addr, 0x01, &[0x00])?;
        }
    }
    rtc_alarm_status(ctx)
}

pub fn imu_read(ctx: &BoardContext) -> Result<String, String> {
    let imu = ctx
        .board
        .imu
        .ok_or_else(|| String::from("board has no IMU"))?;
    match imu.kind {
        ImuKind::Bmi270 => {
            let mut id = [0u8; 1];
            ctx.i2c_read_reg(imu.i2c_bus, imu.addr, 0x00, &mut id)?;
            let mut data = [0u8; 12];
            ctx.i2c_read_reg(imu.i2c_bus, imu.addr, 0x0C, &mut data)?;
            let ax = i16::from_le_bytes([data[0], data[1]]);
            let ay = i16::from_le_bytes([data[2], data[3]]);
            let az = i16::from_le_bytes([data[4], data[5]]);
            let gx = i16::from_le_bytes([data[6], data[7]]);
            let gy = i16::from_le_bytes([data[8], data[9]]);
            let gz = i16::from_le_bytes([data[10], data[11]]);
            Ok(format!(
                "{{\"type\":\"bmi270\",\"addr\":\"0x{:02X}\",\"chip_id\":\"0x{:02X}\",\"acc_raw\":[{},{},{}],\"gyr_raw\":[{},{},{}]}}",
                imu.addr, id[0], ax, ay, az, gx, gy, gz
            ))
        }
        ImuKind::Lsm6ds3 => {
            let mut id = [0u8; 1];
            ctx.i2c_read_reg(imu.i2c_bus, imu.addr, 0x0F, &mut id)?;
            // Enable auto-increment + accel/gyro ODR if needed
            let _ = ctx.i2c_write_reg(imu.i2c_bus, imu.addr, 0x12, &[0x04]);
            let mut g = [0u8; 6];
            let mut a = [0u8; 6];
            ctx.i2c_read_reg(imu.i2c_bus, imu.addr, 0x22, &mut g)?;
            ctx.i2c_read_reg(imu.i2c_bus, imu.addr, 0x28, &mut a)?;
            let ax = i16::from_le_bytes([a[0], a[1]]);
            let ay = i16::from_le_bytes([a[2], a[3]]);
            let az = i16::from_le_bytes([a[4], a[5]]);
            let gx = i16::from_le_bytes([g[0], g[1]]);
            let gy = i16::from_le_bytes([g[2], g[3]]);
            let gz = i16::from_le_bytes([g[4], g[5]]);
            Ok(format!(
                "{{\"type\":\"lsm6ds3\",\"addr\":\"0x{:02X}\",\"who_am_i\":\"0x{:02X}\",\"acc_raw\":[{},{},{}],\"gyr_raw\":[{},{},{}]}}",
                imu.addr, id[0], ax, ay, az, gx, gy, gz
            ))
        }
    }
}

pub fn mag_read(ctx: &BoardContext) -> Result<String, String> {
    let mag = ctx
        .board
        .mag
        .ok_or_else(|| String::from("board has no magnetometer"))?;
    let _ = ctx.i2c_write_reg(mag.i2c_bus, mag.addr, 0x4B, &[0x01]);
    let mut id = [0u8; 1];
    ctx.i2c_read_reg(mag.i2c_bus, mag.addr, 0x40, &mut id)?;
    let mut data = [0u8; 8];
    ctx.i2c_read_reg(mag.i2c_bus, mag.addr, 0x42, &mut data)?;
    let x = i16::from_le_bytes([data[0], data[1]]) >> 3;
    let y = i16::from_le_bytes([data[2], data[3]]) >> 3;
    let z = i16::from_le_bytes([data[4], data[5]]) >> 1;
    let rhall = u16::from_le_bytes([data[6], data[7]]) >> 2;
    Ok(format!(
        "{{\"type\":\"bmm150\",\"addr\":\"0x{:02X}\",\"chip_id\":\"0x{:02X}\",\"xyz\":[{},{},{}],\"rhall\":{}}}",
        mag.addr, id[0], x, y, z, rhall
    ))
}

pub fn env_read(ctx: &BoardContext) -> Result<String, String> {
    let env = ctx
        .board
        .env
        .ok_or_else(|| String::from("board has no SHT40 env sensor"))?;
    ctx.i2c_write(env.i2c_bus, env.addr, &[0xFD])?;
    ctx.delay.delay_millis(12); // Real SHT40 high-precision meas takes 8.3 ms
    let mut raw = [0u8; 6];
    ctx.i2c_read(env.i2c_bus, env.addr, &mut raw)?;
    let t_ticks = u16::from_be_bytes([raw[0], raw[1]]) as i32;
    let rh_ticks = u16::from_be_bytes([raw[3], raw[4]]) as i32;
    let temp_c_x100 = -4500 + (17500 * t_ticks) / 65535;
    let rh_x100 = (-600 + (12500 * rh_ticks) / 65535).clamp(0, 10000);
    Ok(format!(
        "{{\"type\":\"sht40\",\"addr\":\"0x{:02X}\",\"temp_c_x100\":{},\"humidity_pct_x100\":{}}}",
        env.addr, temp_c_x100, rh_x100
    ))
}

pub fn light_read(ctx: &BoardContext) -> Result<String, String> {
    let lt = ctx
        .board
        .light
        .ok_or_else(|| String::from("board has no LTR-553 light sensor"))?;
    let mut id = [0u8; 2];
    ctx.i2c_read_reg(lt.i2c_bus, lt.addr, 0x86, &mut id)?;
    let mut als = [0u8; 7];
    ctx.i2c_read_reg(lt.i2c_bus, lt.addr, 0x88, &mut als)?;
    let ch1 = u16::from_le_bytes([als[0], als[1]]);
    let ch0 = u16::from_le_bytes([als[2], als[3]]);
    let ps = u16::from_le_bytes([als[5], als[6]]) & 0x07FF;
    Ok(format!(
        "{{\"type\":\"ltr553\",\"addr\":\"0x{:02X}\",\"part_id\":\"0x{:02X}\",\"manuf\":\"0x{:02X}\",\"ch0\":{},\"ch1\":{},\"prox\":{}}}",
        lt.addr, id[0], id[1], ch0, ch1, ps
    ))
}

pub fn adc_read(ctx: &BoardContext) -> Result<String, String> {
    let spec = ctx
        .board
        .battery_adc
        .ok_or_else(|| String::from("board has no battery-adc"))?;
    let raw_mv: u16 = unsafe {
        let mut cfg = AdcConfig::new();
        match spec.adc_pin {
            3 => {
                let mut pin = cfg.enable_pin(GPIO3::steal(), Attenuation::_11dB);
                let mut adc = Adc::new(ADC1::steal(), cfg).map_err(|_| String::from("adc init failed"))?;
                let raw = nb::block!(adc.read_oneshot(&mut pin)).unwrap_or(0);
                ((raw as u32) * 3300 / 4095) as u16
            }
            10 => {
                let mut pin = cfg.enable_pin(GPIO10::steal(), Attenuation::_11dB);
                let mut adc = Adc::new(ADC1::steal(), cfg).map_err(|_| String::from("adc init failed"))?;
                let raw = nb::block!(adc.read_oneshot(&mut pin)).unwrap_or(0);
                ((raw as u32) * 3300 / 4095) as u16
            }
            _ => return Err(String::from("unsupported adc pin")),
        }
    };
    let batt_mv = ((raw_mv as u32) * spec.divider_x1000) / 1000;
    let level_high = ctx.gpio_read(spec.chg_stat_pin, Pull::Up);
    let charging = if spec.chg_stat_active_high {
        level_high
    } else {
        !level_high
    };
    Ok(format!(
        "{{\"adc_pin\":{},\"pin_mv\":{},\"battery_mv\":{},\"chg_stat_pin\":{},\"charging\":{}}}",
        spec.adc_pin, raw_mv, batt_mv, spec.chg_stat_pin, charging
    ))
}

pub fn buttons_read(ctx: &BoardContext) -> String {
    let mut parts = Vec::new();
    for b in ctx.board.buttons {
        let pull = if b.active_high { Pull::Down } else { Pull::Up };
        let high = ctx.gpio_read(b.pin, pull);
        let pressed = if b.active_high { high } else { !high };
        parts.push(format!(
            "{{\"name\":\"{}\",\"pin\":{},\"high\":{},\"pressed\":{}}}",
            b.name, b.pin, high, pressed
        ));
    }
    format!("{{\"buttons\":[{}]}}", parts.join(","))
}

pub fn touch_init(ctx: &BoardContext) -> Result<String, String> {
    let t = ctx
        .board
        .touch
        .ok_or_else(|| String::from("board has no touch controller"))?;
    if let Some(en) = t.en {
        ctx.gpio_write(en, true);
        ctx.delay.delay_millis(5);
    }
    if let Some(rst) = t.rst {
        let _ = ctx.set_pin_ref_raw(rst, false);
        ctx.delay.delay_millis(5);
        let _ = ctx.set_pin_ref_raw(rst, true);
        ctx.delay.delay_millis(10);
    }
    match t.kind {
        TouchKind::Gslx680 => {
            // Silead firmware start handshake: 0xF0 page 0, 0xE0 = 0x00, wait >20ms, verify 0xB0 == 0x5A5A5A5A
            ctx.i2c_write_reg(t.i2c_bus, t.addr, 0xF0, &[0x00])?;
            ctx.i2c_write_reg(t.i2c_bus, t.addr, 0xE0, &[0x00])?;
            ctx.delay.delay_millis(25);
            let mut b0 = [0u8; 4];
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0xB0, &mut b0)?;
            let mut b4 = [0u8; 4];
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0xB4, &mut b4)?;
            let status = u32::from_le_bytes(b0);
            let scan = u32::from_le_bytes(b4);
            Ok(format!(
                "{{\"type\":\"gslx680\",\"addr\":\"0x{:02X}\",\"b0\":\"0x{:08X}\",\"b0_ok\":{},\"scan_counter\":{}}}",
                t.addr,
                status,
                status == 0x5A5A_5A5A,
                scan
            ))
        }
        TouchKind::Gt911 => {
            let mut pid = [0u8; 4];
            ctx.i2c_read_reg16(t.i2c_bus, t.addr, 0x8140, &mut pid)?;
            let id_str = core::str::from_utf8(&pid[..3]).unwrap_or("???");
            Ok(format!(
                "{{\"type\":\"gt911\",\"addr\":\"0x{:02X}\",\"product_id\":\"{}\"}}",
                t.addr,
                json_escape(id_str)
            ))
        }
        TouchKind::Ft6336 => {
            let mut cid = [0u8; 1];
            let mut vid = [0u8; 1];
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0xA3, &mut cid)?;
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0xA8, &mut vid)?;
            Ok(format!(
                "{{\"type\":\"ft6336\",\"addr\":\"0x{:02X}\",\"chip_id\":\"0x{:02X}\",\"vendor_id\":\"0x{:02X}\"}}",
                t.addr, cid[0], vid[0]
            ))
        }
        TouchKind::Cst820 => {
            let mut cid = [0u8; 1];
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0xA7, &mut cid)?;
            Ok(format!(
                "{{\"type\":\"cst820\",\"addr\":\"0x{:02X}\",\"chip_id\":\"0x{:02X}\"}}",
                t.addr, cid[0]
            ))
        }
    }
}

pub fn touch_read(ctx: &BoardContext) -> Result<String, String> {
    let t = ctx
        .board
        .touch
        .ok_or_else(|| String::from("board has no touch controller"))?;
    let int_active_high = matches!(t.kind, TouchKind::Gslx680);
    let int_fields = if let Some(p) = t.int {
        let lvl = u8::from(ctx.gpio_read_raw(p));
        let active = if int_active_high { lvl == 1 } else { lvl == 0 };
        format!(",\"int_pin\":{},\"int_level\":{},\"int_active\":{}", p, lvl, active)
    } else {
        String::from(",\"int_pin\":null,\"int_level\":null,\"int_active\":null")
    };
    match t.kind {
        TouchKind::Cst820 => {
            let mut buf = [0u8; 6];
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0x01, &mut buf)?;
            let count = buf[1] & 0x0F;
            let x = (((buf[2] & 0x0F) as u16) << 8) | buf[3] as u16;
            let y = (((buf[4] & 0x0F) as u16) << 8) | buf[5] as u16;
            let pts = if count > 0 {
                format!("[{{\"x\":{},\"y\":{}}}]", x, y)
            } else {
                String::from("[]")
            };
            Ok(format!(
                "{{\"type\":\"cst820\",\"count\":{},\"gesture\":{},\"points\":{}{}}}",
                count, buf[0], pts, int_fields
            ))
        }
        TouchKind::Ft6336 => {
            let mut buf = [0u8; 13];
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0x02, &mut buf)?;
            let count = (buf[0] & 0x0F).min(2) as usize;
            let mut pts = Vec::new();
            for i in 0..count {
                let b = 1 + i * 6;
                let x = (((buf[b] & 0x0F) as u16) << 8) | buf[b + 1] as u16;
                let y = (((buf[b + 2] & 0x0F) as u16) << 8) | buf[b + 3] as u16;
                pts.push(format!("{{\"x\":{},\"y\":{}}}", x, y));
            }
            Ok(format!(
                "{{\"type\":\"ft6336\",\"count\":{},\"points\":[{}]{}}}",
                count,
                pts.join(","),
                int_fields
            ))
        }
        TouchKind::Gt911 => {
            let mut st = [0u8; 1];
            ctx.i2c_read_reg16(t.i2c_bus, t.addr, 0x814E, &mut st)?;
            let count = (st[0] & 0x0F).min(5) as usize;
            let mut pts = Vec::new();
            if count > 0 {
                let mut raw = vec![0u8; count * 8];
                ctx.i2c_read_reg16(t.i2c_bus, t.addr, 0x814F, &mut raw)?;
                for i in 0..count {
                    let o = i * 8;
                    let x = u16::from_le_bytes([raw[o + 1], raw[o + 2]]);
                    let y = u16::from_le_bytes([raw[o + 3], raw[o + 4]]);
                    pts.push(format!("{{\"id\":{},\"x\":{},\"y\":{}}}", raw[o], x, y));
                }
            }
            let _ = ctx.i2c_write_reg16(t.i2c_bus, t.addr, 0x814E, &[0x00]);
            Ok(format!(
                "{{\"type\":\"gt911\",\"status\":\"0x{:02X}\",\"count\":{},\"points\":[{}]{}}}",
                st[0],
                count,
                pts.join(","),
                int_fields
            ))
        }
        TouchKind::Gslx680 => {
            let mut b0 = [0u8; 4];
            let mut b4 = [0u8; 4];
            let mut frame = [0u8; 24];
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0xB0, &mut b0)?;
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0xB4, &mut b4)?;
            ctx.i2c_read_reg(t.i2c_bus, t.addr, 0x80, &mut frame)?;
            let count = (frame[0] & 0x0F).min(5) as usize;
            let mut pts = Vec::new();
            for i in 0..count {
                let o = 4 + i * 4;
                let rx = (frame[o] as u16) | (((frame[o + 1] & 0x0F) as u16) << 8);
                let ry = (frame[o + 2] as u16) | (((frame[o + 3] & 0x0F) as u16) << 8);
                pts.push(format!("{{\"rx\":{},\"ry\":{}}}", rx, ry));
            }
            Ok(format!(
                "{{\"type\":\"gslx680\",\"b0\":\"0x{:08X}\",\"scan_counter\":{},\"count\":{},\"points\":[{}]{}}}",
                u32::from_le_bytes(b0),
                u32::from_le_bytes(b4),
                count,
                pts.join(","),
                int_fields
            ))
        }
    }
}

pub fn headtouch_read(ctx: &BoardContext) -> Result<String, String> {
    let ht = ctx
        .board
        .head_touch
        .ok_or_else(|| String::from("board has no Si12T head touch sensor"))?;
    let mut b = [0u8; 3];
    ctx.i2c_read_reg(ht.i2c_bus, ht.addr, 0x10, &mut b)?;
    let z0 = b[0] & 0x03;
    let z1 = (b[0] >> 2) & 0x03;
    let z2 = (b[0] >> 4) & 0x03;
    Ok(format!(
        "{{\"type\":\"si12t\",\"addr\":\"0x{:02X}\",\"zones\":[{},{},{}]}}",
        ht.addr, z0, z1, z2
    ))
}

pub fn buzzer_play(ctx: &BoardContext, freq_hz: u32, duration_ms: u32) -> Result<String, String> {
    let pin = ctx
        .board
        .buzzer_pin
        .ok_or_else(|| String::from("board has no buzzer"))?;
    let freq = freq_hz.clamp(50, 20_000);
    let dur = duration_ms.min(5000);
    unsafe {
        let mut ledc = Ledc::new(LEDC::steal());
        ledc.set_global_slow_clock(LSGlobalClkSource::APBClk);
        let mut lstimer = ledc.timer::<LowSpeed>(timer::Number::Timer0);
        lstimer
            .configure(timer::config::Config {
                duty: timer::config::Duty::Duty10Bit,
                clock_source: timer::LSClockSource::APBClk,
                frequency: Rate::from_hz(freq),
            })
            .map_err(|_| String::from("ledc timer config failed"))?;
        let mut ch = ledc.channel(channel::Number::Channel0, AnyPin::steal(pin));
        ch.configure(channel::config::Config {
            timer: &lstimer,
            duty_pct: 50,
            drive_mode: DriveMode::PushPull,
        })
        .map_err(|_| String::from("ledc channel config failed"))?;
        ctx.delay.delay_millis(dur);
        let _ = ch.set_duty(0);
    }
    Ok(format!(
        "{{\"pin\":{},\"freq_hz\":{},\"duration_ms\":{}}}",
        pin, freq, dur
    ))
}


/// Accepts `esp-hal 1.3.0`'s `TxError::Underrun` solely when hardware reports a clean
/// `CH0_TX_END` with no `CH0_TX_ERR` and `mem_raddr_ex == expected_codes` (compensating for
/// `esp-emu` v1.5.0 stopping `mem_raddr_ex` at the end marker instead of one slot past it).
fn rmt_tx_result(res: Result<(), esp_hal::rmt::TxError>, expected_codes: usize, label: &str) -> Result<(), String> {
    match res {
        Ok(()) => Ok(()),
        Err(esp_hal::rmt::TxError::Underrun) => {
            let rmt_regs = esp_hal::peripherals::RMT::regs();
            let raw = rmt_regs.int_raw().read();
            let raddr = rmt_regs.ch_tx_status(0).read().mem_raddr_ex().bits() as usize;
            if raw.ch_tx_end(0).bit() && !raw.ch_tx_err(0).bit() && raddr == expected_codes {
                Ok(())
            } else {
                Err(format!(
                    "{label}: Underrun (end={} err={} raddr={raddr} expected={expected_codes})",
                    raw.ch_tx_end(0).bit(),
                    raw.ch_tx_err(0).bit(),
                ))
            }
        }
        Err(e) => Err(format!("{label}: {:?}", e)),
    }
}

fn ws2812_send(pin: u8, grb_pixels: &[[u8; 3]]) -> Result<(), String> {
    unsafe {
        let rmt = Rmt::new(
            RMT::steal(),
            RmtConfig::default().with_frequency(Rate::from_mhz(80)),
        )
        .map_err(|_| String::from("rmt init failed"))?;
        let mut ch = rmt
            .tx_channel(
                (RMT_CH0::steal(), RMT_CH1::steal()),
                TxConfig::default()
                    .with_tick_rate(Rate::from_mhz(10)) // 100 ns / tick
                    .with_idle_level(Level::Low),
            )
            .map_err(|_| String::from("rmt tx ch failed"))?
            .with_pin(AnyPin::steal(pin));
        // 100 ns ticks: T0H=4 (400ns), T0L=8 (800ns), T1H=8 (800ns), T1L=4 (400ns)
        let mut codes = Vec::with_capacity(grb_pixels.len() * 24 + 2);
        for px in grb_pixels {
            for &byte in px {
                for bit in (0..8).rev() {
                    if (byte & (1 << bit)) != 0 {
                        codes.push(PulseCode::new(Level::High, 8, Level::Low, 4));
                    } else {
                        codes.push(PulseCode::new(Level::High, 4, Level::Low, 8));
                    }
                }
            }
        }
        codes.push(PulseCode::new(Level::Low, 300, Level::Low, 300)); // 60 us reset
        rmt_tx_result(ch.transmit(&codes), codes.len(), "rmt ws2812 tx failed")?;
    }
    Ok(())
}

pub fn led_set(ctx: &BoardContext, r: u8, g: u8, b: u8) -> Result<String, String> {
    let led = ctx
        .board
        .led
        .ok_or_else(|| String::from("board has no LED"))?;
    match led {
        LedSpec::Ws2812 { pin, count } => {
            let pixels = vec![[g, r, b]; count as usize];
            ws2812_send(pin, &pixels)?;
            Ok(format!(
                "{{\"type\":\"ws2812\",\"pin\":{},\"count\":{},\"rgb\":[{},{},{}]}}",
                pin, count, r, g, b
            ))
        }
        LedSpec::Py32Neo {
            i2c_bus,
            addr,
            count,
        } => {
            let rgb565 = (((r as u16) & 0xF8) << 8)
                | (((g as u16) & 0xFC) << 3)
                | (((b as u16) >> 3) & 0x1F);
            let le = rgb565.to_le_bytes();
            let mut buf = Vec::with_capacity(count as usize * 2);
            for _ in 0..count {
                buf.extend_from_slice(&le);
            }
            ctx.i2c_write_reg(i2c_bus, addr, 0x30, &buf)?;
            ctx.i2c_write_reg(i2c_bus, addr, 0x24, &[(count & 0x3F) | 0x40])?;
            Ok(format!(
                "{{\"type\":\"py32_neo\",\"addr\":\"0x{:02X}\",\"count\":{},\"rgb\":[{},{},{}]}}",
                addr, count, r, g, b
            ))
        }
        LedSpec::RgbComposite {
            r: pr,
            g: pg,
            b: pb,
        } => {
            ctx.set_pin_ref(pr, r > 0)?;
            ctx.set_pin_ref(pg, g > 0)?;
            ctx.set_pin_ref(pb, b > 0)?;
            Ok(format!(
                "{{\"type\":\"rgb_composite\",\"rgb\":[{},{},{}]}}",
                r, g, b
            ))
        }
        LedSpec::StatusPin { pin } => {
            let on = r > 0 || g > 0 || b > 0;
            ctx.gpio_write(pin, on);
            Ok(format!(
                "{{\"type\":\"status_led\",\"pin\":{},\"on\":{}}}",
                pin, on
            ))
        }
    }
}

pub fn frontlight_set(ctx: &BoardContext, pct: u8) -> Result<String, String> {
    let fl = ctx
        .board
        .frontlight
        .ok_or_else(|| String::from("board has no frontlight"))?;
    let pct = pct.min(100);
    match fl {
        FrontlightSpec::Lm3630a {
            i2c_bus,
            addr,
            en_pin,
        } => {
            ctx.gpio_write(en_pin, pct > 0);
            let br = ((pct as u32) * 255 / 100) as u8;
            let ctrl = if pct > 0 { 0x06 } else { 0x80 }; // enable ch A + B, or sleep
            ctx.i2c_write_reg(i2c_bus, addr, 0x00, &[ctrl])?;
            ctx.i2c_write_reg(i2c_bus, addr, 0x03, &[br, br])?;
            Ok(format!(
                "{{\"type\":\"lm3630a\",\"addr\":\"0x{:02X}\",\"en_pin\":{},\"pct\":{},\"level\":{}}}",
                addr, en_pin, pct, br
            ))
        }
        FrontlightSpec::M5Pm1Pwm { i2c_bus, addr, ch } => {
            let raw = ((pct as u32) * 4095 / 100) as u16;
            let lo = (raw & 0xFF) as u8;
            let hi = ((raw >> 8) as u8 & 0x0F) | if pct > 0 { 0x10 } else { 0x00 };
            let reg = if ch == 0 { 0x30 } else { 0x32 };
            ctx.i2c_write_reg(i2c_bus, addr, reg, &[lo, hi])?;
            Ok(format!(
                "{{\"type\":\"m5pm1_pwm\",\"addr\":\"0x{:02X}\",\"ch\":{},\"pct\":{},\"raw\":{}}}",
                addr, ch, pct, raw
            ))
        }
    }
}

pub fn haptic_set(ctx: &BoardContext, pct: u8) -> Result<String, String> {
    let h = ctx
        .board
        .haptic
        .ok_or_else(|| String::from("board has no haptic motor"))?;
    let pct = pct.min(100);
    let raw = ((pct as u32) * 4095 / 100) as u16;
    let lo = (raw & 0xFF) as u8;
    let hi = ((raw >> 8) as u8 & 0x0F) | if pct > 0 { 0x80 } else { 0x00 };
    let reg = 0x1B + h.ch * 2;
    ctx.i2c_write_reg(h.i2c_bus, h.addr, reg, &[lo, hi])?;
    Ok(format!(
        "{{\"pin\":\"ioe1:{}\",\"ch\":{},\"pct\":{},\"raw\":{}}}",
        h.pin, h.ch, pct, raw
    ))
}

pub fn latch_set(ctx: &BoardContext, name: &str, on: bool) -> Result<String, String> {
    let spec = ctx
        .board
        .latches
        .iter()
        .find(|l| l.name == name)
        .ok_or_else(|| String::from("unknown latch name for this board"))?;
    let level = if spec.active_low { !on } else { on };
    ctx.gpio_write(spec.pin, level);
    Ok(format!(
        "{{\"name\":\"{}\",\"pin\":{},\"active\":{},\"level_high\":{}}}",
        spec.name, spec.pin, on, level
    ))
}

fn lora_transfer(ctx: &BoardContext, tx: &[u8]) -> Result<Vec<u8>, String> {
    let lora = ctx
        .board
        .lora
        .ok_or_else(|| String::from("board has no SX1262 LoRa"))?;
    let mut rx = tx.to_vec();
    unsafe {
        let cfg = SpiConfig::default()
            .with_frequency(Rate::from_mhz(4))
            .with_mode(SpiMode::_0);
        let mut spi = Spi::new(SPI2::steal(), cfg)
            .map_err(|_| String::from("lora spi init failed"))?
            .with_sck(AnyPin::steal(lora.spi.sclk))
            .with_mosi(AnyPin::steal(lora.spi.mosi.unwrap_or(38)))
            .with_miso(AnyPin::steal(lora.spi.miso.unwrap_or(40)));
        ctx.gpio_write(lora.cs, false);
        let res = spi.transfer(&mut rx);
        ctx.gpio_write(lora.cs, true);
        res.map_err(|_| String::from("lora spi transfer failed"))?;
    }
    Ok(rx)
}

fn lora_ensure_ready(ctx: &BoardContext) -> Result<(), String> {
    let lora = ctx
        .board
        .lora
        .ok_or_else(|| String::from("board has no SX1262 LoRa"))?;
    if let Some(pwr) = lora.power {
        let _ = ctx.set_pin_ref(pwr, true);
    }
    if let Some(rst) = lora.rst {
        let _ = ctx.set_pin_ref(rst, true);
    }
    if let Some(sw) = lora.ant_sw {
        let _ = ctx.set_pin_ref(sw, true);
    }
    ctx.delay.delay_millis(2);
    Ok(())
}

pub fn lora_info(ctx: &BoardContext) -> Result<String, String> {
    lora_ensure_ready(ctx)?;
    let _ = lora_transfer(ctx, &[0x80, 0x00]); // SetStandby RC
    ctx.delay.delay_millis(1);
    let _ = lora_transfer(ctx, &[0x8A, 0x01]); // SetPacketType LoRa
    let st = lora_transfer(ctx, &[0xC0, 0x00])?;
    let pt = lora_transfer(ctx, &[0x11, 0x00, 0x00])?;
    let irq = lora_transfer(ctx, &[0x12, 0x00, 0x00, 0x00])?;
    let irq_val = u16::from_be_bytes([irq[2], irq[3]]);
    Ok(format!(
        "{{\"type\":\"sx1262\",\"status\":\"0x{:02X}\",\"packet_type\":{},\"irq\":\"0x{:04X}\"}}",
        st[1], pt[2], irq_val
    ))
}

pub fn lora_tx(ctx: &BoardContext, payload: &[u8]) -> Result<String, String> {
    lora_ensure_ready(ctx)?;
    let _ = lora_transfer(ctx, &[0x80, 0x00]); // STDBY_RC
    let _ = lora_transfer(ctx, &[0x8A, 0x01]); // LoRa
    let freq_reg: u32 = ((915_000_000u64 << 25) / 32_000_000) as u32;
    let fb = freq_reg.to_be_bytes();
    let _ = lora_transfer(ctx, &[0x86, fb[0], fb[1], fb[2], fb[3]]);
    let _ = lora_transfer(ctx, &[0x8B, 0x07, 0x04, 0x01, 0x00]); // SF7, 125kHz, CR4/5
    let len = payload.len().min(200) as u8;
    let _ = lora_transfer(ctx, &[0x8C, 0x00, 0x08, 0x00, len, 0x01, 0x00]);
    let _ = lora_transfer(ctx, &[0x8F, 0x00, 0x80]); // TX base 0, RX base 128
    let mut wb = Vec::with_capacity(2 + len as usize);
    wb.push(0x0E);
    wb.push(0x00);
    wb.extend_from_slice(&payload[..len as usize]);
    let _ = lora_transfer(ctx, &wb)?;
    let _ = lora_transfer(ctx, &[0x02, 0xFF, 0xFF]); // ClearIrq
    let _ = lora_transfer(ctx, &[0x83, 0x00, 0x00, 0x00]); // SetTx
    Ok(format!(
        "{{\"tx_bytes\":{},\"hex\":\"{}\"}}",
        len,
        format_hex(&payload[..len as usize])
    ))
}

pub fn lora_rx(ctx: &mut BoardContext) -> Result<String, String> {
    lora_ensure_ready(ctx)?;
    let irq = lora_transfer(ctx, &[0x12, 0x00, 0x00, 0x00])?;
    let irq_val = u16::from_be_bytes([irq[2], irq[3]]);
    let st = lora_transfer(ctx, &[0x13, 0x00, 0x00, 0x00])?;
    let rx_len = (st[2] as usize).clamp(1, 255);
    let rx_start = st[3];
    let mut buf = vec![0u8; 3 + rx_len];
    buf[0] = 0x1E;
    buf[1] = rx_start;
    let rx = lora_transfer(ctx, &buf)?;
    let payload = &rx[3..];
    ctx.last_lora_rx = payload.to_vec();
    Ok(format!(
        "{{\"irq\":\"0x{:04X}\",\"data_hex\":\"{}\"}}",
        irq_val,
        format_hex(payload)
    ))
}

pub fn nfc_info(ctx: &BoardContext) -> Result<String, String> {
    let nfc = ctx
        .board
        .nfc
        .ok_or_else(|| String::from("board has no ST25R3916 NFC"))?;
    if let Some(pwr) = nfc.power {
        let _ = ctx.set_pin_ref(pwr, true);
        ctx.delay.delay_millis(2);
    }
    let mut id = [0u8; 1];
    ctx.i2c_write_read(nfc.i2c_bus, nfc.addr, &[0x40 | 0x3F], &mut id)?;
    Ok(format!(
        "{{\"type\":\"st25r3916\",\"addr\":\"0x{:02X}\",\"ic_identity\":\"0x{:02X}\",\"valid\":{}}}",
        nfc.addr,
        id[0],
        id[0] == 0x28
    ))
}

pub fn nfc_poll(ctx: &BoardContext) -> Result<String, String> {
    let nfc = ctx
        .board
        .nfc
        .ok_or_else(|| String::from("board has no ST25R3916 NFC"))?;
    if let Some(pwr) = nfc.power {
        let _ = ctx.set_pin_ref(pwr, true);
        ctx.delay.delay_millis(2);
    }
    let _ = ctx.i2c_write(nfc.i2c_bus, nfc.addr, &[0xC1]); // SET_DEFAULT
    let _ = ctx.i2c_write(nfc.i2c_bus, nfc.addr, &[0xC2]); // CLEAR_FIFO
    let _ = ctx.i2c_write(nfc.i2c_bus, nfc.addr, &[0xC6]); // TRANSMIT_REQA
    ctx.delay.delay_millis(2);
    let mut irq = [0u8; 1];
    ctx.i2c_write_read(nfc.i2c_bus, nfc.addr, &[0x40 | 0x1A], &mut irq)?;
    let mut fifo_len = [0u8; 1];
    ctx.i2c_write_read(nfc.i2c_bus, nfc.addr, &[0x40 | 0x1E], &mut fifo_len)?;
    let n = (fifo_len[0] as usize).min(16);
    let mut tag = Vec::new();
    if n > 0 {
        tag.resize(n, 0);
        let _ = ctx.i2c_write_read(nfc.i2c_bus, nfc.addr, &[0x9F], &mut tag);
    }
    Ok(format!(
        "{{\"irq\":\"0x{:02X}\",\"fifo_len\":{},\"atqa_hex\":\"{}\"}}",
        irq[0],
        n,
        format_hex(&tag)
    ))
}

pub fn ir_tx(ctx: &BoardContext, addr: u8, cmd: u8) -> Result<String, String> {
    let ir = ctx
        .board
        .ir
        .ok_or_else(|| String::from("board has no IR transceiver"))?;
    // NEC protocol: 9ms mark, 4.5ms space, 32 bits LSB-first (addr, ~addr, cmd, ~cmd), 562us stop mark
    let bytes = [addr, !addr, cmd, !cmd];
    let mut codes = Vec::with_capacity(35);
    codes.push(PulseCode::new(Level::High, 9000, Level::Low, 4500));
    for b in bytes {
        for bit in 0..8 {
            let space = if ((b >> bit) & 1) != 0 { 1687 } else { 562 };
            codes.push(PulseCode::new(Level::High, 562, Level::Low, space));
        }
    }
    codes.push(PulseCode::new(Level::High, 562, Level::Low, 562));
    unsafe {
        let rmt = Rmt::new(
            RMT::steal(),
            RmtConfig::default().with_frequency(Rate::from_mhz(80)),
        )
        .map_err(|_| String::from("rmt init failed"))?;
        let mut ch = rmt
            .tx_channel(
                RMT_CH0::steal(),
                TxConfig::default()
                    .with_tick_rate(Rate::from_mhz(1)) // 1 us / tick
                    .with_idle_level(Level::Low)
                    .with_carrier(
                        CarrierConfig::default()
                            .with_frequency(Rate::from_khz(38))
                            .with_duty_percent(33)
                            .with_level(Level::High),
                    ),
            )
            .map_err(|_| String::from("rmt ir tx ch failed"))?
            .with_pin(AnyPin::steal(ir.tx_pin));
        rmt_tx_result(ch.transmit(&codes), codes.len(), "rmt ir tx failed")?;
    }
    Ok(format!(
        "{{\"tx_pin\":{},\"addr\":\"0x{:02X}\",\"cmd\":\"0x{:02X}\",\"pulses\":{}}}",
        ir.tx_pin,
        addr,
        cmd,
        codes.len()
    ))
}

pub fn ir_rx(ctx: &BoardContext) -> Result<String, String> {
    let ir = ctx
        .board
        .ir
        .ok_or_else(|| String::from("board has no IR transceiver"))?;
    let rx_pin = ir
        .rx_pin
        .ok_or_else(|| String::from("board has no IR RX pin"))?;
    let mut buf = [PulseCode::default(); 48];
    let count = unsafe {
        let rmt = Rmt::new(
            RMT::steal(),
            RmtConfig::default().with_frequency(Rate::from_mhz(80)),
        )
        .map_err(|_| String::from("rmt init failed"))?;
        let mut ch = rmt
            .rx_channel(
                RMT_CH4::steal(),
                RxConfig::default()
                    .with_tick_rate(Rate::from_mhz(1))
                    .with_idle_ns(20_000_000),
            )
            .map_err(|_| String::from("rmt ir rx ch failed"))?
            .with_pin(AnyPin::steal(rx_pin));
        let mut rx = ch.start_receive();
        let start = esp_hal::time::Instant::now();
        let mut got = 0usize;
        while start.elapsed().as_millis() < 200 {
            if let Ok(prog) = rx.poll(&mut buf) {
                match prog {
                    esp_hal::rmt::RxProgress::Done(n) => {
                        got = n;
                        break;
                    }
                    esp_hal::rmt::RxProgress::Receiving(_) => {}
                }
            }
        }
        got
    };
    Ok(format!("{{\"rx_pin\":{},\"pulses\":{}}}", rx_pin, count))
}

fn scs_checksum(id: u8, len: u8, inst: u8, params: &[u8]) -> u8 {
    let mut sum = id.wrapping_add(len).wrapping_add(inst);
    for &p in params {
        sum = sum.wrapping_add(p);
    }
    !sum
}

fn scs_transact(
    ctx: &BoardContext,
    id: u8,
    inst: u8,
    params: &[u8],
) -> Result<Vec<u8>, String> {
    let sb = ctx
        .board
        .servos
        .ok_or_else(|| String::from("board has no SCS0009 servo bus"))?;
    if let Some(pwr) = sb.power {
        let _ = ctx.set_pin_ref(pwr, true);
    }
    let len = (params.len() + 2) as u8;
    let csum = scs_checksum(id, len, inst, params);
    let mut pkt = Vec::with_capacity(6 + params.len());
    pkt.push(0xFF);
    pkt.push(0xFF);
    pkt.push(id);
    pkt.push(len);
    pkt.push(inst);
    pkt.extend_from_slice(params);
    pkt.push(csum);

    let mut rx = Vec::new();
    unsafe {
        let cfg = UartConfig::default().with_baudrate(sb.uart.baud);
        let mut u1 = Uart::new(UART1::steal(), cfg)
            .map_err(|_| String::from("uart1 init failed"))?
            .with_tx(AnyPin::steal(sb.uart.tx))
            .with_rx(AnyPin::steal(sb.uart.rx));
        let _ = u1.write(&pkt);
        let _ = u1.flush();
        let start = esp_hal::time::Instant::now();
        let mut tmp = [0u8; 32];
        while start.elapsed().as_millis() < 20 {
            if u1.read_ready()
                && let Ok(n) = u1.read(&mut tmp)
            {
                rx.extend_from_slice(&tmp[..n]);
                if rx.len() >= 6 {
                    let expected_total = 4 + rx[3] as usize;
                    if rx.len() >= expected_total {
                        break;
                    }
                }
            }
        }
    }
    Ok(rx)
}

pub fn servo_ping(ctx: &BoardContext, id: u8) -> Result<String, String> {
    let rx = scs_transact(ctx, id, 0x01, &[])?;
    let ok = rx.len() >= 6 && rx[0] == 0xFF && rx[1] == 0xFF && rx[2] == id;
    Ok(format!(
        "{{\"id\":{},\"ok\":{},\"raw\":\"{}\"}}",
        id,
        ok,
        format_hex(&rx)
    ))
}

pub fn servo_read(ctx: &BoardContext, id: u8) -> Result<String, String> {
    // Present Position is at 0x38 (56), 2 bytes (big-endian in SCS0009)
    let rx = scs_transact(ctx, id, 0x02, &[56, 2])?;
    if rx.len() >= 8 && rx[0] == 0xFF && rx[1] == 0xFF {
        let pos = u16::from_be_bytes([rx[5], rx[6]]);
        Ok(format!(
            "{{\"id\":{},\"pos\":{},\"error\":{}}}",
            id, pos, rx[4]
        ))
    } else {
        Ok(format!(
            "{{\"id\":{},\"ok\":false,\"raw\":\"{}\"}}",
            id,
            format_hex(&rx)
        ))
    }
}

pub fn servo_move(ctx: &BoardContext, id: u8, pos: u16) -> Result<String, String> {
    let p = pos.min(1000).to_be_bytes();
    let rx = scs_transact(ctx, id, 0x03, &[42, p[0], p[1]])?;
    Ok(format!(
        "{{\"id\":{},\"goal_pos\":{},\"ack_bytes\":{}}}",
        id,
        pos.min(1000),
        rx.len()
    ))
}

pub fn camera_info(ctx: &BoardContext) -> Result<String, String> {
    let cam = ctx
        .board
        .camera
        .ok_or_else(|| String::from("board has no camera"))?;
    if let Some(rst) = cam.rst {
        let _ = ctx.set_pin_ref_raw(rst, false);
        ctx.delay.delay_millis(2);
        let _ = ctx.set_pin_ref_raw(rst, true);
        ctx.delay.delay_millis(5);
    }
    let mut pid = [0u8; 1];
    ctx.i2c_read_reg(cam.i2c_bus, cam.addr, 0x00, &mut pid)?;
    Ok(format!(
        "{{\"type\":\"gc0308\",\"addr\":\"0x{:02X}\",\"pid\":\"0x{:02X}\",\"valid\":{}}}",
        cam.addr,
        pid[0],
        pid[0] == 0x9B
    ))
}

pub fn codec_probe(ctx: &BoardContext) -> Result<String, String> {
    let c = ctx
        .board
        .codec
        .ok_or_else(|| String::from("board has no audio codec"))?;
    if let Some(pwr) = c.power {
        let _ = ctx.set_pin_ref(pwr, true);
    }
    match c.kind {
        CodecKind::Es8311 => {
            let mut id = [0u8; 2];
            ctx.i2c_read_reg(c.i2c_bus, c.addr, 0xFD, &mut id)?;
            Ok(format!(
                "{{\"type\":\"es8311\",\"id\":\"0x{:02X}{:02X}\"}}",
                id[0], id[1]
            ))
        }
        CodecKind::Aw88298 => {
            let mut id = [0u8; 2];
            ctx.i2c_read_reg(c.i2c_bus, c.addr, 0x00, &mut id)?;
            Ok(format!(
                "{{\"type\":\"aw88298\",\"id\":\"0x{:04X}\"}}",
                u16::from_be_bytes(id)
            ))
        }
    }
}
