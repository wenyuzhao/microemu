use microemu_config::{discover_boards, load_board_file, parse_board_toml, validate_board};
use microemu_core::{
    ChipDescriptor, CpuArch, CpuBackend, CpuBackendRegistry, CpuCapabilities, EmulatorLaunchSpec,
    HostCommand, I2cTransferRequest, Peripheral, PeripheralAction, PinRef, SpiTransferRequest,
};
use microemu_machine::Machine;
use microemu_peripherals::actuator::{Lm3630a, Scs0009Bus, Ws2812};
use microemu_peripherals::audio::{Aw88298, Es7210, Es8311, PdmMic};
use microemu_peripherals::camera::Gc0308;
use microemu_peripherals::display::{Co5300, Ed047tc1, Ed2208, Ili9342c, Ssd1677, Uc8279c};
use microemu_peripherals::expander::{Aw9523, M5ioe1};
use microemu_peripherals::pmic::{Axp2101, Bq27220, Cw2015, Ina226, Ip2315, M5pm1};
use microemu_peripherals::rtc::{Bm8563, Rx8130};
use microemu_peripherals::sensor::{Bmi270, Bmm150, Lsm6ds3, Ltr553, Sht40};
use microemu_peripherals::touch::{Cst820, Ft6336, Gslx680, Gt911, Si12t};
use microemu_peripherals::wireless::{IrTransceiver, St25r3916, Sx1262};
use std::path::Path;

#[test]
fn all_board_tomls_load_validate_and_instantiate() {
    let cpus = CpuBackendRegistry::with_builtins();
    let boards = discover_boards(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards"))
        .expect("discover boards/");
    let ids: Vec<String> = boards.iter().map(|(_, b)| b.board.id.clone()).collect();
    for expected in [
        "eegoread-a4",
        "m5-papercolor",
        "m5-papermono",
        "m5-papers3",
        "m5-stackchan",
        "m5-stopwatch",
        "seeed-sticky",
    ] {
        assert!(
            ids.iter().any(|id| id == expected),
            "missing board '{expected}' in {ids:?}"
        );
    }

    for (path, cfg) in boards {
        let url = cfg
            .board
            .url
            .as_deref()
            .unwrap_or_else(|| panic!("board {} is missing official docs url", cfg.board.id));
        assert!(
            url.starts_with("https://"),
            "board {} has invalid docs url: {url}",
            cfg.board.id
        );
        let backend = cpus.get(&cfg.soc.chip).unwrap();
        validate_board(&cfg, backend)
            .unwrap_or_else(|e| panic!("validation failed for {}: {e}", path.display()));
        let machine = Machine::build_offline(cfg.clone(), &cpus)
            .unwrap_or_else(|e| panic!("offline build failed for {}: {e}", path.display()));
        let snap = machine.handle().snapshot();
        assert!(
            snap.display.is_some(),
            "board {} missing display",
            cfg.board.id
        );
        let png = machine.handle().primary_frame_png().unwrap().unwrap();
        assert!(png.1.starts_with(&[0x89, b'P', b'N', b'G']));
        if cfg.board.id == "seeed-sticky" {
            let disp = snap.display.unwrap();
            assert_eq!(disp.width, 800);
            assert_eq!(disp.height, 480);
            let w = u32::from_be_bytes([png.1[16], png.1[17], png.1[18], png.1[19]]);
            let h = u32::from_be_bytes([png.1[20], png.1[21], png.1[22], png.1[23]]);
            assert_eq!((w, h), (800, 480));
        }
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
fn displays_render_with_real_hardware_timing() {
    let mut actions = Vec::new();
    let send_spi = |dev: &mut dyn Peripheral,
                    dc_pin: u8,
                    dc_high: bool,
                    tx: Vec<u8>,
                    sim_time_ns: u64,
                    actions: &mut Vec<PeripheralAction>| {
        let levels = if dc_high { 1u64 << dc_pin } else { 0 };
        dev.on_spi(
            &SpiTransferRequest {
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
                sim_time_ns,
            },
            actions,
        )
    };

    // 1. SSD1677 (M5PaperMono): real 1200 ms OTP refresh + BUSY pin high until complete
    let mut ssd = Ssd1677::new(
        "epd".into(),
        16,
        4,
        16,
        17,
        15,
        Some(14),
        None,
        Some(PinRef::Mcu(18)),
        None,
    );
    send_spi(&mut ssd, 17, false, vec![0x4E], 1000, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 1000, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4F], 1000, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 1000, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x24], 1000, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0xFF], 1000, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4E], 1000, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 1000, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4F], 1000, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 1000, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x26], 1000, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0xFF], 1000, &mut actions);
    actions.clear();
    send_spi(&mut ssd, 17, false, vec![0x20], 1_000_000, &mut actions);
    assert!(
        ssd.framebuffer().unwrap().busy,
        "SSD1677 should be BUSY right after 0x20"
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        PeripheralAction::DriveGpio {
            pin: 18,
            high: true,
            at_ns: 1_000_000
        }
    )));
    assert!(actions.iter().any(|a| matches!(a, PeripheralAction::DriveGpio { pin: 18, high: false, at_ns } if *at_ns >= 1_201_000_000)));
    // Mid-refresh at +500 ms: still busy and progressing
    ssd.tick(501_000_000, &mut actions);
    assert!(ssd.framebuffer().unwrap().busy);
    assert!(ssd.framebuffer().unwrap().refresh_progress > 0.3);
    // Settled at +1250 ms: BUSY complete and final pixels rendered
    ssd.tick(1_250_000_000, &mut actions);
    let fb = ssd.framebuffer().unwrap();
    assert!(!fb.busy);
    assert_eq!(fb.refresh_count, 1);
    assert!(fb.rgb[0] < 32); // pixel (0,0) black
    assert!(fb.rgb[8 * 3] > 200); // pixel (8,0) white

    // 2. ED2208 Spectra 6 (M5PaperColor): real 15,000 ms 6-color refresh + BUSY_N active-LOW
    let mut ed = Ed2208::new(
        "epd".into(),
        4,
        2,
        44,
        43,
        15,
        Some(13),
        None,
        Some(PinRef::Mcu(11)),
        None,
    );
    send_spi(&mut ed, 43, false, vec![0x10], 1_000_000, &mut actions);
    send_spi(&mut ed, 43, true, vec![0x35, 0x26], 1_000_000, &mut actions); // Red(3), Blue(5), Yellow(2), Green(6)
    actions.clear();
    send_spi(&mut ed, 43, false, vec![0x17], 1_000_000, &mut actions);
    send_spi(&mut ed, 43, true, vec![0xA5], 1_000_000, &mut actions);
    assert!(
        ed.framebuffer().unwrap().busy,
        "Spectra 6 must be BUSY during 15s refresh"
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        PeripheralAction::DriveGpio {
            pin: 11,
            high: false,
            at_ns: 1_000_000
        }
    )));
    assert!(actions.iter().any(|a| matches!(a, PeripheralAction::DriveGpio { pin: 11, high: true, at_ns } if *at_ns == 15_301_000_000)));
    // Still busy at +5 s
    ed.tick(5_001_000_000, &mut actions);
    assert!(ed.framebuffer().unwrap().busy);
    // Settled at +15.4 s (200ms PON + 15000ms DRF + 100ms POF)
    ed.tick(15_400_000_000, &mut actions);
    let fb = ed.framebuffer().unwrap();
    assert!(!fb.busy);
    assert_eq!(fb.last_refresh_duration_ns, 15_300_000_000);
    assert_eq!(&fb.rgb[0..3], &[0xC8, 0x28, 0x28]); // Red
    assert_eq!(&fb.rgb[3..6], &[0x24, 0x52, 0xA8]); // Blue
    assert_eq!(&fb.rgb[6..9], &[0xF0, 0xD8, 0x30]); // Yellow
    assert_eq!(&fb.rgb[9..12], &[0x28, 0x7A, 0x42]); // Green

    // 3. UC8279C (EEGOREAD A4): real 1400 ms refresh + BUSY_N active-LOW
    let mut uc = Uc8279c::new(
        "epd".into(),
        8,
        2,
        41,
        13,
        42,
        Some(45),
        None,
        Some(PinRef::Mcu(21)),
        None,
    );
    send_spi(&mut uc, 13, false, vec![0x13], 1_000_000, &mut actions);
    send_spi(&mut uc, 13, true, vec![0x0F], 1_000_000, &mut actions);
    send_spi(&mut uc, 13, false, vec![0x12], 1_000_000, &mut actions);
    assert!(uc.framebuffer().unwrap().busy);
    uc.tick(1_500_000_000, &mut actions);
    let fb = uc.framebuffer().unwrap();
    assert!(!fb.busy);
    assert!(fb.rgb[0] < 32);
    assert!(fb.rgb[4 * 3] > 200);

    // 4. CO5300 QSPI AMOLED (M5StopWatch): real 60 Hz double-buffered scanout + TE pulse
    let mut co = Co5300::new(
        "amoled".into(),
        10,
        10,
        0,
        0,
        true,
        39,
        40,
        Some(41),
        Some(42),
        Some(46),
        Some(45),
        Some(PinRef::Mcu(38)),
        None,
        None,
    );
    co.on_spi(
        &SpiTransferRequest {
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
            sim_time_ns: 1_000_000,
        },
        &mut actions,
    );
    // Before first 60 Hz VSYNC, GRAM write has not scanned out yet
    assert_eq!(&co.framebuffer().unwrap().rgb[0..3], &[0x00, 0x00, 0x00]);
    actions.clear();
    co.tick(16_666_667, &mut actions);
    assert!(actions.iter().any(|a| matches!(
        a,
        PeripheralAction::DriveGpio {
            pin: 38,
            high: true,
            ..
        }
    )));
    assert_eq!(&co.framebuffer().unwrap().rgb[0..3], &[0xFF, 0x00, 0x00]);
    // Submit second frame (blue) and scanout at next 60 Hz VSYNC -> ~60 FPS
    co.on_spi(
        &SpiTransferRequest {
            cs_pin: 39,
            tx: vec![0x02, 0x00, 0x2C, 0x00, 0x00, 0x1F],
            rx_len: 0,
            gpio_levels: 0,
            cmd: None,
            cmd_bits: 0,
            addr: None,
            addr_bits: 0,
            dummy_bits: 0,
            cs_held: false,
            sim_time_ns: 20_000_000,
        },
        &mut actions,
    );
    co.tick(33_333_334, &mut actions);
    assert_eq!(&co.framebuffer().unwrap().rgb[0..3], &[0x00, 0x00, 0xFF]);
    assert!((co.framebuffer().unwrap().measured_fps - 60.0).abs() < 2.0);

    // 5. ILI9342C (M5Stack-Chan): real 60 Hz double-buffered scanout
    let mut ili = Ili9342c::new(
        "lcd".into(),
        8,
        8,
        3,
        35,
        36,
        Some(37),
        Some(35),
        None,
        None,
        false,
    );
    send_spi(&mut ili, 35, false, vec![0x2C], 1_000_000, &mut actions);
    send_spi(
        &mut ili,
        35,
        true,
        vec![0x07, 0xE0],
        1_000_000,
        &mut actions,
    ); // pure green RGB565
    ili.tick(16_666_667, &mut actions);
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
    epd_par.on_parallel_write(&[0x50, 0x00, 0x00, 0x00], 1000, &mut actions);
    let fb = epd_par.framebuffer().unwrap();
    assert!(fb.rgb[0] < fb.rgb[2 * 3]);
}

