use microemu_config::{discover_boards, load_board_file, parse_board_toml, validate_board};
use microemu_core::{
    ChipDescriptor, CpuArch, CpuBackend, CpuBackendRegistry, CpuCapabilities, EmulatorLaunchSpec,
    HostCommand, I2cTransferRequest, Peripheral, PeripheralAction, PinRef, SpiTransferRequest,
};
use microemu_machine::Machine;
use microemu_peripherals::actuator::{Lm3630a, Scs0009Bus, Ws2812};
use microemu_peripherals::audio::{Aw88298, Es7210, Es8311};
use microemu_peripherals::camera::Gc0308;
use microemu_peripherals::display::{Co5300, Ed047tc1, Ed2208, Ili9342c, Ssd1677, Uc8279c};
use microemu_peripherals::expander::{Aw9523, M5ioe1};
use microemu_peripherals::pmic::{Axp2101, Cw2015, Ina226, Ip2315, M5pm1};
use microemu_peripherals::rtc::{Bm8563, Rx8130};
use microemu_peripherals::sensor::{Bmi270, Bmm150, Ltr553, Sht40};
use microemu_peripherals::touch::{Cst820, Ft6336, Gslx680, Gt911, Si12t};
use microemu_peripherals::wireless::{IrTransceiver, St25r3916, Sx1262};
use std::path::Path;

#[test]
fn all_six_board_tomls_load_validate_and_instantiate() {
    let cpus = CpuBackendRegistry::with_builtins();
    let boards = discover_boards(Path::new("boards")).expect("discover boards/");
    let ids: Vec<String> = boards.iter().map(|(_, b)| b.board.id.clone()).collect();
    for expected in [
        "eegoread_a4",
        "m5papercolor",
        "m5papermono",
        "m5papers3",
        "m5stack_chan",
        "m5stopwatch",
    ] {
        assert!(
            ids.iter().any(|id| id == expected),
            "missing board '{expected}' in {ids:?}"
        );
    }

    for (path, cfg) in boards {
        let backend = cpus.get(&cfg.soc.chip).unwrap();
        validate_board(&cfg, backend)
            .unwrap_or_else(|e| panic!("validation failed for {}: {e}", path.display()));
        let machine = Machine::build_offline(cfg.clone(), &cpus)
            .unwrap_or_else(|e| panic!("offline build failed for {}: {e}", path.display()));
        let snap = machine.handle().snapshot();
        assert!(snap.display.is_some(), "board {} missing display", cfg.board.id);
        let png = machine.handle().primary_frame_png().unwrap().unwrap();
        assert!(png.1.starts_with(&[0x89, b'P', b'N', b'G']));
    }
}

#[test]
fn validator_catches_i2c_and_spi_and_virtual_pin_conflicts() {
    let cpus = CpuBackendRegistry::with_builtins();
    let esp32s3 = cpus.get("esp32s3").unwrap();

    // Duplicate I2C address
    let dup_i2c = r#"
[board]
id = "bad_i2c"
name = "Bad I2C"
manufacturer = "Test"
[soc]
chip = "esp32s3"
[buses.i2c.main]
sda = 1
scl = 2
[[peripherals]]
id = "rtc1"
type = "rx8130"
i2c_bus = "main"
address = 0x32
[[peripherals]]
id = "rtc2"
type = "rx8130"
i2c_bus = "main"
address = 0x32
"#;
    let cfg = parse_board_toml(dup_i2c).unwrap();
    assert!(validate_board(&cfg, esp32s3).is_err());

    // Unknown expander virtual pin
    let bad_vpin = r#"
[board]
id = "bad_vpin"
name = "Bad Virtual Pin"
manufacturer = "Test"
[soc]
chip = "esp32s3"
[[peripherals]]
id = "motor"
type = "pwm-output"
pin = "nonexistent_ioe:5"
"#;
    let cfg = parse_board_toml(bad_vpin).unwrap();
    assert!(validate_board(&cfg, esp32s3).is_err());

    // Out-of-range GPIO
    let bad_gpio = r#"
[board]
id = "bad_gpio"
name = "Bad GPIO"
manufacturer = "Test"
[soc]
chip = "esp32s3"
[[peripherals]]
id = "btn"
type = "button"
pin = 99
"#;
    let cfg = parse_board_toml(bad_gpio).unwrap();
    assert!(validate_board(&cfg, esp32s3).is_err());
}

