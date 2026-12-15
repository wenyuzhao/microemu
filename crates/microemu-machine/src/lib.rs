pub mod crash;
pub mod machine;
pub mod snapshot;

pub use crash::{CrashReport, StackFrame, analyze_crash, discover_sibling_elf};
pub use machine::{Machine, MachineCommand, MachineHandle, MachineLaunchOptions};
pub use snapshot::{DisplayMeta, MachineSnapshot, Screenshot, ScreenshotOptions};
