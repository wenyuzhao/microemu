use crate::boards::{ALL_BOARDS, BoardSpec, ExpanderKind, I2cBusSpec, PinRef, find_board};
use alloc::{string::String, vec::Vec};
use esp_hal::{
    Blocking,
    delay::Delay,
    gpio::{AnyPin, DriveMode, Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::{Config as I2cConfig, I2c},
    peripherals::{I2C0, I2C1},
    time::Rate,
};

pub const MAX_DISPLAY_TEXT: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternMode {
    Bars,
    Checker,
    Boxes,
    Fill,
    Testcard,
    Text,
    Image,
    Photo,
    Uploaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayRefreshMode {
    Full,
    Partial,
    Gray4,
}

pub struct DisplayState {
    pub initialized: bool,
    pub mode: PatternMode,
    pub refresh_mode: DisplayRefreshMode,
    pub brightness: u8,
    pub sleeping: bool,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub width: u16,
    pub height: u16,
    pub text: [u8; MAX_DISPLAY_TEXT],
    pub text_len: usize,
    pub upload_w: u16,
    pub upload_h: u16,
    pub upload_expected: usize,
    pub upload_buf: Vec<u8>,
}

impl DisplayState {
    pub fn set_text(&mut self, text: &str) {
        let mut n = 0usize;
        for b in text.bytes() {
            if n >= MAX_DISPLAY_TEXT {
                break;
            }
            if (0x20..=0x7E).contains(&b) {
                self.text[n] = b;
                n += 1;
            }
        }
        self.text_len = n;
    }

    pub fn text_bytes(&self) -> &[u8] {
        &self.text[..self.text_len]
    }
}

pub struct AudioState {
    pub sample_rate: u32,
    pub tx_freq_hz: u32,
    pub tx_samples: Vec<i16>,
    pub rx_samples: Vec<i16>,
    pub rx_rms: u32,
    pub rx_peak: u16,
}

pub struct SdState {
    pub initialized: bool,
    pub is_sdhc: bool,
    pub rca: u32,
    pub sector_count: u32,
    pub fat_lba: u32,
    pub data_lba: u32,
    pub sec_per_clus: u8,
    pub root_clus: u32,
    pub is_sdmmc: bool,
}

pub struct CameraState {
    pub captured: bool,
    pub width: u16,
    pub height: u16,
    pub bytes_received: u32,
    pub unique_colors: u32,
}

pub struct BoardContext {
    pub board: &'static BoardSpec,
    pub delay: Delay,
    pub display: DisplayState,
    pub audio: AudioState,
    pub sd: SdState,
    pub camera: CameraState,
    pub last_lora_rx: Vec<u8>,
}

impl BoardContext {
    pub fn new(board: &'static BoardSpec) -> Self {
        Self {
            board,
            delay: Delay::new(),
            display: DisplayState {
                initialized: false,
                mode: PatternMode::Bars,
                refresh_mode: DisplayRefreshMode::Full,
                brightness: 255,
                sleeping: false,
                r: 0,
                g: 180,
                b: 255,
                width: board.display.width,
                height: board.display.height,
                text: [0u8; MAX_DISPLAY_TEXT],
                text_len: 0,
                upload_w: 0,
                upload_h: 0,
                upload_expected: 0,
                upload_buf: Vec::new(),
            },
            audio: AudioState {
                sample_rate: 16_000,
                tx_freq_hz: 0,
                tx_samples: Vec::new(),
                rx_samples: Vec::new(),
                rx_rms: 0,
                rx_peak: 0,
            },
            sd: SdState {
                initialized: false,
                is_sdhc: false,
                rca: 0,
                sector_count: 0,
                fat_lba: 0,
                data_lba: 0,
                sec_per_clus: 0,
                root_clus: 2,
                is_sdmmc: false,
            },
            camera: CameraState {
                captured: false,
                width: 0,
                height: 0,
                bytes_received: 0,
                unique_colors: 0,
            },
            last_lora_rx: Vec::new(),
        }
    }

    pub fn select_board(&mut self, id: &str) -> Result<(), &'static str> {
        let Some(b) = find_board(id) else {
            return Err("unknown board id");
        };
        self.switch_to(b);
        Ok(())
    }

    pub fn switch_to(&mut self, b: &'static BoardSpec) {
        self.board = b;
        self.display.initialized = false;
        self.display.refresh_mode = DisplayRefreshMode::Full;
        self.display.brightness = 255;
        self.display.sleeping = false;
        self.display.width = b.display.width;
        self.display.height = b.display.height;
        self.display.text_len = 0;
        self.display.upload_w = 0;
        self.display.upload_h = 0;
        self.display.upload_expected = 0;
        self.display.upload_buf.clear();
        self.camera.captured = false;
        self.camera.bytes_received = 0;
        self.camera.unique_colors = 0;
        self.sd = SdState {
            initialized: false,
            is_sdhc: false,
            rca: 0,
            sector_count: 0,
            fat_lba: 0,
            data_lba: 0,
            sec_per_clus: 0,
            root_clus: 2,
            is_sdmmc: false,
        };
    }

    pub fn i2c_bus(&self, bus_idx: u8) -> Option<I2cBusSpec> {
        self.board.i2c.get(bus_idx as usize).copied().flatten()
    }

    pub fn with_i2c<R>(
        &self,
        bus_spec: I2cBusSpec,
        f: impl FnOnce(&mut I2c<'_, Blocking>) -> R,
    ) -> Result<R, String> {
        let cfg = I2cConfig::default().with_frequency(Rate::from_hz(bus_spec.freq_hz));
        // SAFETY: Short-lived dynamic peripheral routing per board transaction.
        unsafe {
            let sda = AnyPin::steal(bus_spec.sda);
            let scl = AnyPin::steal(bus_spec.scl);
            let mut i2c = if bus_spec.port == 0 {
                I2c::new(I2C0::steal(), cfg)
            } else {
                I2c::new(I2C1::steal(), cfg)
            }
            .map_err(|_| String::from("i2c config failed"))?
            .with_sda(sda)
            .with_scl(scl);
            Ok(f(&mut i2c))
        }
    }

    pub fn i2c_probe_spec(&self, spec: I2cBusSpec, addr: u8) -> bool {
        let res = self.with_i2c(spec, |i2c| {
            let mut tmp = [0u8; 1];
            i2c.write(addr, &[]).is_ok() || i2c.read(addr, &mut tmp).is_ok()
        });
        matches!(res, Ok(true))
    }

    pub fn i2c_scan(&self, bus_idx: u8) -> Result<Vec<u8>, String> {
        let spec = self
            .i2c_bus(bus_idx)
            .ok_or_else(|| String::from("invalid i2c bus"))?;
        self.with_i2c(spec, |i2c| {
            let mut found = Vec::new();
            for addr in 0x08u8..=0x77 {
                if i2c.write(addr, &[]).is_ok() {
                    found.push(addr);
                }
            }
            found
        })
    }

    pub fn i2c_write(&self, bus_idx: u8, addr: u8, data: &[u8]) -> Result<(), String> {
        let spec = self
            .i2c_bus(bus_idx)
            .ok_or_else(|| String::from("invalid i2c bus"))?;
        self.with_i2c(spec, |i2c| i2c.write(addr, data))?
            .map_err(|_| String::from("i2c write nack/error"))
    }

    pub fn i2c_read(&self, bus_idx: u8, addr: u8, out: &mut [u8]) -> Result<(), String> {
        let spec = self
            .i2c_bus(bus_idx)
            .ok_or_else(|| String::from("invalid i2c bus"))?;
        self.with_i2c(spec, |i2c| i2c.read(addr, out))?
            .map_err(|_| String::from("i2c read nack/error"))
    }

    pub fn i2c_write_read(
        &self,
        bus_idx: u8,
        addr: u8,
        tx: &[u8],
        rx: &mut [u8],
    ) -> Result<(), String> {
        let spec = self
            .i2c_bus(bus_idx)
            .ok_or_else(|| String::from("invalid i2c bus"))?;
        self.with_i2c(spec, |i2c| i2c.write_read(addr, tx, rx))?
            .map_err(|_| String::from("i2c write_read nack/error"))
    }

    pub fn i2c_read_reg(&self, bus_idx: u8, addr: u8, reg: u8, out: &mut [u8]) -> Result<(), String> {
        self.i2c_write_read(bus_idx, addr, &[reg], out)
    }

    pub fn i2c_write_reg(&self, bus_idx: u8, addr: u8, reg: u8, data: &[u8]) -> Result<(), String> {
        let mut buf = Vec::with_capacity(1 + data.len());
        buf.push(reg);
        buf.extend_from_slice(data);
        self.i2c_write(bus_idx, addr, &buf)
    }

    pub fn i2c_read_reg16(
        &self,
        bus_idx: u8,
        addr: u8,
        reg: u16,
        out: &mut [u8],
    ) -> Result<(), String> {
        self.i2c_write_read(bus_idx, addr, &reg.to_be_bytes(), out)
    }

    pub fn i2c_write_reg16(
        &self,
        bus_idx: u8,
        addr: u8,
        reg: u16,
        data: &[u8],
    ) -> Result<(), String> {
        let mut buf = Vec::with_capacity(2 + data.len());
        buf.extend_from_slice(&reg.to_be_bytes());
        buf.extend_from_slice(data);
        self.i2c_write(bus_idx, addr, &buf)
    }

    pub fn gpio_write(&self, pin: u8, high: bool) {
        unsafe {
            let level = if high { Level::High } else { Level::Low };
            let out = Output::new(
                AnyPin::steal(pin),
                level,
                OutputConfig::default().with_drive_mode(DriveMode::PushPull),
            );
            core::mem::forget(out);
        }
    }

    pub fn gpio_read(&self, pin: u8, pull: Pull) -> bool {
        unsafe {
            let inp = Input::new(AnyPin::steal(pin), InputConfig::default().with_pull(pull));
            inp.is_high()
        }
    }

    pub fn gpio_read_raw(&self, pin: u8) -> bool {
        let gpio = esp_hal::peripherals::GPIO::regs();
        if pin < 32 {
            (gpio.in_().read().data_next().bits() & (1u32 << pin)) != 0
        } else {
            (gpio.in1().read().data_next().bits() & (1u32 << (pin - 32))) != 0
        }
    }

    pub fn expander_set_gpio(
        &self,
        kind: ExpanderKind,
        i2c_bus: u8,
        addr: u8,
        pin: u8,
        high: bool,
    ) -> Result<(), String> {
        match kind {
            ExpanderKind::M5Pm1 => {
                if pin == 5 {
                    // Synthetic LED_EN_PP at reg 0x13 bit 5 (active-low in m5pm1.rs)
                    let mut v = [0u8; 1];
                    let _ = self.i2c_read_reg(i2c_bus, addr, 0x13, &mut v);
                    if high {
                        v[0] &= !0x20;
                    } else {
                        v[0] |= 0x20;
                    }
                    return self.i2c_write_reg(i2c_bus, addr, 0x13, &v);
                }
                if pin > 4 {
                    return Err(String::from("m5pm1 gpio pin out of range (0..5)"));
                }
                let mut mode = [0u8; 1];
                let mut out = [0u8; 1];
                let _ = self.i2c_read_reg(i2c_bus, addr, 0x10, &mut mode);
                let _ = self.i2c_read_reg(i2c_bus, addr, 0x11, &mut out);
                mode[0] |= 1 << pin;
                if high {
                    out[0] |= 1 << pin;
                } else {
                    out[0] &= !(1 << pin);
                }
                self.i2c_write_reg(i2c_bus, addr, 0x10, &mode)?;
                self.i2c_write_reg(i2c_bus, addr, 0x11, &out)
            }
            ExpanderKind::M5Ioe1 => {
                if pin > 13 {
                    return Err(String::from("m5ioe1 gpio pin out of range (0..13)"));
                }
                let mut mode = [0u8; 2];
                let mut out = [0u8; 2];
                let _ = self.i2c_read_reg(i2c_bus, addr, 0x03, &mut mode);
                let _ = self.i2c_read_reg(i2c_bus, addr, 0x05, &mut out);
                let mut m = u16::from_le_bytes(mode);
                let mut o = u16::from_le_bytes(out);
                m |= 1 << pin;
                if high {
                    o |= 1 << pin;
                } else {
                    o &= !(1 << pin);
                }
                self.i2c_write_reg(i2c_bus, addr, 0x03, &m.to_le_bytes())?;
                self.i2c_write_reg(i2c_bus, addr, 0x05, &o.to_le_bytes())
            }
            ExpanderKind::Aw9523 => {
                if pin > 15 {
                    return Err(String::from("aw9523 gpio pin out of range (0..15)"));
                }
                let reg = if pin < 8 { 0x02 } else { 0x03 };
                let bit = 1u8 << (pin & 7);
                let mut out = [0u8; 1];
                let _ = self.i2c_read_reg(i2c_bus, addr, reg, &mut out);
                if high {
                    out[0] |= bit;
                } else {
                    out[0] &= !bit;
                }
                self.i2c_write_reg(i2c_bus, addr, reg, &out)
            }
        }
    }

    pub fn set_pin_ref(&self, pin: PinRef, asserted: bool) -> Result<(), String> {
        match pin {
            PinRef::Mcu(p) => {
                self.gpio_write(p, asserted);
                Ok(())
            }
            PinRef::Virt {
                kind,
                i2c_bus,
                addr,
                pin,
                active_low,
            } => {
                let level = if active_low { !asserted } else { asserted };
                self.expander_set_gpio(kind, i2c_bus, addr, pin, level)
            }
        }
    }

    pub fn set_pin_ref_raw(&self, pin: PinRef, high: bool) -> Result<(), String> {
        match pin {
            PinRef::Mcu(p) => {
                self.gpio_write(p, high);
                Ok(())
            }
            PinRef::Virt {
                kind,
                i2c_bus,
                addr,
                pin,
                ..
            } => self.expander_set_gpio(kind, i2c_bus, addr, pin, high),
        }
    }

    /// Auto-detect which of the 7 supported boards is currently running.
    pub fn auto_detect(&mut self) -> Result<&'static BoardSpec, &'static str> {
        // Order carefully from most specific signatures to more generic ones.
        // 1. seeed-sticky: I2C1 sda=1 scl=0 -> BQ27220 (0x55) + LSM6DS3 (0x6A)
        let sticky = find_board("seeed-sticky").unwrap();
        if let Some(bus1) = sticky.i2c[1]
            && self.i2c_probe_spec(bus1, 0x55)
            && self.i2c_probe_spec(bus1, 0x6A)
        {
            self.switch_to(sticky);
            return Ok(sticky);
        }
        // 2. m5-stackchan: sda=12 scl=11 -> AXP2101 (0x34) + AW9523 (0x58) + PY32 (0x6F)
        let stackchan = find_board("m5-stackchan").unwrap();
        if let Some(bus0) = stackchan.i2c[0]
            && self.i2c_probe_spec(bus0, 0x34)
            && self.i2c_probe_spec(bus0, 0x58)
        {
            self.switch_to(stackchan);
            return Ok(stackchan);
        }
        // 3. m5-stopwatch vs m5-papermono (both sda=47 scl=48 with PM1 0x6E + IOE1 0x4F)
        let stopwatch = find_board("m5-stopwatch").unwrap();
        let papermono = find_board("m5-papermono").unwrap();
        if let Some(bus0) = stopwatch.i2c[0]
            && self.i2c_probe_spec(bus0, 0x6E)
            && self.i2c_probe_spec(bus0, 0x4F)
        {
            if self.i2c_probe_spec(bus0, 0x15) && self.i2c_probe_spec(bus0, 0x18) {
                self.switch_to(stopwatch);
                return Ok(stopwatch);
            }
            if self.i2c_probe_spec(bus0, 0x38) || self.i2c_probe_spec(bus0, 0x75) {
                self.switch_to(papermono);
                return Ok(papermono);
            }
        }
        // 4. m5-papercolor: sda=3 scl=2 -> M5PM1 (0x6E) + SHT40 (0x44)
        let papercolor = find_board("m5-papercolor").unwrap();
        if let Some(bus0) = papercolor.i2c[0]
            && self.i2c_probe_spec(bus0, 0x6E)
            && self.i2c_probe_spec(bus0, 0x44)
        {
            self.switch_to(papercolor);
            return Ok(papercolor);
        }
        // 5. m5-papers3: sda=41 scl=42 -> GT911 (0x14) + BMI270 (0x68)
        let papers3 = find_board("m5-papers3").unwrap();
        if let Some(bus0) = papers3.i2c[0]
            && self.i2c_probe_spec(bus0, 0x14)
            && self.i2c_probe_spec(bus0, 0x68)
        {
            self.switch_to(papers3);
            return Ok(papers3);
        }
        // 6. eegoread-a4: sda=2 scl=1 -> CW2015 (0x62) + LM3630A (0x36)
        let eegoread = find_board("eegoread-a4").unwrap();
        if let Some(bus0) = eegoread.i2c[0]
            && self.i2c_probe_spec(bus0, 0x62)
            && self.i2c_probe_spec(bus0, 0x36)
        {
            self.switch_to(eegoread);
            return Ok(eegoread);
        }
        Err("no matching board detected on I2C buses")
    }

    pub fn board_list_json() -> String {
        let mut s = String::from("[");
        for (i, b) in ALL_BOARDS.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('"');
            s.push_str(b.id);
            s.push('"');
        }
        s.push(']');
        s
    }
}
