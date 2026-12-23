pub mod client;
pub mod control;
pub mod embedded;
pub mod proto;
pub mod runner;

pub use client::{CosimConnection, CosimFrame, build_claims};
pub use control::ControlClient;
pub use embedded::{
    EMBEDDED_ESP_EMU_HASH, EMBEDDED_ESP_EMU_VERSION, embedded_esp_emu_path, has_embedded_esp_emu,
    resolve_esp_emu_bin,
};
pub use runner::EspEmuRunner;