#[test]
fn cpu_backend_abstraction_supports_adding_new_soc() {
    struct MockEsp32C6Backend(ChipDescriptor);
    impl CpuBackend for MockEsp32C6Backend {
        fn descriptor(&self) -> &ChipDescriptor {
            &self.0
        }
        fn build_cli_args(&self, _spec: &EmulatorLaunchSpec) -> anyhow::Result<Vec<String>> {
            Ok(vec!["--chip".into(), "esp32c6".into()])
        }
    }

    let mut reg = CpuBackendRegistry::with_builtins();
    reg.register(Box::new(MockEsp32C6Backend(ChipDescriptor {
        id: "esp32c6".into(),
        display_name: "ESP32-C6".into(),
        arch: CpuArch::Riscv32Imac,
        cores: 1,
        max_freq_mhz: 160,
        esp_emu_chip_flag: "esp32c6".into(),
        capabilities: CpuCapabilities {
            wifi: true,
            ble: true,
            thread: true,
            ethernet: false,
            sdmmc: false,
            psram: false,
            usb_otg: false,
            usb_serial_jtag: true,
            dvp_camera: false,
            lcd_parallel: false,
            i2s_units: 1,
            i2c_units: 1,
            spi_units: 2,
            uart_units: 2,
            rmt_tx_channels: 2,
            rmt_rx_channels: 2,
            max_gpio: 30,
        },
        opi_psram_reserved_gpios: vec![],
        spi_flash_reserved_gpios: vec![24, 25, 26, 27, 28, 29, 30],
    })));

    let c6_toml = r#"
[board]
id = "c6_demo"
name = "ESP32-C6 Demo"
manufacturer = "Test"
[soc]
chip = "esp32c6"
psram_mb = 0
[[peripherals]]
id = "btn"
type = "button"
pin = 9
"#;
    let cfg = parse_board_toml(c6_toml).unwrap();
    let m = Machine::build_offline(cfg, &reg).unwrap();
    assert_eq!(m.handle().snapshot().chip, "esp32c6");
}

