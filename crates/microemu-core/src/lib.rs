pub mod audio;
pub mod bus;
pub mod cpu;
pub mod framebuffer;
pub mod peripheral;

pub use audio::{AudioBuffer, AudioFormat};
pub use bus::{
    BusClaims, DvpClaimSpec, GpioClaimSpec, I2cClaimSpec, I2cTransferRequest, I2sClaimSpec,
    PeripheralAction, PinRef, SpiClaimSpec, SpiTransferRequest, UartClaimSpec,
};
pub use cpu::{
    ChipDescriptor, CpuArch, CpuBackend, CpuBackendRegistry, CpuCapabilities, EmulatorLaunchSpec,
    Esp32S3Backend, PsramMode, StorageMountSpec,
};
pub use framebuffer::{DisplayKind, DisplayShape, Framebuffer, Spectra6Color};
pub use peripheral::{HostCommand, Peripheral, PeripheralInfo, PeripheralSnapshot};
