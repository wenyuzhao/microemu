use crate::{
    audio, camera,
    codec::{format_hex, json_escape, parse_hex_bytes, parse_hex_u32, uart_writeln},
    display,
    hw::{BoardContext, PatternMode},
    periphs, sd,
};
use alloc::{format, string::String, vec, vec::Vec};
use esp_hal::{Blocking, time::Instant, uart::Uart};

fn ok(uart: &mut Uart<'_, Blocking>, json: &str) {
    let mut line = String::with_capacity(json.len() + 4);
    line.push_str("@OK ");
    line.push_str(json);
    uart_writeln(uart, &line);
}

fn err(uart: &mut Uart<'_, Blocking>, msg: &str) {
    let line = format!("@ERR {{\"error\":\"{}\"}}", json_escape(msg));
    uart_writeln(uart, &line);
}

fn finish(uart: &mut Uart<'_, Blocking>, res: Result<String, String>) {
    match res {
        Ok(json) => ok(uart, &json),
        Err(e) => err(uart, &e),
    }
}

fn board_info_json(ctx: &BoardContext) -> String {
    let b = ctx.board;
    format!(
        "{{\"id\":\"{}\",\"name\":\"{}\",\"display\":[{},{}],\"has_touch\":{},\"has_pmic\":{},\"has_ioe\":{},\"has_rtc\":{},\"has_imu\":{},\"has_mag\":{},\"has_env\":{},\"has_light\":{},\"has_adc\":{},\"has_codec\":{},\"has_mic\":{},\"has_buzzer\":{},\"has_led\":{},\"has_frontlight\":{},\"has_haptic\":{},\"has_lora\":{},\"has_nfc\":{},\"has_ir\":{},\"has_servos\":{},\"has_camera\":{},\"has_sd\":{}}}",
        b.id,
        json_escape(b.name),
        b.display.width,
        b.display.height,
        b.touch.is_some(),
        b.pmic.is_some(),
        b.ioe1.is_some(),
        b.rtc.is_some(),
        b.imu.is_some(),
        b.mag.is_some(),
        b.env.is_some(),
        b.light.is_some(),
        b.battery_adc.is_some(),
        b.codec.is_some(),
        b.mic.is_some(),
        b.buzzer_pin.is_some(),
        b.led.is_some(),
        b.frontlight.is_some(),
        b.haptic.is_some(),
        b.lora.is_some(),
        b.nfc.is_some(),
        b.ir.is_some(),
        b.servos.is_some(),
        b.camera.is_some(),
        b.sd.is_some()
    )
}

fn run_selftest(ctx: &mut BoardContext) -> String {
    let mut results: Vec<String> = Vec::new();
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut record = |name: &str, r: Result<String, String>| match r {
        Ok(_) => {
            passed += 1;
            results.push(format!("\"{}\":true", name));
        }
        Err(_) => {
            failed += 1;
            results.push(format!("\"{}\":false", name));
        }
    };

    if ctx.board.pmic.is_some() {
        record("pmic", periphs::pmic_read(ctx));
    }
    if ctx.board.ioe1.is_some() {
        record("ioe", periphs::ioe_info(ctx));
    }
    if ctx.board.rtc.is_some() {
        record("rtc", periphs::rtc_read(ctx));
    }
    if ctx.board.imu.is_some() {
        record("imu", periphs::imu_read(ctx));
    }
    if ctx.board.mag.is_some() {
        record("mag", periphs::mag_read(ctx));
    }
    if ctx.board.env.is_some() {
        record("env", periphs::env_read(ctx));
    }
    if ctx.board.light.is_some() {
        record("light", periphs::light_read(ctx));
    }
    if ctx.board.touch.is_some() {
        record("touch", periphs::touch_init(ctx));
    }
    if ctx.board.head_touch.is_some() {
        record("headtouch", periphs::headtouch_read(ctx));
    }
    if ctx.board.battery_adc.is_some() {
        record("adc", periphs::adc_read(ctx));
    }
    if ctx.board.codec.is_some() {
        record("codec", periphs::codec_probe(ctx));
    }
    if ctx.board.lora.is_some() {
        record("lora", periphs::lora_info(ctx));
    }
    if ctx.board.nfc.is_some() {
        record("nfc", periphs::nfc_info(ctx));
    }
    if ctx.board.camera.is_some() {
        record("camera", periphs::camera_info(ctx));
    }
    if let Some(sb) = ctx.board.servos
        && let Some(&id) = sb.ids.first()
    {
        record("servo", periphs::servo_ping(ctx, id));
    }
    record("display", display::display_init(ctx));

    format!(
        "{{\"board\":\"{}\",\"passed\":{},\"failed\":{},\"results\":{{{}}}}}",
        ctx.board.id,
        passed,
        failed,
        results.join(",")
    )
}

