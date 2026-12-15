use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// Instruction set architecture of a target SoC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CpuArch {
    XtensaLx6,
    XtensaLx7,
    Riscv32Imc,
    Riscv32Imac,
    Riscv32Imafc,
}

/// External PSRAM bus mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PsramMode {
    None,
    Quad,
    #[default]
    Octal,
}

/// Hardware capabilities exposed by a target SoC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpuCapabilities {
    pub wifi: bool,
    pub ble: bool,
    pub thread: bool,
    pub ethernet: bool,
    pub sdmmc: bool,
    pub psram: bool,
    pub usb_otg: bool,
    pub usb_serial_jtag: bool,
    pub dvp_camera: bool,
    pub lcd_parallel: bool,
    pub i2s_units: u8,
    pub i2c_units: u8,
    pub spi_units: u8,
    pub uart_units: u8,
    pub rmt_tx_channels: u8,
    pub rmt_rx_channels: u8,
    pub max_gpio: u8,
}

/// Static chip descriptor used for config validation and UI presentation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChipDescriptor {
    pub id: String,
    pub display_name: String,
    pub arch: CpuArch,
    pub cores: u8,
    pub max_freq_mhz: u32,
    pub esp_emu_chip_flag: String,
    pub capabilities: CpuCapabilities,
    /// GPIOs reserved by OPI PSRAM when octal PSRAM is active (e.g. GPIO 33..=37 on ESP32-S3R8).
    pub opi_psram_reserved_gpios: Vec<u8>,
    /// GPIOs reserved by internal SPI flash (e.g. GPIO 26..=32 on ESP32-S3).
    pub spi_flash_reserved_gpios: Vec<u8>,
}

/// SD card / NAND storage attachment for `esp-emu`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StorageMountSpec {
    SdSpi {
        image: PathBuf,
        cs: u8,
        cd: Option<u8>,
        read_only: bool,
    },
    Sdmmc {
        image: PathBuf,
        slot: u8,
        cd: Option<u8>,
        read_only: bool,
    },
}

/// Complete, backend-agnostic launch specification turned into CLI arguments by `CpuBackend`.
#[derive(Debug, Clone)]
pub struct EmulatorLaunchSpec {
    pub esp_emu_bin: PathBuf,
    pub firmware: PathBuf,
    pub elf: Option<PathBuf>,
    pub efuse: Option<PathBuf>,
    pub psram_mb: u32,
    pub psram_mode: PsramMode,
    pub cosim_tcp_addr: String,
    pub control_tcp_addr: Option<String>,
    pub gdb_port: Option<u16>,
    pub gdb_halt: bool,
    pub console_mode: String,
    pub storage: Vec<StorageMountSpec>,
    pub net_backend: Option<String>,
    pub wifi_ssid: Option<String>,
    pub wifi_password: Option<String>,
    pub rmt_loopback: Vec<(u8, u8)>,
    pub extra_args: Vec<String>,
}

/// Abstraction over a target SoC / CPU emulation backend.
///
/// Today `Esp32S3Backend` is implemented; adding ESP32, ESP32-C3, ESP32-C6, ESP32-P4,
/// ESP32-S31 or a future non-Espressif backend requires only implementing this trait
/// and registering it in `CpuBackendRegistry`.
pub trait CpuBackend: Send + Sync {
    fn descriptor(&self) -> &ChipDescriptor;

    /// Validate that a native MCU GPIO pin exists on this chip.
    fn validate_gpio(&self, pin: u8) -> Result<()> {
        let max = self.descriptor().capabilities.max_gpio;
        if pin > max {
            bail!(
                "GPIO {} is out of range for {} (max GPIO {})",
                pin,
                self.descriptor().display_name,
                max
            );
        }
        Ok(())
    }

    /// Translate an `EmulatorLaunchSpec` into CLI args for `esp-emu`.
    fn build_cli_args(&self, spec: &EmulatorLaunchSpec) -> Result<Vec<String>>;
}

/// ESP32-S3 (Xtensa LX7 dual-core) backend powered by `espressif/esp-emulator`.
pub struct Esp32S3Backend {
    descriptor: ChipDescriptor,
}

impl Esp32S3Backend {
    pub fn new() -> Self {
        Self {
            descriptor: ChipDescriptor {
                id: "esp32s3".to_string(),
                display_name: "ESP32-S3".to_string(),
                arch: CpuArch::XtensaLx7,
                cores: 2,
                max_freq_mhz: 240,
                esp_emu_chip_flag: "esp32s3".to_string(),
                capabilities: CpuCapabilities {
                    wifi: true,
                    ble: true,
                    thread: false,
                    ethernet: false,
                    sdmmc: true,
                    psram: true,
                    usb_otg: true,
                    usb_serial_jtag: true,
                    dvp_camera: true,
                    lcd_parallel: true,
                    i2s_units: 2,
                    i2c_units: 2,
                    spi_units: 3,
                    uart_units: 3,
                    rmt_tx_channels: 4,
                    rmt_rx_channels: 4,
                    max_gpio: 48,
                },
                opi_psram_reserved_gpios: vec![33, 34, 35, 36, 37],
                spi_flash_reserved_gpios: vec![26, 27, 28, 29, 30, 31, 32],
            },
        }
    }
}

