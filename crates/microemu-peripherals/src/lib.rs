pub mod actuator;
pub mod audio;
pub mod camera;
pub mod display;
pub mod expander;
pub mod pmic;
pub mod registry;
pub mod rtc;
pub mod sensor;
pub mod touch;
pub mod wireless;

pub use registry::build_peripheral;