#[test]
fn touch_pmic_expander_sensor_wireless_and_servo_real_timing() {
    let mut actions = Vec::new();
    let i2c_at = |addr: u8, write: Vec<u8>, read_len: usize, sim_time_ns: u64| I2cTransferRequest {
        address: addr,
        sda: 1,
        scl: 2,
        write,
        read_len,
        sim_time_ns,
    };

    // GT911 product ID & touch
    let mut gt = Gt911::new(
        "touch".into(),
        0x14,
        41,
        42,
        960,
        540,
        Some(PinRef::Mcu(48)),
        None,
    );
    let pid = gt
        .on_i2c(&i2c_at(0x14, vec![0x81, 0x40], 4, 50_000), &mut actions)
        .unwrap();
    assert_eq!(&pid, b"911\0");
    gt.on_host_command(
        HostCommand::TouchDown {
            x: 120,
            y: 340,
            id: 0,
        },
        1000,
        &mut actions,
    );
    let st = gt
        .on_i2c(&i2c_at(0x14, vec![0x81, 0x4E], 1, 50_000), &mut actions)
        .unwrap();
    assert_eq!(st[0], 0x81);

    // GSLX680: real 20 ms DSP firmware boot delay before 0xB0 == 0x5A5A5A5A
    let mut gsl = Gslx680::new(
        "touch".into(),
        0x40,
        2,
        1,
        552,
        768,
        Some(PinRef::Mcu(3)),
        None,
    );
    gsl.on_i2c(&i2c_at(0x40, vec![0xE0, 0x00], 0, 1_000_000), &mut actions);
    // At +1 ms DSP is still booting
    let early = gsl
        .on_i2c(&i2c_at(0x40, vec![0xB0], 4, 2_000_000), &mut actions)
        .unwrap();
    assert_eq!(early, vec![0x00, 0x00, 0x00, 0x00]);
    // At +25 ms DSP is booted and reports 0x5A5A5A5A
    let chk = gsl
        .on_i2c(&i2c_at(0x40, vec![0xB0], 4, 26_000_000), &mut actions)
        .unwrap();
    assert_eq!(chk, vec![0x5A, 0x5A, 0x5A, 0x5A]);

    // FT6336, CST820, Si12T
    let mut ft = Ft6336::new("touch".into(), 0x38, 12, 11, 320, 240, None, None);
    ft.on_host_command(
        HostCommand::TouchDown {
            x: 100,
            y: 50,
            id: 0,
        },
        0,
        &mut actions,
    );
    let n = ft
        .on_i2c(&i2c_at(0x38, vec![0x02], 1, 50_000), &mut actions)
        .unwrap();
    assert_eq!(n[0], 1);

    let mut cst = Cst820::new("touch".into(), 0x15, 47, 48, 468, 468, None, None);
    assert_eq!(
        cst.on_i2c(&i2c_at(0x15, vec![0xA7], 1, 50_000), &mut actions)
            .unwrap()[0],
        0xB7
    );

    let mut si = Si12t::new("head".into(), 0x68, 12, 11, 3);
    si.on_host_command(
        HostCommand::TouchZone {
            zone: 1,
            intensity: 3,
        },
        0,
        &mut actions,
    );
    let out = si
        .on_i2c(&i2c_at(0x68, vec![0x10], 1, 50_000), &mut actions)
        .unwrap();
    assert_eq!(out[0], 0x0C);

    // M5PM1: device ID 0x2050 + PWM0 frontlight + real 100 us ADC busy + 1 Hz WDT countdown
    let mut pm1 = M5pm1::new("pm1".into(), 0x6E, 47, 48, 4100, 1150, true, Some(0), true);
    let id = pm1
        .on_i2c(&i2c_at(0x6E, vec![0x00], 2, 50_000), &mut actions)
        .unwrap();
    assert_eq!(u16::from_le_bytes([id[0], id[1]]), 0x2050);
    actions.clear();
    pm1.on_i2c(
        &i2c_at(0x6E, vec![0x30, 0xFF, 0x17], 0, 50_000),
        &mut actions,
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        PeripheralAction::VirtualPwmChanged { device, pin: 3, .. } if device == "pm1"
    )));
    // Trigger ADC conversion at 1_000_000 ns -> busy bit 0x80 set at +50 us, cleared at +150 us
    pm1.on_i2c(&i2c_at(0x6E, vec![0x2A, 0x01], 0, 1_000_000), &mut actions);
    let adc_busy = pm1
        .on_i2c(&i2c_at(0x6E, vec![0x2A], 1, 1_050_000), &mut actions)
        .unwrap()[0];
    assert_ne!(adc_busy & 0x80, 0);
    let adc_done = pm1
        .on_i2c(&i2c_at(0x6E, vec![0x2A], 1, 1_150_000), &mut actions)
        .unwrap()[0];
    assert_eq!(adc_done & 0x80, 0);
    // Arm 2-second watchdog -> expires after 2 simulated seconds
    pm1.on_i2c(&i2c_at(0x6E, vec![0x0A, 2], 0, 2_000_000_000), &mut actions);
    actions.clear();
    pm1.tick(4_000_000_000, &mut actions);
    assert_eq!(pm1.snapshot().state["wdt_cnt_s"], 0);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, PeripheralAction::Log { .. }))
    );

    // M5IOE1 NeoPixel RAM + virtual pin
    let mut ioe = M5ioe1::new("py32_ioe".into(), 0x6F, 12, 11, 12, Some(0x5343));
    ioe.on_i2c(
        &i2c_at(0x6F, vec![0x30, 0x00, 0xF8], 0, 50_000),
        &mut actions,
    );
    ioe.on_i2c(&i2c_at(0x6F, vec![0x24, 0x4C], 0, 50_000), &mut actions);
    assert_eq!(
        ioe.snapshot().state["leds"][0],
        serde_json::json!([255, 0, 0])
    );

    // AXP2101, AW9523, IP2315, CW2015, INA226
    let mut axp = Axp2101::new("axp".into(), 0x34, 12, 11, 4100, true);
    assert_eq!(
        axp.on_i2c(&i2c_at(0x34, vec![0x03], 1, 50_000), &mut actions)
            .unwrap()[0],
        0x4A
    );
    let mut aw = Aw9523::new("aw".into(), 0x58, 12, 11);
    assert_eq!(
        aw.on_i2c(&i2c_at(0x58, vec![0x10], 1, 50_000), &mut actions)
            .unwrap()[0],
        0x23
    );
    let mut ip = Ip2315::new("ip".into(), 0x75, 47, 48, true);
    assert_eq!(
        ip.on_i2c(&i2c_at(0x75, vec![0xC7], 1, 50_000), &mut actions)
            .unwrap()[0],
        0x80
    );
    let mut cw = Cw2015::new("cw".into(), 0x62, 2, 1, 4050, 88);
    let soc = cw
        .on_i2c(&i2c_at(0x62, vec![0x04], 1, 50_000), &mut actions)
        .unwrap();
    assert_eq!(soc[0], 88);
    let mut ina = Ina226::new("ina".into(), 0x41, 12, 11, 4000, 120);
    assert_eq!(
        ina.on_i2c(&i2c_at(0x41, vec![0xFE], 2, 50_000), &mut actions)
            .unwrap(),
        vec![0x54, 0x49]
    );

    // RTCs: BM8563 & RX8130 strictly track sim_time_ns
    let mut bm = Bm8563::new("rtc".into(), 0x51, 41, 42, None);
    // Set time to 00:00:10 at sim_time_ns = 1_000_000_000
    bm.on_i2c(
        &i2c_at(
            0x51,
            vec![0x02, 0x10, 0x00, 0x00, 0x01, 0x01, 0x01, 0x26],
            0,
            1_000_000_000,
        ),
        &mut actions,
    );
    let t5 = bm
        .on_i2c(&i2c_at(0x51, vec![0x02], 7, 6_000_000_000), &mut actions)
        .unwrap();
    assert_eq!(
        t5[0] & 0x7F,
        0x15,
        "BM8563 should advance exactly +5s in sim_time_ns"
    );

    let mut rx = Rx8130::new("rtc".into(), 0x32, 47, 48, None);
    rx.on_i2c(
        &i2c_at(0x32, vec![0x20, 0xDE, 0xAD], 0, 50_000),
        &mut actions,
    );
    assert_eq!(
        rx.on_i2c(&i2c_at(0x32, vec![0x20], 2, 50_000), &mut actions)
            .unwrap(),
        vec![0xDE, 0xAD]
    );

    // BMI270: real 20 ms INIT_CTRL completion latency
    let mut bmi = Bmi270::new("imu".into(), 0x68, 41, 42, None);
    assert_eq!(
        bmi.on_i2c(&i2c_at(0x68, vec![0x00], 1, 50_000), &mut actions)
            .unwrap()[0],
        0x24
    );
    bmi.on_i2c(&i2c_at(0x68, vec![0x59, 0x00], 0, 1_000_000), &mut actions);
    bmi.on_i2c(
        &i2c_at(0x68, vec![0x5E, 0x01, 0x02, 0x03], 0, 1_000_000),
        &mut actions,
    );
    bmi.on_i2c(&i2c_at(0x68, vec![0x59, 0x01], 0, 1_000_000), &mut actions);
    // At +2 ms still initializing (0x00)
    assert_eq!(
        bmi.on_i2c(&i2c_at(0x68, vec![0x21], 1, 3_000_000), &mut actions)
            .unwrap()[0],
        0x00
    );
    // At +25 ms initialized (0x01)
    assert_eq!(
        bmi.on_i2c(&i2c_at(0x68, vec![0x21], 1, 26_000_000), &mut actions)
            .unwrap()[0],
        0x01
    );

    let mut bmm = Bmm150::new("mag".into(), 0x10, 12, 11);
    assert_eq!(
        bmm.on_i2c(&i2c_at(0x10, vec![0x40], 1, 50_000), &mut actions)
            .unwrap()[0],
        0x32
    );

    // SHT40: real 8.3 ms high-precision conversion latency (NACK before ready, valid CRC-8 after!)
    let mut sht = Sht40::new("env".into(), 0x44, 3, 2, 25.0, 50.0);
    sht.on_i2c(&i2c_at(0x44, vec![0xFD], 0, 1_000_000), &mut actions);
    // Read at +2 ms -> NACK (None)
    assert!(
        sht.on_i2c(&i2c_at(0x44, vec![], 6, 3_000_000), &mut actions)
            .is_none()
    );
    // Read at +9 ms -> ACK with valid CRC-8
    let meas = sht
        .on_i2c(&i2c_at(0x44, vec![], 6, 10_000_000), &mut actions)
        .unwrap();
    assert_eq!(Sht40::crc8(&meas[0..2]), meas[2]);
    assert_eq!(Sht40::crc8(&meas[3..5]), meas[5]);

    let mut ltr = Ltr553::new("als".into(), 0x23, 12, 11, 200.0, 12);
    assert_eq!(
        ltr.on_i2c(&i2c_at(0x23, vec![0x86], 2, 50_000), &mut actions)
            .unwrap(),
        vec![0x92, 0x05]
    );

    // Audio & Camera & Frontlight
    let mut es8311 = Es8311::new("codec".into(), 0x18, 3, 2, Some(38), None, None, None);
    assert_eq!(
        es8311
            .on_i2c(&i2c_at(0x18, vec![0xFD], 2, 50_000), &mut actions)
            .unwrap(),
        vec![0x83, 0x11]
    );
    let mut es7210 = Es7210::new("mic".into(), 0x40, 3, 2, Some(39), None);
    assert_eq!(
        es7210
            .on_i2c(&i2c_at(0x40, vec![0x3D], 2, 50_000), &mut actions)
            .unwrap(),
        vec![0x72, 0x10]
    );
    let mut aw88 = Aw88298::new("amp".into(), 0x36, 12, 11, Some(13));
    assert_eq!(
        aw88.on_i2c(&i2c_at(0x36, vec![0x00], 2, 50_000), &mut actions)
            .unwrap(),
        vec![0x18, 0x52]
    );
    let mut cam = Gc0308::new(
        "cam".into(),
        0x21,
        12,
        11,
        [39, 40, 41, 42, 15, 16, 48, 47],
        45,
        46,
        38,
        None,
        None,
        320,
        240,
    );
    assert_eq!(
        cam.on_i2c(&i2c_at(0x21, vec![0x00], 1, 50_000), &mut actions)
            .unwrap()[0],
        0x9B
    );
    let mut lm = Lm3630a::new("fl".into(), 0x36, 2, 1, None);
    lm.on_i2c(&i2c_at(0x36, vec![0x00, 0x06], 0, 50_000), &mut actions);
    lm.on_i2c(
        &i2c_at(0x36, vec![0x03, 0x80, 0x40], 0, 50_000),
        &mut actions,
    );
    assert!(lm.warm_level() > 0.45 && lm.cool_level() > 0.20);

    // SX1262 LoRa: version read + real Semtech LoRa Time-on-Air scheduling for TX_DONE + DIO1
    let mut lora = Sx1262::new(
        "lora".into(),
        41,
        39,
        Some(38),
        Some(40),
        Some(PinRef::Mcu(21)),
        Some(PinRef::Mcu(5)),
        None,
        None,
        None,
    );
    let lora_spi =
        |lora: &mut Sx1262, tx: Vec<u8>, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>| {
            let rx_len = tx.len();
            lora.on_spi(
                &SpiTransferRequest {
                    cs_pin: 41,
                    tx,
                    rx_len,
                    gpio_levels: 0,
                    cmd: None,
                    cmd_bits: 0,
                    addr: None,
                    addr_bits: 0,
                    dummy_bits: 0,
                    cs_held: false,
                    sim_time_ns,
                },
                actions,
            )
            .unwrap()
        };
    let ver = lora_spi(
        &mut lora,
        vec![0x1D, 0x03, 0x20, 0x00, 0, 0, 0, 0, 0, 0],
        1000,
        &mut actions,
    );
    assert_eq!(&ver[4..10], b"SX1262");
    // Enable DIO1 for TX_DONE, set SF7/BW125/CR4_5, 8-byte payload, and start TX at 1 ms
    lora_spi(
        &mut lora,
        vec![0x08, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00],
        1_000_000,
        &mut actions,
    );
    lora_spi(&mut lora, vec![0x8B, 7, 4, 1, 0], 1_000_000, &mut actions);
    lora_spi(
        &mut lora,
        vec![0x8C, 0x00, 0x08, 0x00, 8, 1, 0],
        1_000_000,
        &mut actions,
    );
    actions.clear();
    lora_spi(
        &mut lora,
        vec![0x83, 0x00, 0x00, 0x00],
        1_000_000,
        &mut actions,
    );
    // At +5 ms TX is still on the air (SF7/BW125 8B ToA is ~36.1 ms)
    let irq_early = lora_spi(
        &mut lora,
        vec![0x12, 0x00, 0x00, 0x00],
        6_000_000,
        &mut actions,
    );
    assert_eq!(u16::from_be_bytes([irq_early[2], irq_early[3]]) & 0x0001, 0);
    // At +50 ms TX_DONE is asserted and DIO1 fired
    actions.clear();
    lora.tick(50_000_000, &mut actions);
    assert!(actions.iter().any(|a| matches!(
        a,
        PeripheralAction::DriveGpio {
            pin: 5,
            high: true,
            ..
        }
    )));
    let irq_done = lora_spi(
        &mut lora,
        vec![0x12, 0x00, 0x00, 0x00],
        50_000_000,
        &mut actions,
    );
    assert_ne!(u16::from_be_bytes([irq_done[2], irq_done[3]]) & 0x0001, 0);

    // ST25R3916 NFC: IC Identity + real 500 us ISO14443-A REQA turnaround
    let mut nfc = St25r3916::new("nfc".into(), 0x50, 47, 48, Some(PinRef::Mcu(46)), None);
    let id = nfc
        .on_i2c(&i2c_at(0x50, vec![0x7F], 1, 50_000), &mut actions)
        .unwrap();
    assert_eq!(id[0] >> 3, 0x05);
    nfc.on_host_command(
        HostCommand::NfcTagPresent {
            uid: vec![0x04, 0xA1, 0xB2, 0xC3],
            ndef_text: Some("test".into()),
        },
        1_000_000,
        &mut actions,
    );
    // Clear initial tag-present IRQ, then issue REQA (0xC6)
    nfc.on_i2c(&i2c_at(0x50, vec![0x5A], 1, 1_000_000), &mut actions);
    nfc.on_i2c(&i2c_at(0x50, vec![0xC6], 0, 1_000_000), &mut actions);
    // At +100 us RXE is not yet set
    let irq_pre = nfc
        .on_i2c(&i2c_at(0x50, vec![0x5A], 1, 1_100_000), &mut actions)
        .unwrap()[0];
    assert_eq!(irq_pre & 0x20, 0);
    // At +600 us ATQA [0x04, 0x00] arrives and asserts INT
    actions.clear();
    nfc.tick(1_600_000, &mut actions);
    assert!(actions.iter().any(|a| matches!(
        a,
        PeripheralAction::DriveGpio {
            pin: 46,
            high: true,
            ..
        }
    )));
    let atqa = nfc
        .on_i2c(&i2c_at(0x50, vec![0x9F], 2, 1_600_000), &mut actions)
        .unwrap();
    assert_eq!(atqa, vec![0x04, 0x00]);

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
    assert_eq!(
        strip.snapshot().state["leds"][0],
        serde_json::json!([255, 0, 0])
    );

    // SCS0009 UART servo: realistic turnaround latency + real 600 deg/s angular physics
    let mut bus = Scs0009Bus::new(
        "servos".into(),
        7,
        6,
        1_000_000,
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
    bus.on_uart_tx(
        7,
        &[0xFF, 0xFF, 0x01, 0x02, 0x01, 0xFB],
        1_000_000,
        &mut actions,
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        PeripheralAction::UartRx { data, at_ns, .. }
            if data == &[0xFF, 0xFF, 0x01, 0x02, 0x00, 0xFC] && *at_ns > 1_000_000
    )));
    // WRITE_DATA ID=1 addr=42 (Goal Position = 800 = 0x0320):
    // body = [0x01, 0x05, 0x03, 0x2A, 0x03, 0x20], sum = 0x56, ck = !0x56 = 0xA9
    bus.on_uart_tx(
        7,
        &[0xFF, 0xFF, 0x01, 0x05, 0x03, 0x2A, 0x03, 0x20, 0xA9],
        1_000_000,
        &mut actions,
    );
    // At +50 ms (340 steps @ 1920 steps/s takes ~177 ms), servo should be mid-travel (~556)
    bus.tick(51_000_000, &mut actions);
    let mid_pos = bus.snapshot().state["servos"][0]["pos"].as_u64().unwrap();
    assert!(
        mid_pos > 470 && mid_pos < 780,
        "expected mid-travel pos, got {mid_pos}"
    );
    assert_eq!(bus.snapshot().state["servos"][0]["moving"], true);
    // At +250 ms servo has arrived at 800 and stopped
    bus.tick(251_000_000, &mut actions);
    assert_eq!(bus.snapshot().state["servos"][0]["pos"], 800);
    assert_eq!(bus.snapshot().state["servos"][0]["moving"], false);
}

