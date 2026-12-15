pub mod machine;
pub mod snapshot;

pub use machine::{Machine, MachineCommand, MachineHandle, MachineLaunchOptions};
pub use snapshot::{DisplayMeta, MachineSnapshot, Screenshot, ScreenshotOptions};
