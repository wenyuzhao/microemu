pub mod cst820;
pub mod ft6336;
pub mod gslx680;
pub mod gt911;
pub mod si12t;

pub use cst820::Cst820;
pub use ft6336::Ft6336;
pub use gslx680::Gslx680;
pub use gt911::Gt911;
pub use si12t::Si12t;

#[derive(Debug, Clone, Copy, Default)]
pub struct TouchContact {
    pub id: u8,
    pub x: u16,
    pub y: u16,
    pub active: bool,
    pub release_at_ns: Option<u64>,
}
