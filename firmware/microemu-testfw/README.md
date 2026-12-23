# microemu-testfw

Unified bare-metal Rust (`no_std`, `esp-hal 1.3.0`) ESP32-S3 hardware verification firmware for all 7 `microemu` boards (`m5-stopwatch`, `m5-papermono`, `m5-papercolor`, `m5-stackchan`, `m5-papers3`, `eegoread-a4`, `seeed-sticky`).

It exposes a line-oriented JSON-framed REPL over **UART0** (GPIO43 TX / GPIO44 RX, 115200 baud) so a single merged flash image can auto-detect the running board over I2C and exercise every onboard peripheral—including streaming rendered display patterns and captured/synthesized audio WAV files back to the host for differential testing.

## Prerequisites & Build

Install the Xtensa Rust toolchain and `espflash`:

```sh
cargo install espup espflash
espup install
```

Build the release ELF and 4 MiB merged flash image:

```sh
source ~/export-esp.sh
export PATH="$HOME/.local/bin:$PATH"
./firmware/microemu-testfw/build.sh
```

Outputs:
- `firmware/microemu-testfw/target/xtensa-esp32s3-none-elf/release/microemu-testfw`
- `firmware/microemu-testfw/target/microemu-testfw-merged.bin`

Flash to real ESP32-S3 hardware (optional):

```sh
espflash flash --chip esp32s3 firmware/microemu-testfw/target/xtensa-esp32s3-none-elf/release/microemu-testfw
```

## UART0 REPL Protocol

Commands are ASCII lines terminated by `\n` (or `\r\n`). Every response is framed with line prefixes so non-protocol debug output can be safely separated:

- `@READY {...}` — emitted once after boot with firmware metadata and supported board IDs.
- `@CHUNK <seq> <base64>` — zero or more ordered binary payload chunks emitted before `@OK` (used by `display dump` and `audio dump`).
- `@OK {...}` — command succeeded with JSON result payload.
- `@ERR {"error":"..."}` — command failed with error message.

### Command Summary

| Category | Commands |
| --- | --- |
| Core / Board | `help`, `ping`, `board list`, `board auto`, `board select <id>`, `board info`, `selftest` |
| I2C | `i2c scan [bus]`, `i2c read <bus> <addr_hex> <reg_hex> <len>`, `i2c write <bus> <addr_hex> <reg_hex> <hex>` |
| Power / IO | `pmic read`, `pmic gpio <pin> <0\|1>`, `pmic wdt <sec\|feed>` (M5PM1), `pmic charger` (M5PM1/IP2315/AXP2101/INA226), `pmic rail <reg_hex> <val_hex>` (AXP2101/M5PM1), `pmic bqdm` (BQ27220 Data Memory), `adc read`, `ioe info`, `ioe gpio <pin> <0\|1>`, `ioe pwm <ch> <0..100>` |
| RTC | `rtc read`, `rtc set <y> <mo> <d> <h> <mi> <s>`, `rtc ram read`, `rtc ram write <hex>` (RX8130), `rtc alarm set <HH> <MM>`, `rtc alarm status`, `rtc alarm clear` |
| Sensors | `imu read`, `mag read`, `env read`, `light read` |
| Input | `buttons read`, `touch init`, `touch read`, `headtouch read` |
| Display | `display init`, `display pattern <bars\|checker\|boxes\|fill\|testcard\|image\|photo> [r g b]`, `display upload begin <w> <h>`, `display upload chunk <b64>`, `display upload show`, `display mode <full\|partial\|gray4>`, `display brightness <0..255>`, `display sleep <0\|1>`, `display text <text...>`, `display dump [scale]` |
| Audio | `audio tone <hz> <ms>`, `audio record <ms>`, `audio dump <tx\|rx>`, `buzzer <hz> <ms>` |
| Actuators | `led set <r> <g> <b>`, `frontlight <pct>`, `haptic <pct>`, `latch <name> <0\|1>` |
| Wireless | `lora info\|tx <hex>\|rx`, `nfc info\|poll`, `ir tx <addr_hex> <cmd_hex>\|rx` |
| Robotics / Cam | `servo ping <id>`, `servo read <id>`, `servo move <id> <pos>`, `camera info`, `camera capture`, `camera dump` |
| Storage | `sd init`, `sd info`, `sd ls`, `sd read <name>`, `sd write <name> <text>`, `sd readblock <lba>`, `sd writeblock <lba> <hex>` |

#### Streaming Helpers

