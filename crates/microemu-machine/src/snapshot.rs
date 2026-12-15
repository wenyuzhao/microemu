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
}