pub fn handle_command(
    ctx: &mut BoardContext,
    uart: &mut Uart<'_, Blocking>,
    line: &str,
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    match parts[0] {
        "help" => {
            ok(
                uart,
                "{\"commands\":[\"help\",\"ping\",\"board list|select|auto|info\",\"i2c scan|read|write\",\"pmic read|gpio\",\"ioe info|gpio|pwm\",\"rtc read|set|ram\",\"imu read\",\"mag read\",\"env read\",\"light read\",\"adc read\",\"buttons read\",\"touch init|read\",\"headtouch read\",\"display init|pattern|text|dump\",\"audio tone|record|dump\",\"buzzer\",\"led set\",\"frontlight\",\"haptic\",\"latch\",\"lora info|tx|rx\",\"nfc info|poll\",\"ir tx|rx\",\"servo ping|move|read\",\"camera info\",\"sd init|info|readblock|writeblock|ls|read|write\",\"selftest\"]}",
            );
        }
        "ping" => {
            let ms = Instant::now().duration_since_epoch().as_millis();
            ok(uart, &format!("{{\"pong\":true,\"uptime_ms\":{}}}", ms));
        }
        "board" => match parts.get(1).copied() {
            Some("list") => ok(
                uart,
                &format!(
                    "{{\"boards\":{},\"active\":\"{}\"}}",
                    BoardContext::board_list_json(),
                    ctx.board.id
                ),
            ),
            Some("info") => ok(uart, &board_info_json(ctx)),
            Some("select") => {
                if let Some(id) = parts.get(2) {
                    match ctx.select_board(id) {
                        Ok(()) => ok(uart, &board_info_json(ctx)),
                        Err(e) => err(uart, e),
                    }
                } else {
                    err(uart, "usage: board select <id>");
                }
            }
            Some("auto") => match ctx.auto_detect() {
                Ok(_) => ok(uart, &board_info_json(ctx)),
                Err(e) => err(uart, e),
            },
            _ => err(uart, "usage: board <list|select|auto|info>"),
        },
        "i2c" => match parts.get(1).copied() {
            Some("scan") => {
                let bus = parts
                    .get(2)
                    .and_then(|s| s.parse::<u8>().ok())
                    .unwrap_or(0);
                finish(
                    uart,
                    ctx.i2c_scan(bus).map(|addrs| {
                        let list: Vec<String> =
                            addrs.iter().map(|a| format!("\"0x{:02X}\"", a)).collect();
                        format!("{{\"bus\":{},\"addrs\":[{}]}}", bus, list.join(","))
                    }),
                );
            }
            Some("read") if parts.len() >= 6 => {
                let bus = parts[2].parse::<u8>().unwrap_or(0);
                let Some(addr) = parse_hex_u32(parts[3]).map(|v| v as u8) else {
                    err(uart, "invalid addr hex");
                    return;
                };
                let Some(reg) = parse_hex_u32(parts[4]).map(|v| v as u8) else {
                    err(uart, "invalid reg hex");
                    return;
                };
                let len = parts[5].parse::<usize>().unwrap_or(1).clamp(1, 64);
                let mut buf = vec![0u8; len];
                finish(
                    uart,
                    ctx.i2c_read_reg(bus, addr, reg, &mut buf).map(|()| {
                        format!(
                            "{{\"bus\":{},\"addr\":\"0x{:02X}\",\"reg\":\"0x{:02X}\",\"hex\":\"{}\"}}",
                            bus,
                            addr,
                            reg,
                            format_hex(&buf)
                        )
                    }),
                );
            }
            Some("write") if parts.len() >= 6 => {
                let bus = parts[2].parse::<u8>().unwrap_or(0);
                let Some(addr) = parse_hex_u32(parts[3]).map(|v| v as u8) else {
                    err(uart, "invalid addr hex");
                    return;
                };
                let Some(reg) = parse_hex_u32(parts[4]).map(|v| v as u8) else {
                    err(uart, "invalid reg hex");
                    return;
                };
                let Some(bytes) = parse_hex_bytes(parts[5]) else {
                    err(uart, "invalid hex bytes");
                    return;
                };
                finish(
                    uart,
                    ctx.i2c_write_reg(bus, addr, reg, &bytes).map(|()| {
                        format!("{{\"bus\":{},\"addr\":\"0x{:02X}\",\"written\":{}}}", bus, addr, bytes.len())
                    }),
                );
            }
            _ => err(uart, "usage: i2c <scan|read|write> ..."),
        },
        "pmic" => match parts.get(1).copied() {
            Some("read") => finish(uart, periphs::pmic_read(ctx)),
            Some("gpio") if parts.len() >= 4 => {
                let pin = parts[2].parse::<u8>().unwrap_or(0);
                let high = parts[3] != "0";
                finish(uart, periphs::pmic_gpio(ctx, pin, high));
            }
            Some("wdt") if parts.get(2) == Some(&"feed") => {
                finish(uart, periphs::pmic_wdt_feed(ctx));
            }
            Some("wdt") if parts.len() >= 3 => {
                let sec = parts[2].parse::<u8>().unwrap_or(0);
                finish(uart, periphs::pmic_wdt(ctx, sec));
            }
            Some("charger") => finish(uart, periphs::pmic_charger(ctx)),
            Some("bqdm") => finish(uart, periphs::pmic_bqdm(ctx)),
            Some("rail") if parts.len() >= 4 => {
                let Some(reg) = parse_hex_u32(parts[2]).map(|v| v as u8) else {
                    err(uart, "invalid reg hex");
                    return;
                };
                let Some(val) = parse_hex_u32(parts[3]).map(|v| v as u8) else {
                    err(uart, "invalid val hex");
                    return;
                };
                finish(uart, periphs::pmic_rail(ctx, reg, val));
            }
            _ => err(uart, "usage: pmic <read|gpio <pin> <0|1>|wdt <sec|feed>|charger|bqdm|rail <reg_hex> <val_hex>>"),
        },
        "ioe" => match parts.get(1).copied() {
            Some("info") => finish(uart, periphs::ioe_info(ctx)),
            Some("gpio") if parts.len() >= 4 => {
                let pin = parts[2].parse::<u8>().unwrap_or(0);
                let high = parts[3] != "0";
                finish(uart, periphs::ioe_gpio(ctx, pin, high));
            }
            Some("pwm") if parts.len() >= 4 => {
                let ch = parts[2].parse::<u8>().unwrap_or(0);
                let pct = parts[3].parse::<u8>().unwrap_or(0);
                finish(uart, periphs::ioe_pwm(ctx, ch, pct));
            }
            _ => err(uart, "usage: ioe <info|gpio <pin> <0|1>|pwm <ch> <0..100>>"),
        },
        "rtc" => match parts.get(1).copied() {
            Some("read") => finish(uart, periphs::rtc_read(ctx)),
            Some("set") if parts.len() >= 8 => {
                let y = parts[2].parse::<u16>().unwrap_or(2026);
                let mo = parts[3].parse::<u8>().unwrap_or(1);
                let d = parts[4].parse::<u8>().unwrap_or(1);
                let h = parts[5].parse::<u8>().unwrap_or(0);
                let mi = parts[6].parse::<u8>().unwrap_or(0);
                let s = parts[7].parse::<u8>().unwrap_or(0);
                finish(uart, periphs::rtc_set(ctx, y, mo, d, h, mi, s));
            }
            Some("ram") => match parts.get(2).copied() {
                Some("read") => finish(uart, periphs::rtc_ram(ctx, None)),
                Some("write") if parts.len() >= 4 => {
                    if let Some(bytes) = parse_hex_bytes(parts[3]) {
                        finish(uart, periphs::rtc_ram(ctx, Some(&bytes)));
                    } else {
                        err(uart, "invalid hex");
                    }
                }
                _ => err(uart, "usage: rtc ram <read|write <hex>>"),
            },
            Some("alarm") => match parts.get(2).copied() {
                Some("set") if parts.len() >= 5 => {
                    let h = parts[3].parse::<u8>().unwrap_or(0);
                    let m = parts[4].parse::<u8>().unwrap_or(0);
                    finish(uart, periphs::rtc_alarm_set(ctx, h, m));
                }
                Some("status") => finish(uart, periphs::rtc_alarm_status(ctx)),
                Some("clear") => finish(uart, periphs::rtc_alarm_clear(ctx)),
                _ => err(uart, "usage: rtc alarm <set <HH> <MM>|status|clear>"),
            },
            _ => err(uart, "usage: rtc <read|set|ram|alarm>"),
        },
        "imu" if parts.get(1) == Some(&"read") => finish(uart, periphs::imu_read(ctx)),
        "mag" if parts.get(1) == Some(&"read") => finish(uart, periphs::mag_read(ctx)),
        "env" if parts.get(1) == Some(&"read") => finish(uart, periphs::env_read(ctx)),
        "light" if parts.get(1) == Some(&"read") => finish(uart, periphs::light_read(ctx)),
        "adc" if parts.get(1) == Some(&"read") => finish(uart, periphs::adc_read(ctx)),
        "buttons" if parts.get(1) == Some(&"read") => ok(uart, &periphs::buttons_read(ctx)),
        "touch" => match parts.get(1).copied() {
            Some("init") => finish(uart, periphs::touch_init(ctx)),
            Some("read") => finish(uart, periphs::touch_read(ctx)),
            _ => err(uart, "usage: touch <init|read>"),
        },
        "headtouch" if parts.get(1) == Some(&"read") => finish(uart, periphs::headtouch_read(ctx)),
        "display" => match parts.get(1).copied() {
            Some("init") => finish(uart, display::display_init(ctx)),
            Some("pattern") if parts.len() >= 3 => {
                let mode = match parts[2] {
                    "bars" => PatternMode::Bars,
                    "checker" => PatternMode::Checker,
                    "boxes" => PatternMode::Boxes,
                    "fill" => PatternMode::Fill,
                    "testcard" => PatternMode::Testcard,
                    "image" => PatternMode::Image,
                    "photo" => PatternMode::Photo,
                    _ => {
                        err(uart, "unknown pattern (bars|checker|boxes|fill|testcard|image|photo)");
                        return;
                    }
                };
                let r = parts.get(3).and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
                let g = parts.get(4).and_then(|s| s.parse::<u8>().ok()).unwrap_or(180);
                let b = parts.get(5).and_then(|s| s.parse::<u8>().ok()).unwrap_or(255);
                finish(uart, display::display_pattern(ctx, mode, r, g, b));
            }
            Some("text") => {
                let text = trimmed
                    .strip_prefix("display")
                    .map(str::trim_start)
                    .and_then(|rest| rest.strip_prefix("text"))
                    .map(str::trim)
                    .unwrap_or("");
                if text.is_empty() {
                    err(uart, "usage: display text <text>");
                } else {
                    finish(uart, display::display_text(ctx, text));
                }
            }
            Some("upload") => match parts.get(2).copied() {
                Some("begin") if parts.len() >= 5 => {
                    let w = parts[3].parse::<u16>().unwrap_or(0);
                    let h = parts[4].parse::<u16>().unwrap_or(0);
                    finish(uart, display::display_upload_begin(ctx, w, h));
                }
                Some("chunk") if parts.len() >= 4 => {
                    finish(uart, display::display_upload_chunk(ctx, parts[3]));
                }
                Some("show") => finish(uart, display::display_upload_show(ctx)),
                _ => err(uart, "usage: display upload <begin <w> <h>|chunk <b64>|show>"),
            },
            Some("mode") if parts.len() >= 3 => {
                finish(uart, display::display_mode(ctx, parts[2]));
            }
            Some("brightness") if parts.len() >= 3 => {
                let val = parts[2].parse::<u8>().unwrap_or(255);
                finish(uart, display::display_brightness(ctx, val));
            }
            Some("sleep") if parts.len() >= 3 => {
                let sleep = parts[2] != "0";
                finish(uart, display::display_sleep(ctx, sleep));
            }
            Some("dump") => {
                let scale = parts.get(2).and_then(|s| s.parse::<u16>().ok()).unwrap_or(1);
                let res = display::display_dump(ctx, uart, scale);
                finish(uart, res);
            }
            _ => err(uart, "usage: display <init|pattern|mode|brightness|sleep|text|dump>"),
        },
        "audio" => match parts.get(1).copied() {
            Some("tone") if parts.len() >= 4 => {
                let f = parts[2].parse::<u32>().unwrap_or(440);
                let d = parts[3].parse::<u32>().unwrap_or(100);
                finish(uart, audio::audio_tone(ctx, f, d));
            }
            Some("record") if parts.len() >= 3 => {
                let d = parts[2].parse::<u32>().unwrap_or(100);
                finish(uart, audio::audio_record(ctx, d));
            }
            Some("dump") if parts.len() >= 3 => {
                let res = audio::audio_dump(ctx, uart, parts[2]);
                finish(uart, res);
            }
            _ => err(uart, "usage: audio <tone <hz> <ms>|record <ms>|dump <tx|rx>>"),
        },
        "buzzer" if parts.len() >= 3 => {
            let f = parts[1].parse::<u32>().unwrap_or(1000);
            let d = parts[2].parse::<u32>().unwrap_or(100);
            finish(uart, periphs::buzzer_play(ctx, f, d));
        }
        "led" if parts.get(1) == Some(&"set") && parts.len() >= 5 => {
            let r = parts[2].parse::<u8>().unwrap_or(0);
            let g = parts[3].parse::<u8>().unwrap_or(0);
            let b = parts[4].parse::<u8>().unwrap_or(0);
            finish(uart, periphs::led_set(ctx, r, g, b));
        }
        "frontlight" if parts.len() >= 2 => {
            let pct = parts[1].parse::<u8>().unwrap_or(0);
            finish(uart, periphs::frontlight_set(ctx, pct));
        }
        "haptic" if parts.len() >= 2 => {
            let pct = parts[1].parse::<u8>().unwrap_or(0);
            finish(uart, periphs::haptic_set(ctx, pct));
        }
        "latch" if parts.len() >= 3 => {
            let on = parts[2] != "0";
            finish(uart, periphs::latch_set(ctx, parts[1], on));
        }
        "lora" => match parts.get(1).copied() {
            Some("info") => finish(uart, periphs::lora_info(ctx)),
            Some("tx") if parts.len() >= 3 => {
                if let Some(bytes) = parse_hex_bytes(parts[2]) {
                    finish(uart, periphs::lora_tx(ctx, &bytes));
                } else {
                    err(uart, "invalid hex");
                }
            }
            Some("rx") => finish(uart, periphs::lora_rx(ctx)),
            _ => err(uart, "usage: lora <info|tx <hex>|rx>"),
        },
        "nfc" => match parts.get(1).copied() {
            Some("info") => finish(uart, periphs::nfc_info(ctx)),
            Some("poll") => finish(uart, periphs::nfc_poll(ctx)),
            _ => err(uart, "usage: nfc <info|poll>"),
        },
        "ir" => match parts.get(1).copied() {
            Some("tx") if parts.len() >= 4 => {
                let Some(a) = parse_hex_u32(parts[2]).map(|v| v as u8) else {
                    err(uart, "invalid addr hex");
                    return;
                };
                let Some(c) = parse_hex_u32(parts[3]).map(|v| v as u8) else {
                    err(uart, "invalid cmd hex");
                    return;
                };
                finish(uart, periphs::ir_tx(ctx, a, c));
            }
            Some("rx") => finish(uart, periphs::ir_rx(ctx)),
            _ => err(uart, "usage: ir <tx <addr_hex> <cmd_hex>|rx>"),
        },
        "servo" => match parts.get(1).copied() {
            Some("ping") if parts.len() >= 3 => {
                let id = parts[2].parse::<u8>().unwrap_or(1);
                finish(uart, periphs::servo_ping(ctx, id));
            }
            Some("read") if parts.len() >= 3 => {
                let id = parts[2].parse::<u8>().unwrap_or(1);
                finish(uart, periphs::servo_read(ctx, id));
            }
            Some("move") if parts.len() >= 4 => {
                let id = parts[2].parse::<u8>().unwrap_or(1);
                let pos = parts[3].parse::<u16>().unwrap_or(500);
                finish(uart, periphs::servo_move(ctx, id, pos));
            }
            _ => err(uart, "usage: servo <ping|read|move> <id> [pos]"),
        },
        "camera" => match parts.get(1).copied() {
            Some("info") => finish(uart, periphs::camera_info(ctx)),
            Some("capture") => finish(uart, camera::camera_capture(ctx)),
            Some("dump") => {
                let res = camera::camera_dump(ctx, uart);
                finish(uart, res);
            }
            _ => err(uart, "usage: camera <info|capture|dump>"),
        },
        "sd" => match parts.get(1).copied() {
            Some("init") => finish(uart, sd::sd_init(ctx)),
            Some("info") => finish(uart, sd::sd_info(ctx)),
            Some("readblock") if parts.len() >= 3 => {
                let lba = parts[2].parse::<u32>().unwrap_or(0);
                finish(uart, sd::sd_read_block(ctx, lba));
            }
            Some("writeblock") if parts.len() >= 4 => {
                let lba = parts[2].parse::<u32>().unwrap_or(0);
                if let Some(bytes) = parse_hex_bytes(parts[3]) {
                    finish(uart, sd::sd_write_block(ctx, lba, &bytes));
                } else {
                    err(uart, "invalid hex");
                }
            }
            Some("ls") => finish(uart, sd::sd_ls(ctx)),
            Some("read") if parts.len() >= 3 => finish(uart, sd::sd_read_file(ctx, parts[2])),
            Some("write") if parts.len() >= 4 => {
                let text = trimmed
                    .split_once("write ")
                    .and_then(|(_, rest)| rest.split_once(' '))
                    .map(|(_, t)| t)
                    .unwrap_or(parts[3]);
                finish(uart, sd::sd_write_file(ctx, parts[2], text));
            }
            _ => err(uart, "usage: sd <init|info|readblock|writeblock|ls|read|write>"),
        },
        "selftest" => {
            let res = run_selftest(ctx);
            ok(uart, &res);
        }
        _ => err(uart, "unknown command"),
    }
}
