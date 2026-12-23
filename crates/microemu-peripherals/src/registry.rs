use crate::actuator::{Button, Lm3630a, PwmOutput, RgbCompositeLed, Scs0009Bus, Ws2812};
use crate::audio::{Aw88298, Buzzer, Es7210, Es8311, PdmMic};
use crate::camera::Gc0308;
use crate::display::{Co5300, Ed047tc1, Ed2208, Ili9342c, Ssd1677, Uc8279c};
use crate::expander::{Aw9523, M5ioe1};
use crate::pmic::{Axp2101, Bq27220, Cw2015, Ina226, Ip2315, M5pm1};
use crate::rtc::{Bm8563, Rx8130};
use crate::sensor::{BatteryAdc, Bmi270, Bmm150, Lsm6ds3, Ltr553, Sht40};
use crate::touch::{Cst820, Ft6336, Gslx680, Gt911, Si12t};
use crate::wireless::{IrTransceiver, St25r3916, Sx1262};
use anyhow::{Context, Result};
use microemu_config::{BusMap, PeripheralConfig, PeripheralSpec};
use microemu_core::Peripheral;

/// Instantiate a concrete `Peripheral` from a declarative TOML `PeripheralConfig` + `BusMap`.
pub fn build_peripheral(cfg: &PeripheralConfig, buses: &BusMap) -> Result<Box<dyn Peripheral>> {
    let id = cfg.id.clone();
    let get_i2c = |name: &str| {
        buses
            .i2c
            .get(name)
            .with_context(|| format!("peripheral '{id}': missing I2C bus '{name}'"))
    };
    let get_spi = |name: &str| {
        buses
            .spi
            .get(name)
            .with_context(|| format!("peripheral '{id}': missing SPI bus '{name}'"))
    };
    let get_uart = |name: &str| {
        buses
            .uart
            .get(name)
            .with_context(|| format!("peripheral '{id}': missing UART bus '{name}'"))
    };
    let get_i2s = |name: &str| {
        buses
            .i2s
            .get(name)
            .with_context(|| format!("peripheral '{id}': missing I2S bus '{name}'"))
    };

    let dev: Box<dyn Peripheral> = match &cfg.spec {
        PeripheralSpec::Ed047tc1 {
            width,
            height,
            data_pins,
            pwr,
            spv,
            ckv,
            sph,
            oe,
            le,
            cl,
        } => Box::new(Ed047tc1::new(
            id,
            *width,
            *height,
            *data_pins,
            pwr.clone(),
            spv.clone(),
            ckv.clone(),
            sph.clone(),
            oe.clone(),
            le.clone(),
            cl.clone(),
        )),
        PeripheralSpec::Ssd1677 {
            spi_bus,
            width,
            height,
            cs,
            dc,
            rst,
            busy,
            power,
        } => {
            let b = get_spi(spi_bus)?;
            Box::new(Ssd1677::new(
                id,
                *width,
                *height,
                *cs,
                *dc,
                b.sclk,
                b.mosi,
                rst.clone(),
                busy.clone(),
                power.clone(),
            ))
        }
        PeripheralSpec::Ed2208 {
            spi_bus,
            width,
            height,
            cs,
            dc,
            rst,
            busy,
            power,
        } => {
            let b = get_spi(spi_bus)?;
            Box::new(Ed2208::new(
                id,
                *width,
                *height,
                *cs,
                *dc,
                b.sclk,
                b.mosi,
                rst.clone(),
                busy.clone(),
                power.clone(),
            ))
        }
        PeripheralSpec::Uc8279c {
            spi_bus,
            width,
            height,
            cs,
            dc,
            rst,
            busy,
            power,
        } => {
            let b = get_spi(spi_bus)?;
            Box::new(Uc8279c::new(
                id,
                *width,
                *height,
                *cs,
                *dc,
                b.sclk,
                b.mosi,
                rst.clone(),
                busy.clone(),
                power.clone(),
            ))
        }
        PeripheralSpec::Co5300 {
            spi_bus,
            width,
            height,
            cs,
            offset_x,
            offset_y,
            te,
            rst,
            power,
            round,
        } => {
            let b = get_spi(spi_bus)?;
            Box::new(Co5300::new(
                id,
                *width,
                *height,
                *offset_x,
                *offset_y,
                *round,
                *cs,
                b.sclk,
                b.io0.or(b.mosi),
                b.io1.or(b.miso),
                b.io2,
                b.io3,
                te.clone(),
                rst.clone(),
                power.clone(),
            ))
        }
        PeripheralSpec::Ili9342c {
            spi_bus,
            width,
            height,
            cs,
            dc,
            rst,
            backlight,
            variant_e,
        } => {
            let b = get_spi(spi_bus)?;
            Box::new(Ili9342c::new(
                id,
                *width,
                *height,
                *cs,
                *dc,
                b.sclk,
                b.mosi,
                b.miso,
                rst.clone(),
                backlight.clone(),
                *variant_e,
            ))
        }
        PeripheralSpec::Gt911 {
            i2c_bus,
            address,
            width,
            height,
            int,
            rst,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Gt911::new(
                id,
                *address,
                b.sda,
                b.scl,
                *width,
                *height,
                int.clone(),
                rst.clone(),
            ))
        }
        PeripheralSpec::Ft6336 {
            i2c_bus,
            address,
            width,
            height,
            int,
            rst,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Ft6336::new(
                id,
                *address,
                b.sda,
                b.scl,
                *width,
                *height,
                int.clone(),
                rst.clone(),
            ))
        }
        PeripheralSpec::Cst820 {
            i2c_bus,
            address,
            width,
            height,
            int,
            rst,
            ..
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Cst820::new(
                id,
                *address,
                b.sda,
                b.scl,
                *width,
                *height,
                int.clone(),
                rst.clone(),
            ))
        }
        PeripheralSpec::Gslx680 {
            i2c_bus,
            address,
            width,
            height,
            int,
            rst,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Gslx680::new(
                id,
                *address,
                b.sda,
                b.scl,
                *width,
                *height,
                int.clone(),
                rst.clone(),
            ))
        }
        PeripheralSpec::Si12t {
            i2c_bus,
            address,
            zones,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Si12t::new(id, *address, b.sda, b.scl, *zones))
        }
        PeripheralSpec::M5pm1 {
            i2c_bus,
            address,
            battery_mv,
            battery_capacity_mah,
            vbus_present,
            frontlight_pwm_ch,
            red_led_en,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(M5pm1::new(
                id,
                *address,
                b.sda,
                b.scl,
                *battery_mv,
                *battery_capacity_mah,
                *vbus_present,
                *frontlight_pwm_ch,
                *red_led_en,
            ))
        }
        PeripheralSpec::Axp2101 {
            i2c_bus,
            address,
            battery_mv,
            vbus_present,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Axp2101::new(
                id,
                *address,
                b.sda,
                b.scl,
                *battery_mv,
                *vbus_present,
            ))
        }
        PeripheralSpec::Ip2315 {
            i2c_bus,
            address,
            charging,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Ip2315::new(id, *address, b.sda, b.scl, *charging))
        }
        PeripheralSpec::Cw2015 {
            i2c_bus,
            address,
            battery_mv,
            percent,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Cw2015::new(
                id,
                *address,
                b.sda,
                b.scl,
                *battery_mv,
                *percent,
            ))
        }
        PeripheralSpec::Bq27220 {
            i2c_bus,
            address,
            battery_mv,
            percent,
            design_capacity_mah,
            charging,
            int,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Bq27220::new(
                id,
                *address,
                b.sda,
                b.scl,
                *battery_mv,
                *percent,
                *design_capacity_mah,
                *charging,
                int.clone(),
            ))
        }
        PeripheralSpec::Ina226 {
            i2c_bus,
            address,
            bus_mv,
            current_ma,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Ina226::new(
                id,
                *address,
                b.sda,
                b.scl,
                *bus_mv,
                *current_ma,
            ))
        }
        PeripheralSpec::M5ioe1 {
            i2c_bus,
            address,
            neopixel_count,
            uid,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(M5ioe1::new(
                id,
                *address,
                b.sda,
                b.scl,
                *neopixel_count,
                *uid,
            ))
        }
        PeripheralSpec::Aw9523 { i2c_bus, address } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Aw9523::new(id, *address, b.sda, b.scl))
        }
        PeripheralSpec::Bm8563 {
            i2c_bus,
            address,
            int,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Bm8563::new(id, *address, b.sda, b.scl, int.clone()))
        }
        PeripheralSpec::Rx8130 {
            i2c_bus,
            address,
            int,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Rx8130::new(id, *address, b.sda, b.scl, int.clone()))
        }
        PeripheralSpec::Bmi270 {
            i2c_bus,
            address,
            int1,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Bmi270::new(id, *address, b.sda, b.scl, int1.clone()))
        }
        PeripheralSpec::Lsm6ds3 {
            i2c_bus,
            address,
            who_am_i,
            int1,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Lsm6ds3::new(
                id,
                *address,
                b.sda,
                b.scl,
                *who_am_i,
                int1.clone(),
            ))
        }
        PeripheralSpec::Bmm150 { i2c_bus, address } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Bmm150::new(id, *address, b.sda, b.scl))
        }
        PeripheralSpec::Sht40 {
            i2c_bus,
            address,
            temp_c,
            humidity_pct,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Sht40::new(
                id,
                *address,
                b.sda,
                b.scl,
                *temp_c,
                *humidity_pct,
            ))
        }
        PeripheralSpec::Ltr553 {
            i2c_bus,
            address,
            lux,
            proximity,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Ltr553::new(id, *address, b.sda, b.scl, *lux, *proximity))
        }
        PeripheralSpec::BatteryAdc {
            adc_pin,
            divider,
            battery_mv,
            chg_stat_pin,
            chg_stat_active_high,
            charging,
        } => Box::new(BatteryAdc::new(
            id,
            *adc_pin,
            *divider,
            *battery_mv,
            *chg_stat_pin,
            *chg_stat_active_high,
            *charging,
        )),
        PeripheralSpec::Es8311 {
            i2c_bus,
            address,
            i2s_bus,
            power,
            pa_en,
        } => {
            let i2c = get_i2c(i2c_bus)?;
            let i2s = get_i2s(i2s_bus)?;
            Box::new(Es8311::new(
                id,
                *address,
                i2c.sda,
                i2c.scl,
                i2s.data_out,
                i2s.data_in,
                power.clone(),
                pa_en.clone(),
            ))
        }
        PeripheralSpec::Es7210 {
            i2c_bus,
            address,
            i2s_bus,
            power,
        } => {
            let i2c = get_i2c(i2c_bus)?;
            let i2s = get_i2s(i2s_bus)?;
            Box::new(Es7210::new(
                id,
                *address,
                i2c.sda,
                i2c.scl,
                i2s.data_in,
                power.clone(),
            ))
        }
        PeripheralSpec::Aw88298 {
            i2c_bus,
            address,
            i2s_bus,
        } => {
            let i2c = get_i2c(i2c_bus)?;
            let i2s = get_i2s(i2s_bus)?;
            Box::new(Aw88298::new(id, *address, i2c.sda, i2c.scl, i2s.data_out))
        }
        PeripheralSpec::PdmMic { i2s_bus, power } => {
            let i2s = get_i2s(i2s_bus)?;
            Box::new(PdmMic::new(id, i2s.data_in, power.clone()))
        }
        PeripheralSpec::Buzzer { pin } => Box::new(Buzzer::new(id, pin.clone())),
        PeripheralSpec::Sx1262 {
            spi_bus,
            cs,
            busy,
            dio1,
            rst,
            power,
            ant_sw,
        } => {
            let b = get_spi(spi_bus)?;
            Box::new(Sx1262::new(
                id,
                *cs,
                b.sclk,
                b.mosi,
                b.miso,
                busy.clone(),
                dio1.clone(),
                rst.clone(),
                power.clone(),
                ant_sw.clone(),
            ))
        }
        PeripheralSpec::St25r3916 {
            i2c_bus,
            address,
            int,
            power,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(St25r3916::new(
                id,
                *address,
                b.sda,
                b.scl,
                int.clone(),
                power.clone(),
            ))
        }
        PeripheralSpec::IrTransceiver { tx_pin, rx_pin } => {
            Box::new(IrTransceiver::new(id, *tx_pin, *rx_pin))
        }
        PeripheralSpec::Scs0009Bus {
            uart_bus,
            power,
            servos,
        } => {
            let u = get_uart(uart_bus)?;
            Box::new(Scs0009Bus::new(
                id,
                u.tx,
                u.rx,
                u.baud,
                power.clone(),
                servos,
            ))
        }
        PeripheralSpec::Ws2812 { pin, count } => Box::new(Ws2812::new(id, *pin, *count)),
        PeripheralSpec::Lm3630a {
            i2c_bus,
            address,
            enable_pin,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Lm3630a::new(id, *address, b.sda, b.scl, enable_pin.clone()))
        }
        PeripheralSpec::PwmOutput {
            pin,
            role,
            active_low,
        } => Box::new(PwmOutput::new(id, pin.clone(), role.clone(), *active_low)),
        PeripheralSpec::RgbCompositeLed { red, green, blue } => Box::new(RgbCompositeLed::new(
            id,
            red.clone(),
            green.clone(),
            blue.clone(),
        )),
        PeripheralSpec::Button { pin, active_high } => Box::new(Button::new(
            id,
            cfg.label.clone(),
            pin.clone(),
            *active_high,
        )),
        PeripheralSpec::Gc0308 {
            i2c_bus,
            address,
            data_pins,
            pclk,
            vsync,
            href,
            xclk,
            rst,
            width,
            height,
        } => {
            let b = get_i2c(i2c_bus)?;
            Box::new(Gc0308::new(
                id,
                *address,
                b.sda,
                b.scl,
                *data_pins,
                *pclk,
                *vsync,
                *href,
                *xclk,
                rst.clone(),
                *width,
                *height,
            ))
        }
    };
    Ok(dev)
}