#[test]
fn virtual_pin_graph_routes_pmic_and_ioe_to_downstream_peripherals() {
    let cpus = CpuBackendRegistry::with_builtins();
    let cfg = load_board_file(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards/m5-stopwatch.toml"),
    )
    .unwrap();
    let machine = Machine::build_offline(cfg, &cpus).unwrap();
    let snap = machine.handle().snapshot();
    assert_eq!(snap.board.id, "m5-stopwatch");
    assert_eq!(snap.peripherals.len(), 10);
}

#[test]
fn bq27220_protocol_control_subcmds_dm_and_host_command() {
    let i2c_at = |write: Vec<u8>, read_len: usize| I2cTransferRequest {
        address: 0x55,
        sda: 1,
        scl: 0,
        write,
        read_len,
        sim_time_ns: 0,
    };
    let read_u16 = |dev: &mut Bq27220, reg: u8, actions: &mut Vec<PeripheralAction>| -> u16 {
        let b = dev.on_i2c(&i2c_at(vec![reg], 2), actions).unwrap();
        u16::from_le_bytes([b[0], b[1]])
    };

    let mut actions = Vec::new();
    let mut fg = Bq27220::new(
        "fg".into(),
        0x55,
        1,
        0,
        4050,
        85,
        750,
        false,
        Some(PinRef::Mcu(9)),
    );
    assert_eq!(fg.claims().gpio.drive_pins, vec![9]);

    // Standard registers (16-bit LE)
    assert_eq!(read_u16(&mut fg, 0x06, &mut actions), 2982); // 25.05 °C
    assert_eq!(read_u16(&mut fg, 0x08, &mut actions), 4050); // Voltage
    let status = read_u16(&mut fg, 0x0A, &mut actions);
    assert_ne!(status & (1 << 0), 0); // DSG
    assert_ne!(status & (1 << 3), 0); // BATTPRES
    assert_eq!(status & (1 << 9), 0); // !FC
    assert_eq!(read_u16(&mut fg, 0x0C, &mut actions) as i16, -80);
    assert_eq!(read_u16(&mut fg, 0x10, &mut actions), 637); // 750 * 85 / 100
    assert_eq!(read_u16(&mut fg, 0x12, &mut actions), 750);
    assert_eq!(read_u16(&mut fg, 0x14, &mut actions) as i16, -80);
    assert_ne!(read_u16(&mut fg, 0x16, &mut actions), 0xFFFF);
    assert_eq!(read_u16(&mut fg, 0x18, &mut actions), 0xFFFF);
    assert_eq!(read_u16(&mut fg, 0x1A, &mut actions) as i16, -10);
    assert_eq!(read_u16(&mut fg, 0x1E, &mut actions) as i16, -250);
    assert_eq!(read_u16(&mut fg, 0x28, &mut actions), 2982);
    assert_eq!(read_u16(&mut fg, 0x2A, &mut actions), 1);
    assert_eq!(read_u16(&mut fg, 0x2C, &mut actions), 85);
    assert_eq!(read_u16(&mut fg, 0x2E, &mut actions), 100);
    assert_eq!(read_u16(&mut fg, 0x30, &mut actions), 4200);
    assert_eq!(read_u16(&mut fg, 0x32, &mut actions), 500);
    assert_eq!(read_u16(&mut fg, 0x3C, &mut actions), 750);

    // Control DEVICE_NUMBER (0x0001) -> MAC_DATA (0x40) = 0x0220 ([0x20, 0x02])
    fg.on_i2c(&i2c_at(vec![0x00, 0x01, 0x00], 0), &mut actions);
    let mac = fg.on_i2c(&i2c_at(vec![0x40], 2), &mut actions).unwrap();
    assert_eq!(mac, vec![0x20, 0x02]);
    assert_eq!(u16::from_le_bytes([mac[0], mac[1]]), 0x0220);
    assert_eq!(
        fg.on_i2c(&i2c_at(vec![0x61], 1), &mut actions).unwrap(),
        vec![4]
    );
    let expected_sum = !(0x01u8
        .wrapping_add(0x00)
        .wrapping_add(0x20)
        .wrapping_add(0x02));
    assert_eq!(
        fg.on_i2c(&i2c_at(vec![0x60], 1), &mut actions).unwrap(),
        vec![expected_sum]
    );

    // FW_VERSION (0x0002) and HW_VERSION (0x0003)
    fg.on_i2c(&i2c_at(vec![0x00, 0x02, 0x00], 0), &mut actions);
    assert_eq!(read_u16(&mut fg, 0x40, &mut actions), 0x0001);
    fg.on_i2c(&i2c_at(vec![0x00, 0x03, 0x00], 0), &mut actions);
    assert_eq!(read_u16(&mut fg, 0x40, &mut actions), 0x0001);

    // Initial OperationStatus: INITCOMP (bit 7) + SEALED (SEC = 0b11 << 1)
    let op_sealed = read_u16(&mut fg, 0x3A, &mut actions);
    assert_ne!(op_sealed & (1 << 7), 0);
    assert_eq!((op_sealed >> 1) & 0x03, 0b11);
    assert_eq!(op_sealed & (1 << 10), 0);

    // Unseal sequence: 0x0414 then 0x3672 -> SEC = 0b10
    fg.on_i2c(&i2c_at(vec![0x00, 0x14, 0x04], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x00, 0x72, 0x36], 0), &mut actions);
    assert_eq!((read_u16(&mut fg, 0x3A, &mut actions) >> 1) & 0x03, 0b10);

    // Enter CFGUPDATE (0x0090) -> bit 10 set
    fg.on_i2c(&i2c_at(vec![0x00, 0x90, 0x00], 0), &mut actions);
    assert_ne!(read_u16(&mut fg, 0x3A, &mut actions) & (1 << 10), 0);

    // Data Memory read/write (0x929F = DesignCapacity, BE)
    fg.on_i2c(&i2c_at(vec![0x3E, 0x9F, 0x92], 0), &mut actions);
    assert_eq!(
        fg.on_i2c(&i2c_at(vec![0x40], 2), &mut actions).unwrap(),
        750u16.to_be_bytes().to_vec()
    );
    fg.on_i2c(&i2c_at(vec![0x40, 0x03, 0x20], 0), &mut actions); // 800 mAh BE
    assert_eq!(read_u16(&mut fg, 0x3C, &mut actions), 800);

    // Exit CFGUPDATE (0x0092) -> bit 10 clear
    fg.on_i2c(&i2c_at(vec![0x00, 0x92, 0x00], 0), &mut actions);
    assert_eq!(read_u16(&mut fg, 0x3A, &mut actions) & (1 << 10), 0);

    // Full access (0xFFFF) -> SEC = 0b01, then Seal (0x0030) -> SEC = 0b11
    fg.on_i2c(&i2c_at(vec![0x00, 0xFF, 0xFF], 0), &mut actions);
    assert_eq!((read_u16(&mut fg, 0x3A, &mut actions) >> 1) & 0x03, 0b01);
    fg.on_i2c(&i2c_at(vec![0x00, 0x30, 0x00], 0), &mut actions);
    assert_eq!((read_u16(&mut fg, 0x3A, &mut actions) >> 1) & 0x03, 0b11);

    // Reset (0x0041) clears CFGUPDATE and seals
    fg.on_i2c(&i2c_at(vec![0x00, 0x90, 0x00], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x00, 0x41, 0x00], 0), &mut actions);
    let op_reset = read_u16(&mut fg, 0x3A, &mut actions);
    assert_eq!(op_reset & (1 << 10), 0);
    assert_eq!((op_reset >> 1) & 0x03, 0b11);

    // HostCommand::SetBattery updates voltage, percent, charging, and snapshot
    fg.on_host_command(
        HostCommand::SetBattery {
            voltage_mv: 4200,
            percent: 100,
            charging: true,
            vbus_present: true,
        },
        0,
        &mut actions,
    );
    assert_eq!(read_u16(&mut fg, 0x08, &mut actions), 4200);
    assert_eq!(read_u16(&mut fg, 0x2C, &mut actions), 100);
    assert_eq!(read_u16(&mut fg, 0x0C, &mut actions) as i16, 0); // full
    let fc_status = read_u16(&mut fg, 0x0A, &mut actions);
    assert_eq!(fc_status & (1 << 0), 0); // !DSG
    assert_ne!(fc_status & (1 << 9), 0); // FC
    assert_eq!(read_u16(&mut fg, 0x16, &mut actions), 0xFFFF);
    assert_eq!(read_u16(&mut fg, 0x18, &mut actions), 0xFFFF);

    let snap = fg.snapshot().state;
    assert_eq!(snap["voltage_mv"], 4200);
    assert_eq!(snap["percent"], 100);
    assert_eq!(snap["charging"], true);
    assert_eq!(snap["remaining_capacity_mah"], 750);
    assert_eq!(snap["full_charge_capacity_mah"], 750);
    assert_eq!(snap["design_capacity_mah"], 800);
    assert_eq!(snap["temperature_c"], 25.05);

    // Charging below 100% reports +350 mA and valid TimeToFull
    fg.on_host_command(
        HostCommand::SetBattery {
            voltage_mv: 3900,
            percent: 50,
            charging: true,
            vbus_present: true,
        },
        0,
        &mut actions,
    );
    assert_eq!(read_u16(&mut fg, 0x0C, &mut actions) as i16, 350);
    assert_ne!(read_u16(&mut fg, 0x18, &mut actions), 0xFFFF);
}

