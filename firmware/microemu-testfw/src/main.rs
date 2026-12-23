#![no_std]
#![no_main]

extern crate alloc;

mod audio;
mod boards;
mod camera;
mod codec;
mod display;
mod font;
mod hw;
mod periphs;
mod repl;
mod sd;

use alloc::string::String;
use boards::ALL_BOARDS;
use codec::uart_writeln;
use esp_backtrace as _;
use esp_hal::{
    main,
    uart::{Config as UartConfig, Uart},
};
use hw::BoardContext;

esp_bootloader_esp_idf::esp_app_desc!();

#[main]
fn main() -> ! {
    // Internal SRAM only — 200 KiB heap works across ALL 7 boards regardless of PSRAM mode.
    esp_alloc::heap_allocator!(size: 200 * 1024);

    let peripherals = esp_hal::init(esp_hal::Config::default());

    let uart_cfg = UartConfig::default().with_baudrate(115_200);
    let mut uart = Uart::new(peripherals.UART0, uart_cfg)
        .expect("UART0 init failed")
        .with_tx(peripherals.GPIO43)
        .with_rx(peripherals.GPIO44);

    let mut ctx = BoardContext::new(&ALL_BOARDS[0]);

    let ready_line = alloc::format!(
        "@READY {{\"firmware\":\"microemu-testfw\",\"version\":\"0.1.0\",\"chip\":\"esp32s3\",\"boards\":{}}}",
        BoardContext::board_list_json()
    );
    uart_writeln(&mut uart, &ready_line);

    let mut line_buf = String::with_capacity(256);
    let mut rx_byte = [0u8; 64];

    loop {
        if uart.read_ready()
            && let Ok(n) = uart.read(&mut rx_byte)
        {
            for &b in &rx_byte[..n] {
                if b == b'\n' || b == b'\r' {
                    if !line_buf.is_empty() {
                        let cmd = core::mem::take(&mut line_buf);
                        repl::handle_command(&mut ctx, &mut uart, &cmd);
                    }
                } else if line_buf.len() < 1024 && (0x20..=0x7E).contains(&b) {
                    line_buf.push(b as char);
                }
            }
        }
    }
}