- **`display pattern testcard`**: renders a full hardware testcard with a 2px contrasting outer border (plus a circular ring on round panels), corner/cardinal orientation markers (`TL`/`TR`/`BL`/`BR` or `TOP`/`BOT`/`L`/`R` on round `m5-stopwatch`), 8 color/grayscale bars, a centered white banner with crisp 5×7 bitmap text (board ID, `<W>x<H> <DISPLAY_KIND>`, `MICROEMU REPL OK`), a 4-level grayscale ramp, and a fine 4px checkerboard strip.
- **`display text <text...>`**: stores up to 96 printable ASCII characters and renders a word-wrapped message under the board ID header inside a 2px black border; `display dump` reproduces it identically.
- **`display pattern image|photo`**: `image` renders a procedural 2D scene; `photo` renders an embedded 160×120 RGB565 NASA Apollo 8 Earthrise photograph, quantized to each panel's native color space.
- **`display upload begin <w> <h>` / `chunk <b64>` / `show`**: uploads an arbitrary RGB565 big-endian image (up to 40,000 bytes) in base64 chunks, resampled bilinearly to the active display resolution and rendered on-panel.
- **`display mode <full|partial|gray4>` / `display brightness <0..255>` / `display sleep <0|1>`**: switches e-paper refresh mode (full, fast partial, or 4-level grayscale), adjusts AMOLED brightness (`CO5300`), and toggles panel sleep/deep-sleep & wake across all 7 boards.
- **`display dump [scale]`**: streams the firmware's logical framebuffer row-by-row as base64-encoded RGB888 `@CHUNK` frames (480 bytes per chunk to avoid mid-stream padding) without allocating a full framebuffer in SRAM. The trailing `@OK` returns `{width, height, format, scale, mode, brightness, sleeping, bytes, sha256}` so the host can reconstruct a PNG and verify integrity before comparing it against `microemu`'s `/api/frame.png`.
- **`camera capture` / `camera dump`**: captures an RGB565 DVP frame from the `GC0308` sensor via `LCD_CAM` DMA (subsampled to 80×60) and streams it as base64 RGB888 `@CHUNK` frames with SHA-256 verification.
- **`audio dump <tx|rx>`**: streams the last generated tone (`tx`) or captured microphone recording (`rx`) as a complete 16 kHz, 16-bit mono RIFF/WAVE file over `@CHUNK` frames, returning `{sample_rate, channels, bits, samples, wav_bytes, rms, peak, freq_hz}` in `@OK`.

## Running the Python REPL Test Driver

The test driver at [`scripts/firmware_repl_test.py`](../../scripts/firmware_repl_test.py) requires only Python 3.11+ stdlib and `Pillow` (plus optional `pyserial` for `--serial`).

### Emulated Boards (`microemu`)

Run the full bidirectional test suite on all 7 boards and save dumped PNGs, emulator frames, and WAV recordings:

```sh
python3 scripts/firmware_repl_test.py --boards all --save-dir /tmp/microemu-repl-debug
```

Upload a custom PNG/JPEG image via `display upload` (auto-resized to fit 40 KiB RGB565):

```sh
python3 scripts/firmware_repl_test.py --boards m5-stopwatch,m5-papercolor --image path/to/photo.png --save-dir /tmp/microemu-repl-debug
```

Run a subset of boards:

```sh
python3 scripts/firmware_repl_test.py --boards m5-stopwatch,seeed-sticky
```

Run a single REPL command interactively against an emulated board:

```sh
python3 scripts/firmware_repl_test.py --boards m5-stackchan --cmd "i2c scan 0"
```

### Real Hardware (`--serial`)

```sh
python3 scripts/firmware_repl_test.py --boards m5-papers3 --serial /dev/ttyUSB0 --baud 115200
```

## Notes & Known Limitations

- **RMT TX (`ws2812` & `ir tx`)**: `esp-hal 1.3.0` checks `ch_tx_status.mem_raddr_ex == stop_offset` after `CH0_TX_END`. On `esp-emu v1.5.0`, `mem_raddr_ex` stops at the end marker (`codes.len()`) instead of one slot past it, causing a false `TxError::Underrun`. `periphs.rs::rmt_tx_result` checks for clean `CH0_TX_END` with no `CH0_TX_ERR` and exact `mem_raddr_ex == expected_codes` while preserving real underrun errors on hardware.
- **M5PaperS3 (`ED047TC1`)**: `ed047tc1` now latches the 8-bit parallel data bus on `CL` rising edges so real parallel frames render in `/api/frame.png` (`frame_passes >= 1`, `refresh_count >= 1`, `generation >= 1`, non-blank output) alongside `display dump`.