#[test]
fn lsm6ds3_protocol_regs_autoincrement_and_host_command() {
    let i2c_at = |write: Vec<u8>, read_len: usize| I2cTransferRequest {
        address: 0x6A,
        sda: 1,
        scl: 0,
        write,
        read_len,
        sim_time_ns: 0,
    };

    let mut actions = Vec::new();
    let mut imu = Lsm6ds3::new("imu".into(), 0x6A, 1, 0, 0x6A, Some(PinRef::Mcu(7)));
    assert_eq!(imu.claims().gpio.drive_pins, vec![7]);

    // WHO_AM_I = 0x6A, CTRL3_C = 0x04 (IF_INC), STATUS_REG = 0x00 (both powered down)
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x0F], 1), &mut actions).unwrap(),
        vec![0x6A]
    );
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x12], 1), &mut actions).unwrap(),
        vec![0x04]
    );
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x1E], 1), &mut actions).unwrap(),
        vec![0x00]
    );

    // Enable XL only (104 Hz, ±2g: 0x40) -> STATUS = 0x05 (TDA | XLDA)
    imu.on_i2c(&i2c_at(vec![0x10, 0x40], 0), &mut actions);
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x1E], 1), &mut actions).unwrap(),
        vec![0x05]
    );

    // Enable G (104 Hz, ±250 dps: 0x40) -> STATUS = 0x07 (TDA | GDA | XLDA)
    imu.on_i2c(&i2c_at(vec![0x11, 0x40], 0), &mut actions);
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x1E], 1), &mut actions).unwrap(),
        vec![0x07]
    );

    // Default accel is (0, 0, 1.0) g at ±2g (1 / 0.000061 = 16393 LSB)
    let xl = imu.on_i2c(&i2c_at(vec![0x28], 6), &mut actions).unwrap();
    let ax = i16::from_le_bytes([xl[0], xl[1]]);
    let ay = i16::from_le_bytes([xl[2], xl[3]]);
    let az = i16::from_le_bytes([xl[4], xl[5]]);
    assert_eq!((ax, ay), (0, 0));
    assert!((az - 16393).abs() <= 2, "unexpected az={az}");

    // HostCommand::SetImu updates accel & gyro across full-scale ranges
    imu.on_host_command(
        HostCommand::SetImu {
            ax: 1.0,
            ay: -2.0,
            az: 0.5,
            gx: 100.0,
            gy: -50.0,
            gz: 25.0,
        },
        0,
        &mut actions,
    );
    // Switch XL to ±4g (FS_XL = 10 -> 0x48) and G to ±500 dps (FS_G = 01 -> 0x44)
    imu.on_i2c(&i2c_at(vec![0x10, 0x48, 0x44], 0), &mut actions);
    let burst = imu.on_i2c(&i2c_at(vec![0x20], 14), &mut actions).unwrap();
    let temp = i16::from_le_bytes([burst[0], burst[1]]);
    let gx = i16::from_le_bytes([burst[2], burst[3]]);
    let gy = i16::from_le_bytes([burst[4], burst[5]]);
    let gz = i16::from_le_bytes([burst[6], burst[7]]);
    let ax4 = i16::from_le_bytes([burst[8], burst[9]]);
    let ay4 = i16::from_le_bytes([burst[10], burst[11]]);
    let az4 = i16::from_le_bytes([burst[12], burst[13]]);
    assert_eq!(temp, 0); // 25.0 °C
    assert!((gx as f32 - (100.0 / 0.0175)).abs() <= 2.0);
    assert!((gy as f32 - (-50.0 / 0.0175)).abs() <= 2.0);
    assert!((gz as f32 - (25.0 / 0.0175)).abs() <= 2.0);
    assert!((ax4 as f32 - (1.0 / 0.000122)).abs() <= 2.0);
    assert!((ay4 as f32 - (-2.0 / 0.000122)).abs() <= 2.0);
    assert!((az4 as f32 - (0.5 / 0.000122)).abs() <= 2.0);

    // Disable IF_INC (CTRL3_C = 0x00) -> repeated read stays on WHO_AM_I
    imu.on_i2c(&i2c_at(vec![0x12, 0x00], 0), &mut actions);
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x0F], 4), &mut actions).unwrap(),
        vec![0x6A, 0x6A, 0x6A, 0x6A]
    );

    // SW_RESET (CTRL3_C bit 0) resets CTRL1_XL/CTRL2_G, restores IF_INC=1, self-clears bit 0
    imu.on_i2c(&i2c_at(vec![0x12, 0x01], 0), &mut actions);
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x10], 3), &mut actions).unwrap(),
        vec![0x00, 0x00, 0x04]
    );
    assert_eq!(
        imu.on_i2c(&i2c_at(vec![0x0F], 1), &mut actions).unwrap(),
        vec![0x6A]
    );

    let snap = imu.snapshot().state;
    assert_eq!(snap["who_am_i"], "0x6A");
    assert_eq!(snap["accel_g"], serde_json::json!([1.0, -2.0, 0.5]));
    assert_eq!(snap["gyro_dps"], serde_json::json!([100.0, -50.0, 25.0]));
    assert_eq!(snap["temp_c"], 25.0);
}

