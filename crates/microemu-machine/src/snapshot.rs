use crate::crash::CrashReport;
use microemu_config::BoardMeta;
use microemu_core::{DisplayKind, DisplayShape, PeripheralSnapshot};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayMeta {
    pub peripheral_id: String,
    pub touch_id: Option<String>,
    pub width: u32,
    pub height: u32,
    pub kind: DisplayKind,
    pub shape: DisplayShape,
    pub corner_radius: u16,
    pub rotation: u16,
    pub generation: u64,
    pub refresh_count: u64,
    pub busy: bool,
    pub refresh_progress: f32,
    pub last_refresh_ms: f32,
    pub measured_fps: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineSnapshot {
    pub board: BoardMeta,
    pub chip: String,
    pub sim_time_ns: u64,
    pub realtime_ratio: f32,
    pub running: bool,
    pub display: Option<DisplayMeta>,
    pub peripherals: Vec<PeripheralSnapshot>,
    pub event_log: Vec<String>,
    pub uart_lines: Vec<String>,
    #[serde(default)]
    pub event_total_count: u64,
    #[serde(default)]
    pub uart_total_lines: u64,
    #[serde(default)]
    pub stderr_lines: Vec<String>,
    #[serde(default)]
    pub stderr_total_lines: u64,
    #[serde(default)]
    pub last_crash: Option<CrashReport>,
}

#[derive(Debug, Clone)]
pub struct Screenshot {
    pub board_id: String,
    pub peripheral_id: String,
    pub width: u32,
    pub height: u32,
    pub kind: DisplayKind,
    pub shape: DisplayShape,
    pub rotation: u16,
    pub generation: u64,
    pub refresh_count: u64,
    pub busy: bool,
    pub sim_time_ns: u64,
    pub png: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct ScreenshotOptions {
    pub display_id: Option<String>,
    pub wait_idle: bool,
    pub min_generation: Option<u64>,
    pub timeout_ms: u64,
}