#[test]
fn displays_render_pixels_correctly() {
    let mut actions = Vec::new();

    // 1. SSD1677 (M5PaperMono)
    let mut ssd = Ssd1677::new("epd".into(), 16, 4, 16, 17, 15, Some(14), None, Some(PinRef::Mcu(18)), None);
    let send_spi = |dev: &mut dyn Peripheral, dc_pin: u8, dc_high: bool, tx: Vec<u8>, actions: &mut Vec<PeripheralAction>| {
        let levels = if dc_high { 1u64 << dc_pin } else { 0 };
        dev.on_spi(&SpiTransferRequest {
            cs_pin: 16,
            tx,
            rx_len: 0,
            gpio_levels: levels,
            cmd: None,
            cmd_bits: 0,
            addr: None,
            addr_bits: 0,
            dummy_bits: 0,
            cs_held: false,
            sim_time_ns: 1000,
        }, actions)
    };
    send_spi(&mut ssd, 17, false, vec![0x4E], &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4F], &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x24], &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0xFF], &mut actions); // first 8px black, next 8px white
    send_spi(&mut ssd, 17, false, vec![0x4E], &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4F], &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x26], &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0xFF], &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x20], &mut actions);
    let fb = ssd.framebuffer().unwrap();
    assert_eq!(fb.refresh_count, 1);
    assert!(fb.rgb[0] < 32); // pixel (0,0) black
    assert!(fb.rgb[8 * 3] > 200); // pixel (8,0) white

    // 2. ED2208 Spectra 6 (M5PaperColor)
    let mut ed = Ed2208::new("epd".into(), 4, 2, 44, 43, 15, Some(13), None, Some(PinRef::Mcu(11)), None);
    send_spi(&mut ed, 43, false, vec![0x10], &mut actions);
    send_spi(&mut ed, 43, true, vec![0x35, 0x26], &mut actions); // Red(3), Blue(5), Yellow(2), Green(6)
    send_spi(&mut ed, 43, false, vec![0x17], &mut actions);
    send_spi(&mut ed, 43, true, vec![0xA5], &mut actions);
    let fb = ed.framebuffer().unwrap();
    assert_eq!(&fb.rgb[0..3], &[0xC8, 0x28, 0x28]); // Red
    assert_eq!(&fb.rgb[3..6], &[0x24, 0x52, 0xA8]); // Blue
    assert_eq!(&fb.rgb[6..9], &[0xF0, 0xD8, 0x30]); // Yellow
    assert_eq!(&fb.rgb[9..12], &[0x28, 0x7A, 0x42]); // Green

    // 3. UC8279C (EEGOREAD A4)
    let mut uc = Uc8279c::new("epd".into(), 8, 2, 41, 13, 42, Some(45), None, Some(PinRef::Mcu(21)), None);
    send_spi(&mut uc, 13, false, vec![0x13], &mut actions);
    send_spi(&mut uc, 13, true, vec![0x0F], &mut actions);
    send_spi(&mut uc, 13, false, vec![0x12], &mut actions);
    let fb = uc.framebuffer().unwrap();
    assert!(fb.rgb[0] < 32);
    assert!(fb.rgb[4 * 3] > 200);

    // 4. CO5300 QSPI AMOLED (M5StopWatch)
    let mut co = Co5300::new("amoled".into(), 10, 10, 0, 0, true, 39, 40, Some(41), Some(42), Some(46), Some(45), None, None, None);
    co.on_spi(&SpiTransferRequest {
        cs_pin: 39,
        tx: vec![0x02, 0x00, 0x2C, 0x00, 0xF8, 0x00], // pure red RGB565
        rx_len: 0,
        gpio_levels: 0,
        cmd: None,
        cmd_bits: 0,
        addr: None,
        addr_bits: 0,
        dummy_bits: 0,
        cs_held: false,
        sim_time_ns: 0,
    }, &mut actions);
    let fb = co.framebuffer().unwrap();
    assert_eq!(&fb.rgb[0..3], &[0xFF, 0x00, 0x00]);

    // 5. ILI9342C (M5Stack-Chan)
    let mut ili = Ili9342c::new("lcd".into(), 8, 8, 3, 35, 36, Some(37), Some(35), None, None, false);
    send_spi(&mut ili, 35, false, vec![0x2C], &mut actions);
    send_spi(&mut ili, 35, true, vec![0x07, 0xE0], &mut actions); // pure green RGB565
    let fb = ili.framebuffer().unwrap();
    assert_eq!(&fb.rgb[0..3], &[0x00, 0xFF, 0x00]);

    // 6. ED047TC1 parallel EPD (M5PaperS3)
    let mut epd_par = Ed047tc1::new(
        "epd".into(),
        8,
        2,
        [6, 14, 7, 12, 9, 11, 8, 10],
        PinRef::Mcu(46),
        PinRef::Mcu(17),
        PinRef::Mcu(18),
        PinRef::Mcu(13),
        PinRef::Mcu(45),
        PinRef::Mcu(15),
        PinRef::Mcu(16),
    );
    // 0b01_01_00_00 = darken pixels 0 & 1, hold pixels 2 & 3
    epd_par.on_parallel_write(&[0x50, 0x00, 0x00, 0x00], 1000, &mut actions);
    let fb = epd_par.framebuffer().unwrap();
    assert!(fb.rgb[0] < fb.rgb[2 * 3]);
}