#[test]
fn ssd1677_watches_and_updates_mcu_power_pin() {
    let mut epd = Ssd1677::new(
        "epd".into(),
        800,
        480,
        15,
        16,
        13,
        Some(14),
        Some(PinRef::Mcu(17)),
        Some(PinRef::Mcu(18)),
        Some(PinRef::Mcu(47)),
    );
    assert!(epd.claims().gpio.watch_pins.contains(&47));
    assert_eq!(epd.snapshot().state["powered"], true);

    let mut actions = Vec::new();
    epd.on_gpio(47, false, 1_000, &mut actions);
    assert_eq!(epd.snapshot().state["powered"], false);
    epd.on_gpio(47, true, 2_000, &mut actions);
    assert_eq!(epd.snapshot().state["powered"], true);
}

#[test]
fn co5300_manual_gpio_cs_multi_transfer_qspi_framing() {
    let mut co = Co5300::new(
        "amoled".into(),
        8,
        8,
        2,
        0,
        true,
        39,
        40,
        Some(41),
        Some(42),
        Some(46),
        Some(45),
        Some(PinRef::Mcu(38)),
        Some(PinRef::Mcu(10)),
        Some(PinRef::Mcu(11)),
    );
    assert!(co.claims().gpio.watch_pins.contains(&39));

    let mut actions = Vec::new();
    let spi = |tx: Vec<u8>, sim_time_ns: u64| SpiTransferRequest {
        cs_pin: 39,
        tx,
        rx_len: 0,
        gpio_levels: 0,
        cmd: None,
        cmd_bits: 0,
        addr: None,
        addr_bits: 0,
        dummy_bits: 0,
        cs_held: false,
        sim_time_ns,
    };

    // LovyanGFX Panel_AMOLED sets brightness (0x51 = 0x80) via 1-byte transfers with cs_held=false
    co.on_gpio(39, false, 100, &mut actions);
    for b in [0x02u8, 0x00, 0x51, 0x00, 0x80] {
        co.on_spi(&spi(vec![b], 200), &mut actions);
    }
    co.on_gpio(39, true, 300, &mut actions);
    assert_eq!(co.snapshot().state["brightness"], 0x80);

    // Set column window [2..3] via 0x2A (4 separate 1B header + 4 separate 1B param transfers)
    co.on_gpio(39, false, 400, &mut actions);
    for b in [0x02u8, 0x00, 0x2A, 0x00, 0x00, 0x02, 0x00, 0x03] {
        co.on_spi(&spi(vec![b], 500), &mut actions);
    }
    co.on_gpio(39, true, 600, &mut actions);

    // Set row window [0..1] via 0x2B
    co.on_gpio(39, false, 700, &mut actions);
    for b in [0x02u8, 0x00, 0x2B, 0x00, 0x00, 0x00, 0x00, 0x01] {
        co.on_spi(&spi(vec![b], 800), &mut actions);
    }
    co.on_gpio(39, true, 900, &mut actions);

    // Pixel write: [0x32, 0x00, 0x2C, 0x00] followed by separate DMA pixel chunks (cs_held=false)
    co.on_gpio(39, false, 1_000, &mut actions);
    co.on_spi(&spi(vec![0x32, 0x00, 0x2C, 0x00], 1_100), &mut actions);
    co.on_spi(&spi(vec![0xF8, 0x00], 1_200), &mut actions); // pure red
    co.on_spi(&spi(vec![0x00, 0x1F], 1_300), &mut actions); // pure blue
    co.on_gpio(39, true, 1_400, &mut actions);

    co.tick(16_666_667, &mut actions);
    let fb = co.framebuffer().unwrap();
    // Brightness 0x80 / 0xFF (~128) scales 255 -> 128
    assert_eq!(&fb.rgb[0..3], &[128, 0, 0]);
    assert_eq!(&fb.rgb[3..6], &[0, 0, 128]);
}

