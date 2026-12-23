use microemu_core::{DisplayShape, PinRef, PsramMode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Complete declarative hardware description of a target board, loaded from a `.toml` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardConfig {
    pub board: BoardMeta,
    pub soc: SocConfig,
    #[serde(default)]
    pub ui: UiHints,
    #[serde(default)]
    pub buses: BusMap,
    #[serde(default)]
    pub storage: Vec<StorageConfig>,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub peripherals: Vec<PeripheralConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardMeta {
    pub id: String,
    pub name: String,
    pub manufacturer: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocConfig {
    /// Chip identifier matching `CpuBackendRegistry` (e.g. `"esp32s3"`).
    pub chip: String,
    #[serde(default = "default_flash_mb")]
    pub flash_mb: u32,
    #[serde(default = "default_psram_mb")]
    pub psram_mb: u32,
    #[serde(default)]
    pub psram_mode: PsramMode,
    #[serde(default = "default_console")]
    pub console: String,
    #[serde(default)]
    pub usb_otg: bool,
    #[serde(default)]
    pub rmt_loopback: Vec<[u8; 2]>,
}

fn default_flash_mb() -> u32 {
    16
}
fn default_psram_mb() -> u32 {
    8
}
fn default_console() -> String {
    "auto".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiHints {
    #[serde(default)]
    pub primary_display: Option<String>,
    #[serde(default)]
    pub primary_touch: Option<String>,
    #[serde(default)]
    pub shape: DisplayShape,
    #[serde(default)]
    pub corner_radius: u16,
    #[serde(default)]
    pub rotation: u16,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BusMap {
    #[serde(default)]
    pub i2c: BTreeMap<String, I2cBusDef>,
    #[serde(default)]
    pub spi: BTreeMap<String, SpiBusDef>,
    #[serde(default)]
    pub uart: BTreeMap<String, UartBusDef>,
    #[serde(default)]
    pub i2s: BTreeMap<String, I2sBusDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct I2cBusDef {
    pub sda: u8,
    pub scl: u8,
    #[serde(default = "default_i2c_freq")]
    pub freq_hz: u32,
    #[serde(default)]
    pub port: Option<u8>,
}

fn default_i2c_freq() -> u32 {
    400_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpiBusDef {
    pub sclk: u8,
    #[serde(default)]
    pub mosi: Option<u8>,
    #[serde(default)]
    pub miso: Option<u8>,
    /// Quad-SPI data pins (io0..io3) for QSPI displays such as CO5300.
    #[serde(default)]
    pub io0: Option<u8>,
    #[serde(default)]
    pub io1: Option<u8>,
    #[serde(default)]
    pub io2: Option<u8>,
    #[serde(default)]
    pub io3: Option<u8>,
    #[serde(default)]
    pub three_wire: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UartBusDef {
    pub tx: u8,
    pub rx: u8,
    #[serde(default = "default_uart_baud")]
    pub baud: u32,
}

fn default_uart_baud() -> u32 {
    115_200
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct I2sBusDef {
    #[serde(default)]
    pub mclk: Option<u8>,
    #[serde(default)]
    pub bclk: Option<u8>,
    #[serde(default)]
    pub ws: Option<u8>,
    #[serde(default)]
    pub data_out: Option<u8>,
    #[serde(default)]
    pub data_in: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum StorageConfig {
    SdSpi {
        id: String,
        spi_bus: String,
        cs: u8,
        #[serde(default)]
        cd: Option<PinRef>,
        #[serde(default)]
        power: Option<PinRef>,
        #[serde(default)]
        power_active_low: bool,
    },
    Sdmmc {
        id: String,
        #[serde(default)]
        slot: u8,
        clk: u8,
        cmd: u8,
        d0: u8,
        #[serde(default)]
        d1: Option<u8>,
        #[serde(default)]
        d2: Option<u8>,
        #[serde(default)]
        d3: Option<u8>,
        #[serde(default)]
        cd: Option<PinRef>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    #[serde(default = "default_true")]
    pub wifi: bool,
    #[serde(default = "default_true")]
    pub ble: bool,
    #[serde(default = "default_wifi_ssid")]
    pub default_ssid: String,
    #[serde(default = "default_wifi_pass")]
    pub default_password: String,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            wifi: true,
            ble: true,
            default_ssid: default_wifi_ssid(),
            default_password: default_wifi_pass(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_wifi_ssid() -> String {
    "microemu-ap".to_string()
}
fn default_wifi_pass() -> String {
    "microemu1234".to_string()
}

/// Declarative peripheral entry in `[[peripherals]]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeripheralConfig {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(flatten)]
    pub spec: PeripheralSpec,
}

/// Strongly-typed tagged union of all supported peripheral ICs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum PeripheralSpec {
    // --- Displays ---
    Ed047tc1 {
        width: u32,
        height: u32,
        data_pins: [u8; 8],
        pwr: PinRef,
        spv: PinRef,
        ckv: PinRef,
        sph: PinRef,
        oe: PinRef,
        le: PinRef,
        cl: PinRef,
    },
    Ssd1677 {
        spi_bus: String,
        width: u32,
        height: u32,
        cs: u8,
        dc: u8,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default)]
        busy: Option<PinRef>,
        #[serde(default)]
        power: Option<PinRef>,
    },
    Ed2208 {
        spi_bus: String,
        width: u32,
        height: u32,
        cs: u8,
        dc: u8,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default)]
        busy: Option<PinRef>,
        #[serde(default)]
        power: Option<PinRef>,
    },
    Uc8279c {
        spi_bus: String,
        width: u32,
        height: u32,
        cs: u8,
        dc: u8,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default)]
        busy: Option<PinRef>,
        #[serde(default)]
        power: Option<PinRef>,
    },
    Co5300 {
        spi_bus: String,
        width: u32,
        height: u32,
        cs: u8,
        #[serde(default)]
        offset_x: u16,
        #[serde(default)]
        offset_y: u16,
        #[serde(default)]
        te: Option<PinRef>,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default)]
        power: Option<PinRef>,
        #[serde(default)]
        round: bool,
    },
    Ili9342c {
        spi_bus: String,
        width: u32,
        height: u32,
        cs: u8,
        dc: u8,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default)]
        backlight: Option<PinRef>,
        #[serde(default)]
        variant_e: bool,
    },

    // --- Touch Controllers ---
    Gt911 {
        i2c_bus: String,
        #[serde(default = "default_gt911_addr")]
        address: u8,
        width: u16,
        height: u16,
        #[serde(default)]
        int: Option<PinRef>,
        #[serde(default)]
        rst: Option<PinRef>,
    },
    Ft6336 {
        i2c_bus: String,
        #[serde(default = "default_ft6336_addr")]
        address: u8,
        width: u16,
        height: u16,
        #[serde(default)]
        int: Option<PinRef>,
        #[serde(default)]
        rst: Option<PinRef>,
    },
    Cst820 {
        i2c_bus: String,
        #[serde(default = "default_cst820_addr")]
        address: u8,
        width: u16,
        height: u16,
        #[serde(default)]
        int: Option<PinRef>,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default)]
        also_cst9217_addr: Option<u8>,
    },
    Gslx680 {
        i2c_bus: String,
        #[serde(default = "default_gslx680_addr")]
        address: u8,
        width: u16,
        height: u16,
        #[serde(default)]
        int: Option<PinRef>,
        #[serde(default)]
        rst: Option<PinRef>,
    },
    Si12t {
        i2c_bus: String,
        #[serde(default = "default_si12t_addr")]
        address: u8,
        #[serde(default = "default_si12t_zones")]
        zones: u8,
    },

    // --- PMICs, Chargers & Fuel Gauges ---
    M5pm1 {
        i2c_bus: String,
        #[serde(default = "default_m5pm1_addr")]
        address: u8,
        #[serde(default = "default_battery_mv")]
        battery_mv: u16,
        #[serde(default = "default_battery_mah")]
        battery_capacity_mah: u16,
        #[serde(default)]
        vbus_present: bool,
        #[serde(default)]
        frontlight_pwm_ch: Option<u8>,
        #[serde(default)]
        red_led_en: bool,
    },
    Axp2101 {
        i2c_bus: String,
        #[serde(default = "default_axp2101_addr")]
        address: u8,
        #[serde(default = "default_battery_mv")]
        battery_mv: u16,
        #[serde(default = "default_true")]
        vbus_present: bool,
    },
    Ip2315 {
        i2c_bus: String,
        #[serde(default = "default_ip2315_addr")]
        address: u8,
        #[serde(default)]
        charging: bool,
    },
    Cw2015 {
        i2c_bus: String,
        #[serde(default = "default_cw2015_addr")]
        address: u8,
        #[serde(default = "default_battery_mv")]
        battery_mv: u16,
        #[serde(default = "default_battery_pct")]
        percent: u8,
    },
    Bq27220 {
        i2c_bus: String,
        #[serde(default = "default_bq27220_addr")]
        address: u8,
        #[serde(default = "default_battery_mv")]
        battery_mv: u16,
        #[serde(default = "default_battery_pct")]
        percent: u8,
        #[serde(default = "default_bq27220_capacity_mah")]
        design_capacity_mah: u16,
        #[serde(default)]
        charging: bool,
        #[serde(default)]
        int: Option<PinRef>,
    },
    Ina226 {
        i2c_bus: String,
        #[serde(default = "default_ina226_addr")]
        address: u8,
        #[serde(default = "default_battery_mv")]
        bus_mv: u16,
        #[serde(default = "default_current_ma")]
        current_ma: i16,
    },

    // --- I/O Expanders ---
    M5ioe1 {
        i2c_bus: String,
        #[serde(default = "default_m5ioe1_addr")]
        address: u8,
        #[serde(default)]
        neopixel_count: u8,
        #[serde(default)]
        uid: Option<u16>,
    },
    Aw9523 {
        i2c_bus: String,
        #[serde(default = "default_aw9523_addr")]
        address: u8,
    },

    // --- RTCs ---
    Bm8563 {
        i2c_bus: String,
        #[serde(default = "default_bm8563_addr")]
        address: u8,
        #[serde(default)]
        int: Option<PinRef>,
    },
    Rx8130 {
        i2c_bus: String,
        #[serde(default = "default_rx8130_addr")]
        address: u8,
        #[serde(default)]
        int: Option<PinRef>,
    },

    // --- Sensors ---
    Bmi270 {
        i2c_bus: String,
        #[serde(default = "default_bmi270_addr")]
        address: u8,
        #[serde(default)]
        int1: Option<PinRef>,
    },
    Lsm6ds3 {
        i2c_bus: String,
        #[serde(default = "default_lsm6ds3_addr")]
        address: u8,
        #[serde(default = "default_lsm6ds3_who_am_i")]
        who_am_i: u8,
        #[serde(default)]
        int1: Option<PinRef>,
    },
    Bmm150 {
        i2c_bus: String,
        #[serde(default = "default_bmm150_addr")]
        address: u8,
    },
    Sht40 {
        i2c_bus: String,
        #[serde(default = "default_sht40_addr")]
        address: u8,
        #[serde(default = "default_temp_c")]
        temp_c: f32,
        #[serde(default = "default_humidity")]
        humidity_pct: f32,
    },
    Ltr553 {
        i2c_bus: String,
        #[serde(default = "default_ltr553_addr")]
        address: u8,
        #[serde(default = "default_lux")]
        lux: f32,
        #[serde(default)]
        proximity: u16,
    },
    BatteryAdc {
        adc_pin: u8,
        #[serde(default = "default_divider")]
        divider: f32,
        #[serde(default = "default_battery_mv")]
        battery_mv: u16,
        #[serde(default)]
        chg_stat_pin: Option<u8>,
        #[serde(default)]
        chg_stat_active_high: bool,
        #[serde(default)]
        charging: bool,
    },

    // --- Audio ---
    Es8311 {
        i2c_bus: String,
        #[serde(default = "default_es8311_addr")]
        address: u8,
        i2s_bus: String,
        #[serde(default)]
        power: Option<PinRef>,
        #[serde(default)]
        pa_en: Option<PinRef>,
    },
    Es7210 {
        i2c_bus: String,
        #[serde(default = "default_es7210_addr")]
        address: u8,
        i2s_bus: String,
        #[serde(default)]
        power: Option<PinRef>,
    },
    Aw88298 {
        i2c_bus: String,
        #[serde(default = "default_aw88298_addr")]
        address: u8,
        i2s_bus: String,
    },
    PdmMic {
        i2s_bus: String,
        #[serde(default)]
        power: Option<PinRef>,
    },
    Buzzer {
        pin: PinRef,
    },

    // --- Wireless & Optical ---
    Sx1262 {
        spi_bus: String,
        cs: u8,
        #[serde(default)]
        busy: Option<PinRef>,
        #[serde(default)]
        dio1: Option<PinRef>,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default)]
        power: Option<PinRef>,
        #[serde(default)]
        ant_sw: Option<PinRef>,
    },
    St25r3916 {
        i2c_bus: String,
        #[serde(default = "default_st25r3916_addr")]
        address: u8,
        #[serde(default)]
        int: Option<PinRef>,
        #[serde(default)]
        power: Option<PinRef>,
    },
    IrTransceiver {
        #[serde(default)]
        tx_pin: Option<u8>,
        #[serde(default)]
        rx_pin: Option<u8>,
    },

    // --- Actuators, Frontlights, LEDs & Buttons ---
    Scs0009Bus {
        uart_bus: String,
        #[serde(default)]
        power: Option<PinRef>,
        servos: Vec<ScsServoDef>,
    },
    Ws2812 {
        pin: u8,
        count: u16,
    },
    Lm3630a {
        i2c_bus: String,
        #[serde(default = "default_lm3630a_addr")]
        address: u8,
        #[serde(default)]
        enable_pin: Option<PinRef>,
    },
    PwmOutput {
        pin: PinRef,
        #[serde(default = "default_role")]
        role: String,
        #[serde(default)]
        active_low: bool,
    },
    RgbCompositeLed {
        #[serde(default)]
        red: Option<PinRef>,
        #[serde(default)]
        green: Option<PinRef>,
        #[serde(default)]
        blue: Option<PinRef>,
    },
    Button {
        pin: PinRef,
        #[serde(default)]
        active_high: bool,
    },

    // --- Camera ---
    Gc0308 {
        i2c_bus: String,
        #[serde(default = "default_gc0308_addr")]
        address: u8,
        data_pins: [u8; 8],
        pclk: u8,
        vsync: u8,
        href: u8,
        #[serde(default)]
        xclk: Option<u8>,
        #[serde(default)]
        rst: Option<PinRef>,
        #[serde(default = "default_cam_w")]
        width: u32,
        #[serde(default = "default_cam_h")]
        height: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScsServoDef {
    pub id: u8,
    pub name: String,
    #[serde(default = "default_servo_zero")]
    pub default_pos: u16,
    #[serde(default)]
    pub min_pos: u16,
    #[serde(default = "default_servo_max")]
    pub max_pos: u16,
}

fn default_gt911_addr() -> u8 {
    0x14
}
fn default_ft6336_addr() -> u8 {
    0x38
}
fn default_cst820_addr() -> u8 {
    0x15
}
fn default_gslx680_addr() -> u8 {
    0x40
}
fn default_si12t_addr() -> u8 {
    0x68
}
fn default_si12t_zones() -> u8 {
    3
}
fn default_m5pm1_addr() -> u8 {
    0x6E
}
fn default_axp2101_addr() -> u8 {
    0x34
}
fn default_ip2315_addr() -> u8 {
    0x75
}
fn default_cw2015_addr() -> u8 {
    0x62
}
fn default_bq27220_addr() -> u8 {
    0x55
}
fn default_bq27220_capacity_mah() -> u16 {
    750
}
fn default_ina226_addr() -> u8 {
    0x41
}
fn default_m5ioe1_addr() -> u8 {
    0x4F
}
fn default_aw9523_addr() -> u8 {
    0x58
}
fn default_bm8563_addr() -> u8 {
    0x51
}
fn default_rx8130_addr() -> u8 {
    0x32
}
fn default_bmi270_addr() -> u8 {
    0x68
}
fn default_lsm6ds3_addr() -> u8 {
    0x6A
}
fn default_lsm6ds3_who_am_i() -> u8 {
    0x6A
}
fn default_bmm150_addr() -> u8 {
    0x10
}
fn default_sht40_addr() -> u8 {
    0x44
}
fn default_ltr553_addr() -> u8 {
    0x23
}
fn default_es8311_addr() -> u8 {
    0x18
}
fn default_es7210_addr() -> u8 {
    0x40
}
fn default_aw88298_addr() -> u8 {
    0x36
}
fn default_st25r3916_addr() -> u8 {
    0x50
}
fn default_lm3630a_addr() -> u8 {
    0x36
}
fn default_gc0308_addr() -> u8 {
    0x21
}
fn default_battery_mv() -> u16 {
    4050
}
fn default_battery_mah() -> u16 {
    1200
}
fn default_battery_pct() -> u8 {
    85
}
fn default_current_ma() -> i16 {
    120
}
fn default_temp_c() -> f32 {
    24.5
}
fn default_humidity() -> f32 {
    48.0
}
fn default_lux() -> f32 {
    320.0
}
fn default_divider() -> f32 {
    2.0
}
fn default_role() -> String {
    "led".to_string()
}
fn default_servo_zero() -> u16 {
    512
}
fn default_servo_max() -> u16 {
    1023
}
fn default_cam_w() -> u32 {
    320
}
fn default_cam_h() -> u32 {
    240
}