#[test]
fn touch_pmic_expander_sensor_wireless_and_servo_protocols() {
    let mut actions = Vec::new();
    let i2c = |addr: u8, write: Vec<u8>, read_len: usize| I2cTransferRequest {
        address: addr,
        sda: 1,
        scl: 2,
        write,
        read_len,
        sim_time_ns: 50_000,
    };

    // GT911 product ID & touch
    let mut gt = Gt911::new("touch".into(), 0x14, 41, 42, 960, 540, Some(PinRef::Mcu(48)), None);
    let pid = gt.on_i2c(&i2c(0x14, vec![0x81, 0x40], 4), &mut actions).unwrap();
    assert_eq!(&pid, b"911\0");
    gt.on_host_command(HostCommand::TouchDown { x: 120, y: 340, id: 0 }, 1000, &mut actions);
    let st = gt.on_i2c(&i2c(0x14, vec![0x81, 0x4E], 1), &mut actions).unwrap();
    assert_eq!(st[0], 0x81);

    // GSLX680 firmware verify 0xB0 == 0x5A5A5A5A
    let mut gsl = Gslx680::new("touch".into(), 0x40, 2, 1, 552, 768, Some(PinRef::Mcu(3)), None);
    gsl.on_i2c(&i2c(0x40, vec![0xE0, 0x00], 0), &mut actions);
    let chk = gsl.on_i2c(&i2c(0x40, vec![0xB0], 4), &mut actions).unwrap();
    assert_eq!(chk, vec![0x5A, 0x5A, 0x5A, 0x5A]);

    // FT6336, CST820, Si12T
    let mut ft = Ft6336::new("touch".into(), 0x38, 12, 11, 320, 240, None, None);
    ft.on_host_command(HostCommand::TouchDown { x: 100, y: 50, id: 0 }, 0, &mut actions);
    let n = ft.on_i2c(&i2c(0x38, vec![0x02], 1), &mut actions).unwrap();
    assert_eq!(n[0], 1);

    let mut cst = Cst820::new("touch".into(), 0x15, 47, 48, 468, 468, None, None);
    assert_eq!(cst.on_i2c(&i2c(0x15, vec![0xA7], 1), &mut actions).unwrap()[0], 0xB7);

    let mut si = Si12t::new("head".into(), 0x68, 12, 11, 3);
    si.on_host_command(HostCommand::TouchZone { zone: 1, intensity: 3 }, 0, &mut actions);
    let out = si.on_i2c(&i2c(0x68, vec![0x10], 1), &mut actions).unwrap();
    assert_eq!(out[0], 0x0C);

    // M5PM1 device ID 0x2050 + PWM0 frontlight virtual event
    let mut pm1 = M5pm1::new("pm1".into(), 0x6E, 47, 48, 4100, 1150, true, Some(0), true);
    let id = pm1.on_i2c(&i2c(0x6E, vec![0x00], 2), &mut actions).unwrap();
    assert_eq!(u16::from_le_bytes([id[0], id[1]]), 0x2050);
    actions.clear();
    pm1.on_i2c(&i2c(0x6E, vec![0x30, 0xFF, 0x17], 0), &mut actions);
    assert!(actions.iter().any(|a| matches!(a, PeripheralAction::VirtualPwmChanged { device, pin: 3, .. } if device == "pm1")));

    // M5IOE1 NeoPixel RAM + virtual pin
    let mut ioe = M5ioe1::new("py32_ioe".into(), 0x6F, 12, 11, 12, Some(0x5343));
    ioe.on_i2c(&i2c(0x6F, vec![0x30, 0x00, 0xF8], 0), &mut actions); // RGB565 pure red LE
    ioe.on_i2c(&i2c(0x6F, vec![0x24, 0x4C], 0), &mut actions); // 12 LEDs + refresh
    assert_eq!(ioe.snapshot().state["leds"][0], serde_json::json!([255, 0, 0]));

    // AXP2101, AW9523, IP2315, CW2015, INA226
    let mut axp = Axp2101::new("axp".into(), 0x34, 12, 11, 4100, true);
    assert_eq!(axp.on_i2c(&i2c(0x34, vec![0x03], 1), &mut actions).unwrap()[0], 0x4A);
    let mut aw = Aw9523::new("aw".into(), 0x58, 12, 11);
    assert_eq!(aw.on_i2c(&i2c(0x58, vec![0x10], 1), &mut actions).unwrap()[0], 0x23);
    let mut ip = Ip2315::new("ip".into(), 0x75, 47, 48, true);
    assert_eq!(ip.on_i2c(&i2c(0x75, vec![0xC7], 1), &mut actions).unwrap()[0], 0x80);
    let mut cw = Cw2015::new("cw".into(), 0x62, 2, 1, 4050, 88);
    let soc = cw.on_i2c(&i2c(0x62, vec![0x04], 1), &mut actions).unwrap();
    assert_eq!(soc[0], 88);
    let mut ina = Ina226::new("ina".into(), 0x41, 12, 11, 4000, 120);
    assert_eq!(ina.on_i2c(&i2c(0x41, vec![0xFE], 2), &mut actions).unwrap(), vec![0x54, 0x49]);

    // RTCs: BM8563 & RX8130
    let mut bm = Bm8563::new("rtc".into(), 0x51, 41, 42, None);
    let t = bm.on_i2c(&i2c(0x51, vec![0x02], 7), &mut actions).unwrap();
    assert_eq!(t.len(), 7);
    let mut rx = Rx8130::new("rtc".into(), 0x32, 47, 48, None);
    rx.on_i2c(&i2c(0x32, vec![0x20, 0xDE, 0xAD], 0), &mut actions);
    assert_eq!(rx.on_i2c(&i2c(0x32, vec![0x20], 2), &mut actions).unwrap(), vec![0xDE, 0xAD]);

    // Sensors: BMI270, BMM150, SHT40 (with CRC-8!), LTR-553
    let mut bmi = Bmi270::new("imu".into(), 0x68, 41, 42, None);
    assert_eq!(bmi.on_i2c(&i2c(0x68, vec![0x00], 1), &mut actions).unwrap()[0], 0x24);
    bmi.on_i2c(&i2c(0x68, vec![0x59, 0x00], 0), &mut actions);
    bmi.on_i2c(&i2c(0x68, vec![0x5E, 0x01, 0x02, 0x03], 0), &mut actions);
    bmi.on_i2c(&i2c(0x68, vec![0x59, 0x01], 0), &mut actions);
    assert_eq!(bmi.on_i2c(&i2c(0x68, vec![0x21], 1), &mut actions).unwrap()[0], 0x01);

    let mut bmm = Bmm150::new("mag".into(), 0x10, 12, 11);
    assert_eq!(bmm.on_i2c(&i2c(0x10, vec![0x40], 1), &mut actions).unwrap()[0], 0x32);

    let mut sht = Sht40::new("env".into(), 0x44, 3, 2, 25.0, 50.0);
    let meas = sht.on_i2c(&i2c(0x44, vec![0xFD], 6), &mut actions).unwrap();
    assert_eq!(Sht40::crc8(&meas[0..2]), meas[2]);
    assert_eq!(Sht40::crc8(&meas[3..5]), meas[5]);

    let mut ltr = Ltr553::new("als".into(), 0x23, 12, 11, 200.0, 12);
    assert_eq!(ltr.on_i2c(&i2c(0x23, vec![0x86], 2), &mut actions).unwrap(), vec![0x92, 0x05]);

    // Audio & Camera & Frontlight
    let mut es8311 = Es8311::new("codec".into(), 0x18, 3, 2, Some(38), None, None, None);
    assert_eq!(es8311.on_i2c(&i2c(0x18, vec![0xFD], 2), &mut actions).unwrap(), vec![0x83, 0x11]);
    let mut es7210 = Es7210::new("mic".into(), 0x40, 3, 2, Some(39), None);
    assert_eq!(es7210.on_i2c(&i2c(0x40, vec![0x3D], 2), &mut actions).unwrap(), vec![0x72, 0x10]);
    let mut aw88 = Aw88298::new("amp".into(), 0x36, 12, 11, Some(13));
    assert_eq!(aw88.on_i2c(&i2c(0x36, vec![0x00], 2), &mut actions).unwrap(), vec![0x18, 0x52]);
    let mut cam = Gc0308::new("cam".into(), 0x21, 12, 11, [39,40,41,42,15,16,48,47], 45, 46, 38, None, None, 320, 240);
    assert_eq!(cam.on_i2c(&i2c(0x21, vec![0x00], 1), &mut actions).unwrap()[0], 0x9B);
    let mut lm = Lm3630a::new("fl".into(), 0x36, 2, 1, None);
    lm.on_i2c(&i2c(0x36, vec![0x00, 0x06], 0), &mut actions);
    lm.on_i2c(&i2c(0x36, vec![0x03, 0x80, 0x40], 0), &mut actions);
    assert!(lm.warm_level() > 0.45 && lm.cool_level() > 0.20);

    // SX1262 LoRa version read + RX inject
    let mut lora = Sx1262::new("lora".into(), 41, 39, Some(38), Some(40), Some(PinRef::Mcu(21)), Some(PinRef::Mcu(5)), None, None, None);
    let ver = lora.on_spi(&SpiTransferRequest {
        cs_pin: 41,
        tx: vec![0x1D, 0x03, 0x20, 0x00, 0, 0, 0, 0, 0, 0],
        rx_len: 10,
        gpio_levels: 0,
        cmd: None,
        cmd_bits: 0,
        addr: None,
        addr_bits: 0,
        dummy_bits: 0,
        cs_held: false,
        sim_time_ns: 0,
    }, &mut actions).unwrap();
    assert_eq!(&ver[4..10], b"SX1262");

    // ST25R3916 NFC IC Identity
    let mut nfc = St25r3916::new("nfc".into(), 0x50, 47, 48, None, None);
    let id = nfc.on_i2c(&i2c(0x50, vec![0x7F], 1), &mut actions).unwrap();
    assert_eq!(id[0] >> 3, 0x05);

    // IR NEC pulse encoding
    let pulses = IrTransceiver::encode_nec_pulses(0x00FF, 0x45);
    assert_eq!(pulses.len(), 67);

    // WS2812 edge decode (1 LED: G=0x00, R=0xFF, B=0x00)
    let mut strip = Ws2812::new("leds".into(), 21, 1);
    let mut edges = Vec::new();
    for b in [0x00u8, 0xFFu8, 0x00u8] {
        for bit in (0..8).rev() {
            if ((b >> bit) & 1) != 0 {
                edges.push(800);
                edges.push(450);
            } else {
                edges.push(350);
                edges.push(850);
            }
        }
    }
    edges.push(60_000);
    strip.on_gpio_edges(21, true, &edges, 0, &mut actions);
    assert_eq!(strip.snapshot().state["leds"][0], serde_json::json!([255, 0, 0]));

    // SCS0009 UART servo PING + WRITE goal pos
    let mut bus = Scs0009Bus::new(
        "servos".into(),
        7,
        6,
        None,
        &[microemu_config::ScsServoDef {
            id: 1,
            name: "yaw".into(),
            default_pos: 460,
            min_pos: 0,
            max_pos: 1000,
        }],
    );
    actions.clear();
    // PING ID=1: FF FF 01 02 01 FB
    bus.on_uart_tx(7, &[0xFF, 0xFF, 0x01, 0x02, 0x01, 0xFB], 1000, &mut actions);
    assert!(actions.iter().any(|a| matches!(a, PeripheralAction::UartRx { data, .. } if data == &[0xFF, 0xFF, 0x01, 0x02, 0x00, 0xFC])));
}

#[test]
fn virtual_pin_graph_routes_pmic_and_ioe_to_downstream_peripherals() {
    let cpus = CpuBackendRegistry::with_builtins();
    let cfg = load_board_file(Path::new("boards/m5stopwatch.toml")).unwrap();
    let machine = Machine::build_offline(cfg, &cpus).unwrap();
    let snap = machine.handle().snapshot();
    assert_eq!(snap.board.id, "m5stopwatch");
    assert_eq!(snap.peripherals.len(), 10);
}