#[test]
fn gslx680_scan_counter_advances_after_dsp_start() {
    let mut touch = Gslx680::new(
        "touch".into(),
        0x40,
        2,
        1,
        552,
        768,
        Some(PinRef::Mcu(9)),
        Some(PinRef::Mcu(3)),
    );
    let i2c = |write: Vec<u8>, read_len: usize, sim_time_ns: u64| I2cTransferRequest {
        address: 0x40,
        sda: 2,
        scl: 1,
        write,
        read_len,
        sim_time_ns,
    };
    let mut actions = Vec::new();

    // Stop DSP -> scan counter resets to 0 and stays frozen at 0
    touch.on_i2c(&i2c(vec![0xE0, 0x88], 0, 1_000_000), &mut actions);
    let c0 = u32::from_le_bytes(
        touch
            .on_i2c(&i2c(vec![0xB4], 4, 5_000_000), &mut actions)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(c0, 0);

    // Start DSP (0xE0 = 0x00): ready after +20 ms
    touch.on_i2c(&i2c(vec![0xE0, 0x00], 0, 10_000_000), &mut actions);
    assert_eq!(
        touch
            .on_i2c(&i2c(vec![0xB0], 4, 20_000_000), &mut actions)
            .unwrap(),
        vec![0x00; 4]
    );
    assert_eq!(
        touch
            .on_i2c(&i2c(vec![0xB0], 4, 30_000_000), &mut actions)
            .unwrap(),
        vec![0x5A; 4]
    );

    let c1 = u32::from_le_bytes(
        touch
            .on_i2c(&i2c(vec![0xB4], 4, 30_000_000), &mut actions)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let c2 = u32::from_le_bytes(
        touch
            .on_i2c(&i2c(vec![0xB4], 4, 31_000_000), &mut actions)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let c3 = u32::from_le_bytes(
        touch
            .on_i2c(&i2c(vec![0xB4], 4, 80_000_000), &mut actions)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert!(c1 > 0);
    assert!(c2 > c1);
    assert!(c3 > c2);
}

#[test]
fn bq27220_byte_addressed_data_memory_supports_single_byte_params() {
    let i2c_at = |write: Vec<u8>, read_len: usize| I2cTransferRequest {
        address: 0x55,
        sda: 1,
        scl: 0,
        write,
        read_len,
        sim_time_ns: 0,
    };
    let mut actions = Vec::new();
    let mut fg = Bq27220::new("fg".into(), 0x55, 1, 0, 4050, 85, 750, false, None);

    // Unseal & enter CFGUPDATE
    fg.on_i2c(&i2c_at(vec![0x00, 0x14, 0x04], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x00, 0x72, 0x36], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x00, 0x90, 0x00], 0), &mut actions);

    // Write 1-byte parameter (FCClearRSOC = 99) to 0x92C8 and verify adjacent byte 0x92C9
    fg.on_i2c(&i2c_at(vec![0x3E, 0xC9, 0x92], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x40, 0x42], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x3E, 0xC8, 0x92], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x40, 99], 0), &mut actions);
    fg.on_i2c(&i2c_at(vec![0x60, 0x00, 5], 0), &mut actions); // checksum/len must not clobber adjacent byte

    fg.on_i2c(&i2c_at(vec![0x3E, 0xC8, 0x92], 0), &mut actions);
    assert_eq!(
        fg.on_i2c(&i2c_at(vec![0x40], 2), &mut actions).unwrap(),
        vec![99, 0x42]
    );
}