impl Default for Esp32S3Backend {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuBackend for Esp32S3Backend {
    fn descriptor(&self) -> &ChipDescriptor {
        &self.descriptor
    }

    fn build_cli_args(&self, spec: &EmulatorLaunchSpec) -> Result<Vec<String>> {
        let mut args = vec![
            "--chip".to_string(),
            self.descriptor.esp_emu_chip_flag.clone(),
            "--firmware".to_string(),
            spec.firmware.display().to_string(),
            "--cosim-tcp".to_string(),
            spec.cosim_tcp_addr.clone(),
            "--console".to_string(),
            spec.console_mode.clone(),
            "--log-color".to_string(),
            "never".to_string(),
        ];

        if let Some(elf) = &spec.elf {
            args.push("--elf".to_string());
            args.push(elf.display().to_string());
        }
        if let Some(efuse) = &spec.efuse {
            args.push("--efuse".to_string());
            args.push(efuse.display().to_string());
        }

        let psram_flag = match spec.psram_mb {
            0 => "0".to_string(),
            mb => format!("{mb}M"),
        };
        args.push("--psram-size".to_string());
        args.push(psram_flag);

        if let Some(ctrl) = &spec.control_tcp_addr {
            args.push("--control-tcp".to_string());
            args.push(ctrl.clone());
        }
        if let Some(port) = spec.gdb_port {
            args.push("--gdb".to_string());
            args.push(port.to_string());
            if spec.gdb_halt {
                args.push("--gdb-halt".to_string());
            }
        }
        for mount in &spec.storage {
            let mut s = match mount {
                StorageMountSpec::SdSpi {
                    image,
                    cs,
                    cd,
                    read_only,
                } => {
                    let mut v = format!("{},cs={}", image.display(), cs);
                    if let Some(cd_pin) = cd {
                        v.push_str(&format!(",cd={cd_pin}"));
                    }
                    if *read_only {
                        v.push_str(",ro");
                    }
                    v
                }
                StorageMountSpec::Sdmmc {
                    image,
                    slot,
                    cd,
                    read_only,
                } => {
                    let mut v = format!("{},slot={}", image.display(), slot);
                    if let Some(cd_pin) = cd {
                        v.push_str(&format!(",cd={cd_pin}"));
                    }
                    if *read_only {
                        v.push_str(",ro");
                    }
                    v
                }
            };
            if s.is_empty() {
                s = String::new();
            }
            args.push("--sd".to_string());
            args.push(s);
        }

        if let Some(net) = &spec.net_backend {
            args.push("--net".to_string());
            args.push(net.clone());
        }
        if let Some(ssid) = &spec.wifi_ssid {
            args.push("--wifi-ssid".to_string());
            args.push(ssid.clone());
        }
        if let Some(pass) = &spec.wifi_password {
            args.push("--wifi-password".to_string());
            args.push(pass.clone());
        }
        if !spec.rmt_loopback.is_empty() {
            let pairs: Vec<String> = spec
                .rmt_loopback
                .iter()
                .map(|(tx, rx)| format!("{tx}:{rx}"))
                .collect();
            args.push("--rmt-loopback".to_string());
            args.push(pairs.join(","));
        }
        args.extend(spec.extra_args.iter().cloned());
        Ok(args)
    }
}

/// Registry mapping SoC chip IDs (from TOML `[soc].chip`) to `CpuBackend` implementations.
pub struct CpuBackendRegistry {
    backends: HashMap<String, Box<dyn CpuBackend>>,
}

impl CpuBackendRegistry {
    pub fn with_builtins() -> Self {
        let mut reg = Self {
            backends: HashMap::new(),
        };
        reg.register(Box::new(Esp32S3Backend::new()));
        reg
    }

    pub fn register(&mut self, backend: Box<dyn CpuBackend>) {
        self.backends
            .insert(backend.descriptor().id.clone(), backend);
    }

    pub fn get(&self, chip_id: &str) -> Result<&dyn CpuBackend> {
        self.backends
            .get(&chip_id.to_ascii_lowercase())
            .map(|b| b.as_ref())
            .ok_or_else(|| {
                let known: Vec<&str> = self.backends.keys().map(|s| s.as_str()).collect();
                anyhow::anyhow!(
                    "unsupported CPU/SoC '{}'; supported backends: {:?}",
                    chip_id,
                    known
                )
            })
    }

    pub fn supported_chips(&self) -> Vec<&ChipDescriptor> {
        self.backends.values().map(|b| b.descriptor()).collect()
    }
}
