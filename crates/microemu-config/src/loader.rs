use crate::schema::{BoardConfig, PeripheralSpec, StorageConfig};
use anyhow::{Context, Result, bail};
use microemu_core::{CpuBackend, PinRef};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub fn parse_board_toml(content: &str) -> Result<BoardConfig> {
    toml::from_str(content).context("parsing board TOML configuration")
}

pub fn load_board_file(path: &Path) -> Result<BoardConfig> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading board config '{}'", path.display()))?;
    parse_board_toml(&text).with_context(|| format!("parsing board config '{}'", path.display()))
}

/// Discover all `.toml` board definitions inside a directory (sorted by board id).
pub fn discover_boards(dir: &Path) -> Result<Vec<(PathBuf, BoardConfig)>> {
    let mut boards = Vec::new();
    if !dir.exists() {
        return Ok(boards);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            let cfg = load_board_file(&path)?;
            boards.push((path, cfg));
        }
    }
    boards.sort_by(|a, b| a.1.board.id.cmp(&b.1.board.id));
    Ok(boards)
}

/// Validate a `BoardConfig` against a target `CpuBackend`:
/// - unique peripheral IDs
/// - all referenced I2C/SPI/UART/I2S buses exist
/// - all native MCU GPIOs are valid for the target CPU
/// - no duplicate `(i2c_bus, address)` collisions
/// - no duplicate SPI chip-select pin collisions
/// - all virtual expander pin references point to declared PMIC/IO-expander peripherals
pub fn validate_board(cfg: &BoardConfig, cpu: &dyn CpuBackend) -> Result<()> {
    if cfg.soc.chip.to_ascii_lowercase() != cpu.descriptor().id {
        bail!(
            "board '{}' targets SoC '{}', but backend is '{}'",
            cfg.board.id,
            cfg.soc.chip,
            cpu.descriptor().id
        );
    }

    // Validate buses
    for (name, b) in &cfg.buses.i2c {
        cpu.validate_gpio(b.sda)
            .with_context(|| format!("I2C bus '{name}' SDA"))?;
        cpu.validate_gpio(b.scl)
            .with_context(|| format!("I2C bus '{name}' SCL"))?;
    }
    for (name, b) in &cfg.buses.spi {
        cpu.validate_gpio(b.sclk)
            .with_context(|| format!("SPI bus '{name}' SCLK"))?;
        for (lbl, p) in [
            ("MOSI", b.mosi),
            ("MISO", b.miso),
            ("IO0", b.io0),
            ("IO1", b.io1),
            ("IO2", b.io2),
            ("IO3", b.io3),
        ] {
            if let Some(pin) = p {
                cpu.validate_gpio(pin)
                    .with_context(|| format!("SPI bus '{name}' {lbl}"))?;
            }
        }
    }
    for (name, b) in &cfg.buses.uart {
        cpu.validate_gpio(b.tx)
            .with_context(|| format!("UART bus '{name}' TX"))?;
        cpu.validate_gpio(b.rx)
            .with_context(|| format!("UART bus '{name}' RX"))?;
    }
    for (name, b) in &cfg.buses.i2s {
        for (lbl, p) in [
            ("MCLK", b.mclk),
            ("BCLK", b.bclk),
            ("WS", b.ws),
            ("DOUT", b.data_out),
            ("DIN", b.data_in),
        ] {
            if let Some(pin) = p {
                cpu.validate_gpio(pin)
                    .with_context(|| format!("I2S bus '{name}' {lbl}"))?;
            }
        }
    }

    // Collect peripheral IDs and expander IDs
    let mut ids = HashSet::new();
    let mut expanders = HashSet::new();
    for p in &cfg.peripherals {
        if !ids.insert(p.id.clone()) {
            bail!("duplicate peripheral id '{}'", p.id);
        }
        if matches!(
            p.spec,
            PeripheralSpec::M5pm1 { .. }
                | PeripheralSpec::M5ioe1 { .. }
                | PeripheralSpec::Aw9523 { .. }
                | PeripheralSpec::Axp2101 { .. }
        ) {
            expanders.insert(p.id.clone());
        }
    }

    let check_pin = |pin: &PinRef, ctx: &str| -> Result<()> {
        match pin {
            PinRef::Mcu(g) => cpu.validate_gpio(*g).with_context(|| ctx.to_string()),
            PinRef::Expander { device, .. } => {
                if !expanders.contains(device) {
                    bail!("{ctx}: virtual pin references unknown expander/PMIC '{device}'");
                }
                Ok(())
            }
        }
    };

    let mut i2c_addrs: HashMap<(String, u8), String> = HashMap::new();
    let mut spi_cs_pins: HashMap<u8, String> = HashMap::new();

    // Validate storage
    for s in &cfg.storage {
        match s {
            StorageConfig::SdSpi {
                id,
                spi_bus,
                cs,
                cd,
                power,
                ..
            } => {
                if !cfg.buses.spi.contains_key(spi_bus) {
                    bail!("storage '{id}' references unknown SPI bus '{spi_bus}'");
                }
                cpu.validate_gpio(*cs)?;
                if let Some(prev) = spi_cs_pins.insert(*cs, format!("storage:{id}")) {
                    bail!("SPI CS conflict on GPIO {cs} between '{prev}' and 'storage:{id}'");
                }
                if let Some(p) = cd {
                    check_pin(p, &format!("storage '{id}' cd"))?;
                }
                if let Some(p) = power {
                    check_pin(p, &format!("storage '{id}' power"))?;
                }
            }
            StorageConfig::Sdmmc {
                id,
                clk,
                cmd,
                d0,
                d1,
                d2,
                d3,
                cd,
                ..
            } => {
                for g in [*clk, *cmd, *d0] {
                    cpu.validate_gpio(g)?;
                }
                for g in [*d1, *d2, *d3].into_iter().flatten() {
                    cpu.validate_gpio(g)?;
                }
                if let Some(p) = cd {
                    check_pin(p, &format!("storage '{id}' cd"))?;
                }
            }
        }
    }

    let mut check_i2c = |bus: &str, addr: u8, pid: &str| -> Result<()> {
        if !cfg.buses.i2c.contains_key(bus) {
            bail!("peripheral '{pid}' references unknown I2C bus '{bus}'");
        }
        if addr > 0x7F {
            bail!("peripheral '{pid}' has invalid 7-bit I2C address 0x{addr:02X}");
        }
        if let Some(prev) = i2c_addrs.insert((bus.to_string(), addr), pid.to_string()) {
            bail!(
                "I2C address conflict on bus '{bus}' at 0x{addr:02X} between '{prev}' and '{pid}'"
            );
        }
        Ok(())
    };

    let mut check_spi = |bus: &str, cs: u8, pid: &str| -> Result<()> {
        if !cfg.buses.spi.contains_key(bus) {
            bail!("peripheral '{pid}' references unknown SPI bus '{bus}'");
        }
        cpu.validate_gpio(cs)
            .with_context(|| format!("peripheral '{pid}' SPI CS"))?;
        if let Some(prev) = spi_cs_pins.insert(cs, pid.to_string()) {
            bail!("SPI CS conflict on GPIO {cs} between '{prev}' and '{pid}'");
        }
        Ok(())
    };

    for p in &cfg.peripherals {
        let pid = p.id.as_str();
        match &p.spec {
            PeripheralSpec::Ed047tc1 {
                data_pins,
                pwr,
                spv,
                ckv,
                sph,
                oe,
                le,
                cl,
                ..
            } => {
                for &g in data_pins {
                    cpu.validate_gpio(g)?;
                }
                for pin in [pwr, spv, ckv, sph, oe, le, cl] {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Ssd1677 {
                spi_bus,
                cs,
                dc,
                rst,
                busy,
                power,
                ..
            }
            | PeripheralSpec::Ed2208 {
                spi_bus,
                cs,
                dc,
                rst,
                busy,
                power,
                ..
            }
            | PeripheralSpec::Uc8279c {
                spi_bus,
                cs,
                dc,
                rst,
                busy,
                power,
                ..
            } => {
                check_spi(spi_bus, *cs, pid)?;
                cpu.validate_gpio(*dc)?;
                for pin in [rst, busy, power].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Co5300 {
                spi_bus,
                cs,
                te,
                rst,
                power,
                ..
            } => {
                check_spi(spi_bus, *cs, pid)?;
                for pin in [te, rst, power].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Ili9342c {
                spi_bus,
                cs,
                dc,
                rst,
                backlight,
                ..
            } => {
                check_spi(spi_bus, *cs, pid)?;
                cpu.validate_gpio(*dc)?;
                for pin in [rst, backlight].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Gt911 {
                i2c_bus,
                address,
                int,
                rst,
                ..
            }
            | PeripheralSpec::Ft6336 {
                i2c_bus,
                address,
                int,
                rst,
                ..
            }
            | PeripheralSpec::Gslx680 {
                i2c_bus,
                address,
                int,
                rst,
                ..
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                for pin in [int, rst].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Cst820 {
                i2c_bus,
                address,
                int,
                rst,
                also_cst9217_addr,
                ..
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                if let Some(a2) = also_cst9217_addr {
                    check_i2c(i2c_bus, *a2, pid)?;
                }
                for pin in [int, rst].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Si12t {
                i2c_bus, address, ..
            }
            | PeripheralSpec::M5pm1 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Axp2101 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Ip2315 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Cw2015 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Ina226 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::M5ioe1 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Aw9523 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Bmm150 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Sht40 {
                i2c_bus, address, ..
            }
            | PeripheralSpec::Ltr553 {
                i2c_bus, address, ..
            } => {
                check_i2c(i2c_bus, *address, pid)?;
            }
            PeripheralSpec::Bm8563 {
                i2c_bus,
                address,
                int,
            }
            | PeripheralSpec::Rx8130 {
                i2c_bus,
                address,
                int,
            }
            | PeripheralSpec::Bq27220 {
                i2c_bus,
                address,
                int,
                ..
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                if let Some(pin) = int {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Bmi270 {
                i2c_bus,
                address,
                int1,
            }
            | PeripheralSpec::Lsm6ds3 {
                i2c_bus,
                address,
                int1,
                ..
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                if let Some(pin) = int1 {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::BatteryAdc {
                adc_pin,
                chg_stat_pin,
                ..
            } => {
                cpu.validate_gpio(*adc_pin)?;
                if let Some(g) = chg_stat_pin {
                    cpu.validate_gpio(*g)?;
                }
            }
            PeripheralSpec::Es8311 {
                i2c_bus,
                address,
                i2s_bus,
                power,
                pa_en,
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                if !cfg.buses.i2s.contains_key(i2s_bus) {
                    bail!("peripheral '{pid}' references unknown I2S bus '{i2s_bus}'");
                }
                for pin in [power, pa_en].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Es7210 {
                i2c_bus,
                address,
                i2s_bus,
                power,
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                if !cfg.buses.i2s.contains_key(i2s_bus) {
                    bail!("peripheral '{pid}' references unknown I2S bus '{i2s_bus}'");
                }
                if let Some(pin) = power {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Aw88298 {
                i2c_bus,
                address,
                i2s_bus,
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                if !cfg.buses.i2s.contains_key(i2s_bus) {
                    bail!("peripheral '{pid}' references unknown I2S bus '{i2s_bus}'");
                }
            }
            PeripheralSpec::PdmMic { i2s_bus, power } => {
                if !cfg.buses.i2s.contains_key(i2s_bus) {
                    bail!("peripheral '{pid}' references unknown I2S bus '{i2s_bus}'");
                }
                if let Some(pin) = power {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Buzzer { pin }
            | PeripheralSpec::PwmOutput { pin, .. }
            | PeripheralSpec::Button { pin, .. } => {
                check_pin(pin, pid)?;
            }
            PeripheralSpec::RgbCompositeLed { red, green, blue } => {
                for pin in [red, green, blue].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Sx1262 {
                spi_bus,
                cs,
                busy,
                dio1,
                rst,
                power,
                ant_sw,
            } => {
                check_spi(spi_bus, *cs, pid)?;
                for pin in [busy, dio1, rst, power, ant_sw].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::St25r3916 {
                i2c_bus,
                address,
                int,
                power,
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                for pin in [int, power].into_iter().flatten() {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::IrTransceiver { tx_pin, rx_pin } => {
                if let Some(g) = tx_pin {
                    cpu.validate_gpio(*g)?;
                }
                if let Some(g) = rx_pin {
                    cpu.validate_gpio(*g)?;
                }
            }
            PeripheralSpec::Scs0009Bus {
                uart_bus, power, ..
            } => {
                if !cfg.buses.uart.contains_key(uart_bus) {
                    bail!("peripheral '{pid}' references unknown UART bus '{uart_bus}'");
                }
                if let Some(pin) = power {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Ws2812 { pin, .. } => {
                cpu.validate_gpio(*pin)?;
            }
            PeripheralSpec::Lm3630a {
                i2c_bus,
                address,
                enable_pin,
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                if let Some(pin) = enable_pin {
                    check_pin(pin, pid)?;
                }
            }
            PeripheralSpec::Gc0308 {
                i2c_bus,
                address,
                data_pins,
                pclk,
                vsync,
                href,
                xclk,
                rst,
                ..
            } => {
                check_i2c(i2c_bus, *address, pid)?;
                for &g in data_pins {
                    cpu.validate_gpio(g)?;
                }
                for g in [*pclk, *vsync, *href] {
                    cpu.validate_gpio(g)?;
                }
                if let Some(g) = xclk {
                    cpu.validate_gpio(*g)?;
                }
                if let Some(pin) = rst {
                    check_pin(pin, pid)?;
                }
            }
        }
    }

    Ok(())
}