#[test]
fn m5pm1_reports_full_16bit_vbat_and_vin_above_4095mv() {
    let mut pm1 = M5pm1::new("pm1".into(), 0x6E, 3, 2, 4100, 1250, true, None, false);
    let mut actions = Vec::new();
    let vbat = pm1
        .on_i2c(
            &I2cTransferRequest {
                address: 0x6E,
                sda: 3,
                scl: 2,
                write: vec![0x22],
                read_len: 2,
                sim_time_ns: 0,
            },
            &mut actions,
        )
        .unwrap();
    assert_eq!(u16::from_le_bytes([vbat[0], vbat[1]]), 4100);
    let vin = pm1
        .on_i2c(
            &I2cTransferRequest {
                address: 0x6E,
                sda: 3,
                scl: 2,
                write: vec![0x24],
                read_len: 2,
                sim_time_ns: 0,
            },
            &mut actions,
        )
        .unwrap();
    assert_eq!(u16::from_le_bytes([vin[0], vin[1]]), 5000);
}

fn send_spi(
    dev: &mut dyn Peripheral,
    dc_pin: u8,
    dc_high: bool,
    tx: Vec<u8>,
    sim_time_ns: u64,
    actions: &mut Vec<microemu_core::PeripheralAction>,
) {
    let gpio_levels = if dc_high { 1u64 << dc_pin } else { 0 };
    dev.on_spi(
        &SpiTransferRequest {
            cs_pin: 0,
            tx,
            rx_len: 0,
            gpio_levels,
            cmd: None,
            cmd_bits: 0,
            addr: None,
            addr_bits: 0,
            dummy_bits: 0,
            cs_held: false,
            sim_time_ns,
        },
        actions,
    );
}

#[test]
fn ssd1677_am_y_mode_advances_x_column_on_y_wrap() {
    let mut ssd = Ssd1677::new(
        "epd".into(),
        16,
        2,
        16,
        17,
        15,
        Some(14),
        None,
        Some(PinRef::Mcu(18)),
        None,
    );
    let mut actions = Vec::new();
    // AM=1, Y-inc, X-inc (0x07), full window x=[0..15], y=[0..1]
    send_spi(&mut ssd, 17, false, vec![0x11], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x07], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4E], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4F], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 100, &mut actions);
    // Write 4 bytes: (x=0,y=0)=black, (x=0,y=1)=white, (x=8,y=0)=white, (x=8,y=1)=black
    send_spi(&mut ssd, 17, false, vec![0x24], 100, &mut actions);
    send_spi(
        &mut ssd,
        17,
        true,
        vec![0x00, 0xFF, 0xFF, 0x00],
        100,
        &mut actions,
    );
    send_spi(&mut ssd, 17, false, vec![0x26], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4E], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4F], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x00, 0x00], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x26], 100, &mut actions);
    send_spi(
        &mut ssd,
        17,
        true,
        vec![0x00, 0xFF, 0xFF, 0x00],
        100,
        &mut actions,
    );
    send_spi(&mut ssd, 17, false, vec![0x20], 1_000_000, &mut actions);
    ssd.tick(1_300_000_000, &mut actions);
    let fb = ssd.framebuffer().unwrap();
    assert!(fb.rgb[0] < 32); // (0, 0) black
    assert!(fb.rgb[8 * 3] > 200); // (8, 0) white
    assert!(fb.rgb[16 * 3] > 200); // (0, 1) white
    assert!(fb.rgb[(16 + 8) * 3] < 32); // (8, 1) black
}

#[test]
fn ed2208_pipelined_power_off_does_not_abort_refresh() {
    let mut epd = Ed2208::new(
        "epd".into(),
        4,
        2,
        44,
        43,
        15,
        Some(13),
        Some(PinRef::Mcu(12)),
        Some(PinRef::Mcu(11)),
        None,
    );
    let mut actions = Vec::new();
    // Write 4 bytes (4x2 4bpp): 0x0 = black, 0x3 = red
    send_spi(&mut epd, 43, false, vec![0x10], 1_000, &mut actions);
    send_spi(
        &mut epd,
        43,
        true,
        vec![0x00, 0x33, 0x33, 0x00],
        1_000,
        &mut actions,
    );
    // Pipeline DISPLAY_REFRESH (0x12) immediately followed by POWER_OFF (0x02)
    send_spi(&mut epd, 43, false, vec![0x12], 1_000_000, &mut actions);
    send_spi(&mut epd, 43, true, vec![0x00], 1_003_000, &mut actions);
    send_spi(&mut epd, 43, false, vec![0x02], 1_006_000, &mut actions);
    send_spi(&mut epd, 43, true, vec![0x00], 1_009_000, &mut actions);

    // Must still complete the 15s refresh rather than aborting at 100ms
    epd.tick(200_000_000, &mut actions);
    assert!(epd.framebuffer().unwrap().busy);
    assert_eq!(epd.framebuffer().unwrap().refresh_count, 0);

    epd.tick(16_000_000_000, &mut actions);
    let fb = epd.framebuffer().unwrap();
    assert!(!fb.busy);
    assert_eq!(fb.refresh_count, 1);
    assert!(fb.rgb[0] < 40); // (0,0) black
    assert!(fb.rgb[2 * 3] > 140 && fb.rgb[2 * 3 + 1] < 80); // (2,0) red
}

