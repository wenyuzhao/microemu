#![allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpanderKind {
    M5Pm1,
    M5Ioe1,
    Aw9523,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinRef {
    Mcu(u8),
    Virt {
        kind: ExpanderKind,
        i2c_bus: u8,
        addr: u8,
        pin: u8,
        active_low: bool,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct I2cBusSpec {
    pub port: u8,
    pub sda: u8,
    pub scl: u8,
    pub freq_hz: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct SpiBusSpec {
    pub sclk: u8,
    pub mosi: Option<u8>,
    pub miso: Option<u8>,
    pub io2: Option<u8>,
    pub io3: Option<u8>,
    pub three_wire: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct I2sBusSpec {
    pub mclk: Option<u8>,
    pub bclk: Option<u8>,
    pub ws: u8,
    pub dout: Option<u8>,
    pub din: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct UartBusSpec {
    pub tx: u8,
    pub rx: u8,
    pub baud: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayKind {
    Co5300,
    Ssd1677,
    Ed2208,
    Ili9342c,
    Ed047tc1,
    Uc8279c,
}

#[derive(Debug, Clone, Copy)]
pub struct DisplaySpec {
    pub kind: DisplayKind,
    pub spi: Option<SpiBusSpec>,
    pub width: u16,
    pub height: u16,
    pub offset_x: u16,
    pub offset_y: u16,
    pub cs: Option<u8>,
    pub dc: Option<u8>,
    pub rst: Option<PinRef>,
    pub busy: Option<u8>,
    pub power: Option<PinRef>,
    pub te: Option<u8>,
    // ED047TC1 parallel pins
    pub par_pwr: Option<u8>,
    pub par_spv: Option<u8>,
    pub par_ckv: Option<u8>,
    pub par_sph: Option<u8>,
    pub par_oe: Option<u8>,
    pub par_le: Option<u8>,
    pub par_cl: Option<u8>,
    pub par_data: [u8; 8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchKind {
    Cst820,
    Ft6336,
    Gt911,
    Gslx680,
}

#[derive(Debug, Clone, Copy)]
pub struct TouchSpec {
    pub kind: TouchKind,
    pub i2c_bus: u8,
    pub addr: u8,
    pub width: u16,
    pub height: u16,
    pub int: Option<u8>,
    pub rst: Option<PinRef>,
    pub en: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PmicKind {
    M5Pm1,
    Axp2101,
    Cw2015,
    Bq27220,
}

#[derive(Debug, Clone, Copy)]
pub struct PmicSpec {
    pub kind: PmicKind,
    pub i2c_bus: u8,
    pub addr: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct I2cDevSpec {
    pub i2c_bus: u8,
    pub addr: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct IoeSpec {
    pub kind: ExpanderKind,
    pub i2c_bus: u8,
    pub addr: u8,
    pub neopixels: u8,
    pub uid: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtcKind {
    Rx8130,
    Bm8563,
}

#[derive(Debug, Clone, Copy)]
pub struct RtcSpec {
    pub kind: RtcKind,
    pub i2c_bus: u8,
    pub addr: u8,
    pub int: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImuKind {
    Bmi270,
    Lsm6ds3,
}

#[derive(Debug, Clone, Copy)]
pub struct ImuSpec {
    pub kind: ImuKind,
    pub i2c_bus: u8,
    pub addr: u8,
    pub int1: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct BatteryAdcSpec {
    pub adc_pin: u8,
    pub divider_x1000: u32,
    pub chg_stat_pin: u8,
    pub chg_stat_active_high: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecKind {
    Es8311,
    Aw88298,
}

#[derive(Debug, Clone, Copy)]
pub struct CodecSpec {
    pub kind: CodecKind,
    pub i2c_bus: u8,
    pub addr: u8,
    pub i2s: I2sBusSpec,
    pub power: Option<PinRef>,
    pub pa_en: Option<PinRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicKind {
    Es7210,
    Es8311,
    PdmMic,
}

#[derive(Debug, Clone, Copy)]
pub struct MicSpec {
    pub kind: MicKind,
    pub i2c_bus: Option<u8>,
    pub addr: Option<u8>,
    pub i2s: I2sBusSpec,
    pub power: Option<PinRef>,
}

#[derive(Debug, Clone, Copy)]
pub enum LedSpec {
    Ws2812 { pin: u8, count: u8 },
    Py32Neo { i2c_bus: u8, addr: u8, count: u8 },
    RgbComposite { r: PinRef, g: PinRef, b: PinRef },
    StatusPin { pin: u8 },
}

#[derive(Debug, Clone, Copy)]
pub enum FrontlightSpec {
    Lm3630a { i2c_bus: u8, addr: u8, en_pin: u8 },
    M5Pm1Pwm { i2c_bus: u8, addr: u8, ch: u8 },
}

#[derive(Debug, Clone, Copy)]
pub struct HapticSpec {
    pub i2c_bus: u8,
    pub addr: u8,
    pub ch: u8,
    pub pin: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct ButtonSpec {
    pub name: &'static str,
    pub pin: u8,
    pub active_high: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct LatchSpec {
    pub name: &'static str,
    pub pin: u8,
    pub active_low: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct LoraSpec {
    pub spi: SpiBusSpec,
    pub cs: u8,
    pub dio1: u8,
    pub busy: u8,
    pub power: Option<PinRef>,
    pub rst: Option<PinRef>,
    pub ant_sw: Option<PinRef>,
}

#[derive(Debug, Clone, Copy)]
pub struct NfcSpec {
    pub i2c_bus: u8,
    pub addr: u8,
    pub power: Option<PinRef>,
}

#[derive(Debug, Clone, Copy)]
pub struct IrSpec {
    pub tx_pin: u8,
    pub rx_pin: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct ServoBusSpec {
    pub uart: UartBusSpec,
    pub power: Option<PinRef>,
    pub ids: &'static [u8],
}

#[derive(Debug, Clone, Copy)]
pub struct CameraSpec {
    pub i2c_bus: u8,
    pub addr: u8,
    pub rst: Option<PinRef>,
    pub data_pins: [u8; 8],
    pub pclk: u8,
    pub vsync: u8,
    pub href: u8,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy)]
pub enum SdSpec {
    Spi {
        spi: SpiBusSpec,
        cs: u8,
        cd: Option<PinRef>,
        power: Option<u8>,
        power_active_low: bool,
    },
    Sdmmc {
        slot: u8,
        clk: u8,
        cmd: u8,
        d0: u8,
        d1: u8,
        d2: u8,
        d3: u8,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct BoardSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub i2c: [Option<I2cBusSpec>; 2],
    pub display: DisplaySpec,
    pub touch: Option<TouchSpec>,
    pub head_touch: Option<I2cDevSpec>,
    pub pmic: Option<PmicSpec>,
    pub charger: Option<I2cDevSpec>,
    pub power_mon: Option<I2cDevSpec>,
    pub ioe1: Option<IoeSpec>,
    pub ioe2: Option<IoeSpec>,
    pub rtc: Option<RtcSpec>,
    pub imu: Option<ImuSpec>,
    pub mag: Option<I2cDevSpec>,
    pub env: Option<I2cDevSpec>,
    pub light: Option<I2cDevSpec>,
    pub battery_adc: Option<BatteryAdcSpec>,
    pub codec: Option<CodecSpec>,
    pub mic: Option<MicSpec>,
    pub buzzer_pin: Option<u8>,
    pub led: Option<LedSpec>,
    pub frontlight: Option<FrontlightSpec>,
    pub haptic: Option<HapticSpec>,
    pub buttons: &'static [ButtonSpec],
    pub latches: &'static [LatchSpec],
    pub lora: Option<LoraSpec>,
    pub nfc: Option<NfcSpec>,
    pub ir: Option<IrSpec>,
    pub servos: Option<ServoBusSpec>,
    pub camera: Option<CameraSpec>,
    pub sd: Option<SdSpec>,
}

const STOPWATCH_BTNS: &[ButtonSpec] = &[
    ButtonSpec { name: "btn_a", pin: 1, active_high: false },
    ButtonSpec { name: "btn_b", pin: 2, active_high: false },
];

const PAPERMONO_BTNS: &[ButtonSpec] = &[
    ButtonSpec { name: "btn_a", pin: 2, active_high: false },
    ButtonSpec { name: "btn_b", pin: 3, active_high: false },
];

const PAPERCOLOR_BTNS: &[ButtonSpec] = &[
    ButtonSpec { name: "btn_c", pin: 1, active_high: false },
    ButtonSpec { name: "btn_b", pin: 9, active_high: false },
    ButtonSpec { name: "btn_a", pin: 10, active_high: false },
];

const PAPERS3_LATCHES: &[LatchSpec] = &[
    LatchSpec { name: "pwroff_pulse", pin: 44, active_low: true },
];

const EEGOREAD_BTNS: &[ButtonSpec] = &[
    ButtonSpec { name: "btn_up", pin: 5, active_high: false },
    ButtonSpec { name: "btn_down", pin: 7, active_high: false },
    ButtonSpec { name: "btn_power", pin: 8, active_high: true },
];

const EEGOREAD_LATCHES: &[LatchSpec] = &[
    LatchSpec { name: "power_latch", pin: 4, active_low: false },
];

const STICKY_BTNS: &[ButtonSpec] = &[
    ButtonSpec { name: "btn_ok", pin: 4, active_high: false },
    ButtonSpec { name: "btn_up", pin: 5, active_high: false },
    ButtonSpec { name: "btn_down", pin: 6, active_high: false },
];

const STICKY_LATCHES: &[LatchSpec] = &[
    LatchSpec { name: "touch_power", pin: 42, active_low: false },
    LatchSpec { name: "power_hold", pin: 45, active_low: false },
    LatchSpec { name: "power_lock", pin: 46, active_low: false },
    LatchSpec { name: "bat_chg_en", pin: 39, active_low: true },
];

const STACKCHAN_SERVOS: &[u8] = &[1, 2];

pub const ALL_BOARDS: &[BoardSpec] = &[
    // 1. eegoread-a4
    BoardSpec {
        id: "eegoread-a4",
        name: "EEGOREAD A4",
        i2c: [
            Some(I2cBusSpec { port: 0, sda: 2, scl: 1, freq_hz: 400_000 }),
            None,
        ],
        display: DisplaySpec {
            kind: DisplayKind::Uc8279c,
            spi: Some(SpiBusSpec { sclk: 42, mosi: Some(45), miso: None, io2: None, io3: None, three_wire: false }),
            width: 768,
            height: 552,
            offset_x: 0,
            offset_y: 0,
            cs: Some(21),
            dc: Some(14),
            rst: Some(PinRef::Mcu(13)),
            busy: Some(41),
            power: None,
            te: None,
            par_pwr: None, par_spv: None, par_ckv: None, par_sph: None, par_oe: None, par_le: None, par_cl: None, par_data: [0; 8],
        },
        touch: Some(TouchSpec {
            kind: TouchKind::Gslx680,
            i2c_bus: 0,
            addr: 0x40,
            width: 552,
            height: 768,
            int: Some(9),
            rst: Some(PinRef::Mcu(3)),
            en: None,
        }),
        head_touch: None,
        pmic: Some(PmicSpec { kind: PmicKind::Cw2015, i2c_bus: 0, addr: 0x62 }),
        charger: None,
        power_mon: None,
        ioe1: None,
        ioe2: None,
        rtc: Some(RtcSpec { kind: RtcKind::Bm8563, i2c_bus: 0, addr: 0x51, int: None }),
        imu: None,
        mag: None,
        env: None,
        light: None,
        battery_adc: Some(BatteryAdcSpec { adc_pin: 10, divider_x1000: 1559, chg_stat_pin: 11, chg_stat_active_high: true }),
        codec: None,
        mic: None,
        buzzer_pin: None,
        led: None,
        frontlight: Some(FrontlightSpec::Lm3630a { i2c_bus: 0, addr: 0x36, en_pin: 12 }),
        haptic: None,
        buttons: EEGOREAD_BTNS,
        latches: EEGOREAD_LATCHES,
        lora: None,
        nfc: None,
        ir: None,
        servos: None,
        camera: None,
        sd: Some(SdSpec::Spi {
            spi: SpiBusSpec { sclk: 39, mosi: Some(38), miso: Some(40), io2: None, io3: None, three_wire: false },
            cs: 47,
            cd: None,
            power: Some(6),
            power_active_low: true,
        }),
    },
    // 2. m5-papercolor
    BoardSpec {
        id: "m5-papercolor",
        name: "M5Stack PaperColor",
        i2c: [
            Some(I2cBusSpec { port: 1, sda: 3, scl: 2, freq_hz: 400_000 }),
            None,
        ],
        display: DisplaySpec {
            kind: DisplayKind::Ed2208,
            spi: Some(SpiBusSpec { sclk: 15, mosi: Some(13), miso: Some(14), io2: None, io3: None, three_wire: true }),
            width: 400,
            height: 600,
            offset_x: 0,
            offset_y: 0,
            cs: Some(44),
            dc: Some(43),
            rst: Some(PinRef::Mcu(12)),
            busy: Some(11),
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Pm1, i2c_bus: 0, addr: 0x6E, pin: 0, active_low: false }),
            te: None,
            par_pwr: None, par_spv: None, par_ckv: None, par_sph: None, par_oe: None, par_le: None, par_cl: None, par_data: [0; 8],
        },
        touch: None,
        head_touch: None,
        pmic: Some(PmicSpec { kind: PmicKind::M5Pm1, i2c_bus: 0, addr: 0x6E }),
        charger: None,
        power_mon: None,
        ioe1: None,
        ioe2: None,
        rtc: Some(RtcSpec { kind: RtcKind::Rx8130, i2c_bus: 0, addr: 0x32, int: Some(7) }),
        imu: None,
        mag: None,
        env: Some(I2cDevSpec { i2c_bus: 0, addr: 0x44 }),
        light: None,
        battery_adc: None,
        codec: Some(CodecSpec {
            kind: CodecKind::Es8311,
            i2c_bus: 0,
            addr: 0x18,
            i2s: I2sBusSpec { mclk: Some(42), bclk: Some(40), ws: 41, dout: Some(38), din: None },
            power: Some(PinRef::Mcu(45)),
            pa_en: Some(PinRef::Mcu(46)),
        }),
        mic: Some(MicSpec {
            kind: MicKind::Es7210,
            i2c_bus: Some(0),
            addr: Some(0x40),
            i2s: I2sBusSpec { mclk: Some(42), bclk: Some(40), ws: 41, dout: None, din: Some(39) },
            power: Some(PinRef::Mcu(45)),
        }),
        buzzer_pin: None,
        led: Some(LedSpec::Ws2812 { pin: 21, count: 2 }),
        frontlight: None,
        haptic: None,
        buttons: PAPERCOLOR_BTNS,
        latches: &[],
        lora: None,
        nfc: None,
        ir: Some(IrSpec { tx_pin: 8, rx_pin: None }),
        servos: None,
        camera: None,
        sd: Some(SdSpec::Spi {
            spi: SpiBusSpec { sclk: 15, mosi: Some(13), miso: Some(14), io2: None, io3: None, three_wire: true },
            cs: 47,
            cd: Some(PinRef::Virt { kind: ExpanderKind::M5Pm1, i2c_bus: 0, addr: 0x6E, pin: 1, active_low: false }),
            power: None,
            power_active_low: false,
        }),
    },
    // 3. m5-papermono
    BoardSpec {
        id: "m5-papermono",
        name: "M5Stack PaperMono",
        i2c: [
            Some(I2cBusSpec { port: 1, sda: 47, scl: 48, freq_hz: 400_000 }),
            None,
        ],
        display: DisplaySpec {
            kind: DisplayKind::Ssd1677,
            spi: Some(SpiBusSpec { sclk: 15, mosi: Some(14), miso: None, io2: None, io3: None, three_wire: true }),
            width: 800,
            height: 480,
            offset_x: 0,
            offset_y: 0,
            cs: Some(16),
            dc: Some(17),
            rst: None,
            busy: Some(18),
            power: None,
            te: None,
            par_pwr: None, par_spv: None, par_ckv: None, par_sph: None, par_oe: None, par_le: None, par_cl: None, par_data: [0; 8],
        },
        touch: Some(TouchSpec {
            kind: TouchKind::Ft6336,
            i2c_bus: 0,
            addr: 0x38,
            width: 480,
            height: 800,
            int: Some(4),
            rst: None,
            en: None,
        }),
        head_touch: None,
        pmic: Some(PmicSpec { kind: PmicKind::M5Pm1, i2c_bus: 0, addr: 0x6E }),
        charger: Some(I2cDevSpec { i2c_bus: 0, addr: 0x75 }),
        power_mon: None,
        ioe1: Some(IoeSpec { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, neopixels: 0, uid: 0xE101 }),
        ioe2: None,
        rtc: Some(RtcSpec { kind: RtcKind::Rx8130, i2c_bus: 0, addr: 0x32, int: None }),
        imu: Some(ImuSpec { kind: ImuKind::Bmi270, i2c_bus: 0, addr: 0x68, int1: None }),
        mag: None,
        env: None,
        light: None,
        battery_adc: None,
        codec: None,
        mic: Some(MicSpec {
            kind: MicKind::PdmMic,
            i2c_bus: None,
            addr: None,
            i2s: I2sBusSpec { mclk: None, bclk: None, ws: 45, dout: None, din: Some(46) },
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 12, active_low: false }),
        }),
        buzzer_pin: Some(42),
        led: Some(LedSpec::RgbComposite {
            r: PinRef::Virt { kind: ExpanderKind::M5Pm1, i2c_bus: 0, addr: 0x6E, pin: 5, active_low: false },
            g: PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 8, active_low: false },
            b: PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 9, active_low: false },
        }),
        frontlight: Some(FrontlightSpec::M5Pm1Pwm { i2c_bus: 0, addr: 0x6E, ch: 0 }),
        haptic: None,
        buttons: PAPERMONO_BTNS,
        latches: &[],
        lora: Some(LoraSpec {
            spi: SpiBusSpec { sclk: 39, mosi: Some(38), miso: Some(40), io2: None, io3: None, three_wire: false },
            cs: 41,
            dio1: 5,
            busy: 21,
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Pm1, i2c_bus: 0, addr: 0x6E, pin: 2, active_low: false }),
            rst: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 10, active_low: false }),
            ant_sw: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 2, active_low: false }),
        }),
        nfc: Some(NfcSpec {
            i2c_bus: 0,
            addr: 0x50,
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 4, active_low: false }),
        }),
        ir: None,
        servos: None,
        camera: None,
        sd: Some(SdSpec::Sdmmc { slot: 0, clk: 13, cmd: 12, d0: 11, d1: 10, d2: 9, d3: 8 }),
    },
    // 4. m5-papers3
    BoardSpec {
        id: "m5-papers3",
        name: "M5Stack PaperS3",
        i2c: [
            Some(I2cBusSpec { port: 1, sda: 41, scl: 42, freq_hz: 400_000 }),
            None,
        ],
        display: DisplaySpec {
            kind: DisplayKind::Ed047tc1,
            spi: None,
            width: 960,
            height: 540,
            offset_x: 0,
            offset_y: 0,
            cs: None, dc: None, rst: None, busy: None, power: None, te: None,
            par_pwr: Some(46),
            par_spv: Some(17),
            par_ckv: Some(18),
            par_sph: Some(13),
            par_oe: Some(45),
            par_le: Some(15),
            par_cl: Some(16),
            par_data: [6, 14, 7, 12, 9, 11, 8, 10],
        },
        touch: Some(TouchSpec {
            kind: TouchKind::Gt911,
            i2c_bus: 0,
            addr: 0x14,
            width: 960,
            height: 540,
            int: Some(48),
            rst: None,
            en: None,
        }),
        head_touch: None,
        pmic: None,
        charger: None,
        power_mon: None,
        ioe1: None,
        ioe2: None,
        rtc: Some(RtcSpec { kind: RtcKind::Bm8563, i2c_bus: 0, addr: 0x51, int: None }),
        imu: Some(ImuSpec { kind: ImuKind::Bmi270, i2c_bus: 0, addr: 0x68, int1: None }),
        mag: None,
        env: None,
        light: None,
        battery_adc: Some(BatteryAdcSpec { adc_pin: 3, divider_x1000: 2000, chg_stat_pin: 4, chg_stat_active_high: false }),
        codec: None,
        mic: None,
        buzzer_pin: Some(21),
        led: Some(LedSpec::StatusPin { pin: 0 }),
        frontlight: None,
        haptic: None,
        buttons: &[],
        latches: PAPERS3_LATCHES,
        lora: None,
        nfc: None,
        ir: None,
        servos: None,
        camera: None,
        sd: Some(SdSpec::Spi {
            spi: SpiBusSpec { sclk: 39, mosi: Some(38), miso: Some(40), io2: None, io3: None, three_wire: false },
            cs: 47,
            cd: None,
            power: None,
            power_active_low: false,
        }),
    },
    // 5. m5-stackchan
    BoardSpec {
        id: "m5-stackchan",
        name: "M5Stack Stack-Chan",
        i2c: [
            Some(I2cBusSpec { port: 1, sda: 12, scl: 11, freq_hz: 400_000 }),
            None,
        ],
        display: DisplaySpec {
            kind: DisplayKind::Ili9342c,
            spi: Some(SpiBusSpec { sclk: 36, mosi: Some(37), miso: Some(35), io2: None, io3: None, three_wire: true }),
            width: 320,
            height: 240,
            offset_x: 0,
            offset_y: 0,
            cs: Some(3),
            dc: Some(35),
            rst: Some(PinRef::Virt { kind: ExpanderKind::Aw9523, i2c_bus: 0, addr: 0x58, pin: 9, active_low: false }),
            busy: None,
            power: None,
            te: None,
            par_pwr: None, par_spv: None, par_ckv: None, par_sph: None, par_oe: None, par_le: None, par_cl: None, par_data: [0; 8],
        },
        touch: Some(TouchSpec {
            kind: TouchKind::Ft6336,
            i2c_bus: 0,
            addr: 0x38,
            width: 320,
            height: 240,
            int: Some(21),
            rst: None,
            en: None,
        }),
        head_touch: Some(I2cDevSpec { i2c_bus: 0, addr: 0x68 }),
        pmic: Some(PmicSpec { kind: PmicKind::Axp2101, i2c_bus: 0, addr: 0x34 }),
        charger: None,
        power_mon: Some(I2cDevSpec { i2c_bus: 0, addr: 0x41 }),
        ioe1: Some(IoeSpec { kind: ExpanderKind::Aw9523, i2c_bus: 0, addr: 0x58, neopixels: 0, uid: 0x0023 }),
        ioe2: Some(IoeSpec { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x6F, neopixels: 12, uid: 0x5343 }),
        rtc: Some(RtcSpec { kind: RtcKind::Bm8563, i2c_bus: 0, addr: 0x51, int: None }),
        imu: Some(ImuSpec { kind: ImuKind::Bmi270, i2c_bus: 0, addr: 0x69, int1: None }),
        mag: Some(I2cDevSpec { i2c_bus: 0, addr: 0x10 }),
        env: None,
        light: Some(I2cDevSpec { i2c_bus: 0, addr: 0x23 }),
        battery_adc: None,
        codec: Some(CodecSpec {
            kind: CodecKind::Aw88298,
            i2c_bus: 0,
            addr: 0x36,
            i2s: I2sBusSpec { mclk: Some(0), bclk: Some(34), ws: 33, dout: Some(13), din: Some(14) },
            power: None,
            pa_en: None,
        }),
        mic: Some(MicSpec {
            kind: MicKind::Es7210,
            i2c_bus: Some(0),
            addr: Some(0x40),
            i2s: I2sBusSpec { mclk: Some(0), bclk: Some(34), ws: 33, dout: None, din: Some(14) },
            power: None,
        }),
        buzzer_pin: None,
        led: Some(LedSpec::Py32Neo { i2c_bus: 0, addr: 0x6F, count: 12 }),
        frontlight: None,
        haptic: None,
        buttons: &[],
        latches: &[],
        lora: None,
        nfc: Some(NfcSpec { i2c_bus: 0, addr: 0x50, power: None }),
        ir: Some(IrSpec { tx_pin: 5, rx_pin: Some(10) }),
        servos: Some(ServoBusSpec {
            uart: UartBusSpec { tx: 6, rx: 7, baud: 1_000_000 },
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x6F, pin: 0, active_low: false }),
            ids: STACKCHAN_SERVOS,
        }),
        camera: Some(CameraSpec {
            i2c_bus: 0,
            addr: 0x21,
            rst: Some(PinRef::Virt { kind: ExpanderKind::Aw9523, i2c_bus: 0, addr: 0x58, pin: 8, active_low: false }),
            data_pins: [39, 40, 41, 42, 15, 16, 48, 47],
            pclk: 45,
            vsync: 46,
            href: 38,
            width: 320,
            height: 240,
        }),
        sd: Some(SdSpec::Spi {
            spi: SpiBusSpec { sclk: 36, mosi: Some(37), miso: Some(35), io2: None, io3: None, three_wire: true },
            cs: 4,
            cd: None,
            power: None,
            power_active_low: false,
        }),
    },
    // 6. m5-stopwatch
    BoardSpec {
        id: "m5-stopwatch",
        name: "M5Stack StopWatch",
        i2c: [
            Some(I2cBusSpec { port: 1, sda: 47, scl: 48, freq_hz: 400_000 }),
            None,
        ],
        display: DisplaySpec {
            kind: DisplayKind::Co5300,
            spi: Some(SpiBusSpec { sclk: 40, mosi: Some(41), miso: Some(42), io2: Some(46), io3: Some(45), three_wire: true }),
            width: 468,
            height: 468,
            offset_x: 6,
            offset_y: 0,
            cs: Some(39),
            dc: None,
            rst: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 5, active_low: false }),
            busy: None,
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 8, active_low: false }),
            te: Some(38),
            par_pwr: None, par_spv: None, par_ckv: None, par_sph: None, par_oe: None, par_le: None, par_cl: None, par_data: [0; 8],
        },
        touch: Some(TouchSpec {
            kind: TouchKind::Cst820,
            i2c_bus: 0,
            addr: 0x15,
            width: 468,
            height: 468,
            int: Some(13),
            rst: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 4, active_low: false }),
            en: None,
        }),
        head_touch: None,
        pmic: Some(PmicSpec { kind: PmicKind::M5Pm1, i2c_bus: 0, addr: 0x6E }),
        charger: None,
        power_mon: None,
        ioe1: Some(IoeSpec { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, neopixels: 0, uid: 0xE101 }),
        ioe2: None,
        rtc: Some(RtcSpec { kind: RtcKind::Rx8130, i2c_bus: 0, addr: 0x32, int: None }),
        imu: Some(ImuSpec { kind: ImuKind::Bmi270, i2c_bus: 0, addr: 0x68, int1: None }),
        mag: None,
        env: None,
        light: None,
        battery_adc: None,
        codec: Some(CodecSpec {
            kind: CodecKind::Es8311,
            i2c_bus: 0,
            addr: 0x18,
            i2s: I2sBusSpec { mclk: Some(18), bclk: Some(17), ws: 15, dout: Some(21), din: Some(16) },
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 3, active_low: false }),
            pa_en: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 10, active_low: false }),
        }),
        mic: Some(MicSpec {
            kind: MicKind::Es8311,
            i2c_bus: Some(0),
            addr: Some(0x18),
            i2s: I2sBusSpec { mclk: Some(18), bclk: Some(17), ws: 15, dout: Some(21), din: Some(16) },
            power: Some(PinRef::Virt { kind: ExpanderKind::M5Ioe1, i2c_bus: 0, addr: 0x4F, pin: 3, active_low: false }),
        }),
        buzzer_pin: None,
        led: None,
        frontlight: None,
        haptic: Some(HapticSpec { i2c_bus: 0, addr: 0x4F, ch: 3, pin: 9 }),
        buttons: STOPWATCH_BTNS,
        latches: &[],
        lora: None,
        nfc: None,
        ir: None,
        servos: None,
        camera: None,
        sd: None,
    },
    // 7. seeed-sticky
    BoardSpec {
        id: "seeed-sticky",
        name: "Seeed Studio reTerminal Sticky",
        i2c: [
            Some(I2cBusSpec { port: 0, sda: 3, scl: 2, freq_hz: 400_000 }),
            Some(I2cBusSpec { port: 1, sda: 1, scl: 0, freq_hz: 400_000 }),
        ],
        display: DisplaySpec {
            kind: DisplayKind::Ssd1677,
            spi: Some(SpiBusSpec { sclk: 13, mosi: Some(14), miso: Some(12), io2: None, io3: None, three_wire: false }),
            width: 800,
            height: 480,
            offset_x: 0,
            offset_y: 0,
            cs: Some(15),
            dc: Some(16),
            rst: Some(PinRef::Mcu(17)),
            busy: Some(18),
            power: Some(PinRef::Mcu(47)),
            te: None,
            par_pwr: None, par_spv: None, par_ckv: None, par_sph: None, par_oe: None, par_le: None, par_cl: None, par_data: [0; 8],
        },
        touch: Some(TouchSpec {
            kind: TouchKind::Gt911,
            i2c_bus: 0,
            addr: 0x14,
            width: 800,
            height: 480,
            int: Some(21),
            rst: Some(PinRef::Mcu(41)),
            en: Some(42),
        }),
        head_touch: None,
        pmic: Some(PmicSpec { kind: PmicKind::Bq27220, i2c_bus: 1, addr: 0x55 }),
        charger: None,
        power_mon: None,
        ioe1: None,
        ioe2: None,
        rtc: Some(RtcSpec { kind: RtcKind::Bm8563, i2c_bus: 1, addr: 0x51, int: None }),
        imu: Some(ImuSpec { kind: ImuKind::Lsm6ds3, i2c_bus: 1, addr: 0x6A, int1: Some(7) }),
        mag: None,
        env: Some(I2cDevSpec { i2c_bus: 1, addr: 0x44 }),
        light: None,
        battery_adc: None,
        codec: None,
        mic: Some(MicSpec {
            kind: MicKind::PdmMic,
            i2c_bus: None,
            addr: None,
            i2s: I2sBusSpec { mclk: None, bclk: None, ws: 19, dout: None, din: Some(20) },
            power: Some(PinRef::Mcu(38)),
        }),
        buzzer_pin: Some(48),
        led: None,
        frontlight: None,
        haptic: None,
        buttons: STICKY_BTNS,
        latches: STICKY_LATCHES,
        lora: None,
        nfc: None,
        ir: None,
        servos: None,
        camera: None,
        sd: Some(SdSpec::Spi {
            spi: SpiBusSpec { sclk: 13, mosi: Some(14), miso: Some(12), io2: None, io3: None, three_wire: false },
            cs: 8,
            cd: Some(PinRef::Mcu(11)),
            power: Some(10),
            power_active_low: false,
        }),
    },
];

pub fn find_board(id: &str) -> Option<&'static BoardSpec> {
    ALL_BOARDS.iter().find(|b| b.id == id)
}
