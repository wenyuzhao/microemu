pub mod bm8563;
pub mod rx8130;

pub use bm8563::Bm8563;
pub use rx8130::Rx8130;

pub(crate) fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

pub(crate) fn from_bcd(v: u8) -> u8 {
    ((v >> 4) * 10) + (v & 0x0F)
}