#[test]
fn ssd1677_x_decrement_reverses_bit_order_within_byte() {
    let mut ssd = Ssd1677::new(
        "epd".into(),
        16,
        1,
        16,
        17,
        15,
        Some(14),
        None,
        Some(PinRef::Mcu(18)),
        None,
    );
    let mut actions = Vec::new();
    // DE=0x02: X-decrement, Y-increment, AM=X
    send_spi(&mut ssd, 17, false, vec![0x11], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x02], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x44], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![15, 0, 0, 0], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4E], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![15, 0], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x4F], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0, 0], 100, &mut actions);
    // Bypass red RAM so only BW controls output
    send_spi(&mut ssd, 17, false, vec![0x21], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x40], 100, &mut actions);
    // First byte targets x=15..8 with bit7 (MSB) at x=15 = black (0), rest white (1)
    send_spi(&mut ssd, 17, false, vec![0x24], 100, &mut actions);
    send_spi(&mut ssd, 17, true, vec![0x7F, 0xFF], 100, &mut actions);
    send_spi(&mut ssd, 17, false, vec![0x20], 1_000_000, &mut actions);
    ssd.tick(1_300_000_000, &mut actions);
    let fb = ssd.framebuffer().unwrap();
    assert!(fb.rgb[15 * 3] < 32); // x=15 black
    assert!(fb.rgb[8 * 3] > 200); // x=8 white
}

#[test]
fn ws2812_decodes_multi_chunk_open_edges() {
    let mut strip = Ws2812::new("rgb_leds".into(), 21, 2);
    let mut actions = Vec::new();
    let mut cursor_ns = 1_000_000u64;

    // Encode GRB for LED0=[255,0,0] (G=0x00,R=0xFF,B=0x00) and LED1=[0,0,255] (G=0x00,R=0x00,B=0xFF)
    let pixels = [[0u8, 255, 0], [0u8, 0, 255]];
    let mut bits = Vec::with_capacity(48);
    for px in pixels {
        for byte in px {
            for shift in (0..8).rev() {
                bits.push((byte >> shift) & 1);
            }
        }
    }

    // Stream each bit in small chunks, leaving the trailing LOW pulse open to be closed by the
    // next chunk's sim_time_ns (matching esp-emu's GpioEdges contract).
    for bit in &bits {
        let th = if *bit == 1 { 800u32 } else { 350u32 };
        let tl = 1250u32 - th;
        strip.on_gpio_edges(21, true, &[th], cursor_ns, &mut actions);
        cursor_ns += th as u64 + tl as u64;
    }
    // Emit a closing edge >40us later to latch the strip
    strip.on_gpio_edges(21, true, &[350], cursor_ns + 50_000, &mut actions);

    let snap = strip.snapshot();
    assert_eq!(
        snap.state["leds"],
        serde_json::json!([[255, 0, 0], [0, 0, 255]])
    );
}

#[test]
fn ir_tx_decodes_empty_widths_edge_stream() {
    let mut ir = IrTransceiver::new("ir".into(), Some(8), None);
    let mut actions = Vec::new();
    let mut t = 1_000_000u64;
    let mut high = true;

    // Emit NEC-like stream of single-edge messages with empty widths_ns (matching esp-emu RMT TX)
    for step in 0..68u64 {
        ir.on_gpio_edges(8, high, &[], t, &mut actions);
        let dur = match step {
            0 => 9_000_000,
            1 => 4_500_000,
            _ if step % 2 == 0 => 562_000,
            _ => 1_687_000,
        };
        t += dur;
        high = !high;
    }
    // Advance tick past 15ms idle gap to flush the frame
    ir.tick(t + 20_000_000, &mut actions);

    let snap = ir.snapshot();
    let frames = snap.state["tx_frames"].as_array().expect("tx_frames array");
    assert_eq!(frames.len(), 1, "expected 1 flushed IR frame: {frames:?}");
    let summary = frames[0].as_str().unwrap();
    assert!(
        summary.starts_with("67 edges"),
        "expected 67 closed intervals from 68 transitions, got {summary}"
    );
}

#[test]
fn pdm_mic_watches_mcu_power_pin_and_emits_injected_tone() {
    let mut mic = PdmMic::new("mic".into(), Some(20), Some(PinRef::Mcu(38)));
    assert!(mic.claims().gpio.watch_pins.contains(&38));
    assert!(
        mic.snapshot().state["powered"].as_bool().unwrap(),
        "MCU-powered PDM mic should default powered"
    );

    let mut actions = Vec::new();
    // Power off via MCU GPIO 38 -> tick emits nothing
    mic.on_gpio(38, false, 1000, &mut actions);
    assert!(!mic.snapshot().state["powered"].as_bool().unwrap());
    mic.on_i2s_format(20, 16_000, 16, 1, true);
    mic.on_host_command(
        HostCommand::MicInjectTone {
            freq_hz: 880.0,
            duration_ms: 100,
        },
        2000,
        &mut actions,
    );
    mic.tick(20_000_000, &mut actions);
    assert!(actions.is_empty(), "must not emit audio while unpowered");

    // Power back on via MCU GPIO 38 -> tick emits PCM I2sIn action
    mic.on_gpio(38, true, 30_000_000, &mut actions);
    mic.tick(50_000_000, &mut actions);
    let i2s_bytes: usize = actions
        .iter()
        .filter_map(|a| match a {
            PeripheralAction::I2sIn { pcm_bytes, .. } => Some(pcm_bytes.len()),
            _ => None,
        })
        .sum();
    assert!(i2s_bytes > 0, "expected I2sIn PCM bytes after power-on");
}

#[test]
fn ed047tc1_latches_data_pins_on_cl_rising_edge() {
    let data_pins = [6, 14, 7, 12, 9, 11, 8, 10];
    let mut epd = Ed047tc1::new(
        "epd".into(),
        8,
        2,
        data_pins,
        PinRef::Mcu(46),
        PinRef::Mcu(17),
        PinRef::Mcu(18),
        PinRef::Mcu(13),
        PinRef::Mcu(45),
        PinRef::Mcu(15),
        PinRef::Mcu(16),
    );
    let claims = epd.claims();
    for p in data_pins {
        assert!(claims.gpio.watch_pins.contains(&p), "missing watch_pin {p}");
    }

    let mut actions = Vec::new();
    let mut t = 1_000u64;
    let drive_byte =
        |epd: &mut Ed047tc1, val: u8, t: &mut u64, actions: &mut Vec<PeripheralAction>| {
            for (bit, &pin) in data_pins.iter().enumerate() {
                epd.on_gpio(pin, ((val >> bit) & 1) != 0, *t, actions);
            }
            *t += 100;
            epd.on_gpio(16, true, *t, actions); // CL rising edge latches byte
            *t += 100;
            epd.on_gpio(16, false, *t, actions);
            *t += 100;
        };

    // Power on panel and start frame (SPV falling edge)
    epd.on_gpio(46, true, t, &mut actions);
    t += 100;
    epd.on_gpio(17, false, t, &mut actions);
    t += 100;
    epd.on_gpio(17, true, t, &mut actions);
    t += 100;

    // Clock in 2 rows (width 8 -> 2 bytes per row at 2bpp), code 0x55 = darken every pixel
    for _row in 0..2 {
        epd.on_gpio(13, false, t, &mut actions); // SPH low resets column
        t += 50;
        epd.on_gpio(13, true, t, &mut actions);
        drive_byte(&mut epd, 0x55, &mut t, &mut actions);
        drive_byte(&mut epd, 0x55, &mut t, &mut actions);
        epd.on_gpio(18, true, t, &mut actions); // CKV rising commits row
        t += 100;
        epd.on_gpio(18, false, t, &mut actions);
        t += 100;
    }

    let snap = epd.snapshot();
    assert!(snap.state["frame_passes"].as_u64().unwrap() >= 1);
    assert!(epd.framebuffer().unwrap().refresh_count >= 1);
    assert!(epd.framebuffer().unwrap().generation >= 1);
}

#[test]
fn uc8279c_deep_sleep_and_wake() {
    let mut epd = Uc8279c::new(
        "epd".into(),
        8,
        2,
        21,
        14,
        13,
        Some(45),
        Some(PinRef::Mcu(47)),
        Some(PinRef::Mcu(48)),
        None,
    );
    let mut actions = Vec::new();
    assert_eq!(epd.snapshot().state["deep_sleep"], false);

    // Send DEEP_SLEEP (0x07, 0xA5)
    send_spi(&mut epd, 14, false, vec![0x07], 1_000, &mut actions);
    send_spi(&mut epd, 14, true, vec![0xA5], 2_000, &mut actions);
    assert_eq!(epd.snapshot().state["deep_sleep"], true);

    // Send POWER_ON (0x04) to wake
    send_spi(&mut epd, 14, false, vec![0x04], 3_000, &mut actions);
    assert_eq!(epd.snapshot().state["deep_sleep"], false);
}
