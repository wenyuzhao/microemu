---
name: microemu
description: Configure declarative ESP32 board TOMLs, run ESP32-S3 firmware in microemu, capture display screenshots, simulate touch/buttons/sensors/wireless inputs, and debug firmware via UART logs and GDB over MCP.
---

# microemu Agent Skill

`microemu` is a modular, full-machine ESP32 emulator built on top of `espressif/esp-emulator` (`esp-emu`). Boards are declared as pure `.toml` files (buses, storage, network, peripherals, and virtual expander pin routing) and can be inspected, validated, launched, visually verified, interacted with, and debugged directly through the `microemu` MCP tools.

---

## 1. Quick Workflow & MCP Tool Overview

Use this end-to-end loop when testing or debugging ESP32 firmware:

1. **Discover or design the board**: Call `list_boards` and `inspect_board` to pick a built-in board, or check `list_cpus` and validate a custom board TOML with `validate_board_config`.
2. **Launch the firmware**: Call `start_machine` with a built-in `board` ID (or inline `board_toml`) and a **merged flash image** (`firmware`), plus optional `elf`, `sd_image`, `gdb_port`, or `ui_addr`.
3. **Synchronize on boot & UI**: Call `wait_for_uart` for boot milestones (e.g. `app_main`), then `wait_for_display` and `screenshot` to inspect the rendered screen directly.
4. **Interact & inject hardware state**: Drive the firmware with `touch`, `button`, and `send_peripheral_command` (IMU, battery, environment, LoRa, NFC, IR, audio, camera), then verify responses via `get_uart_logs`, `get_event_logs`, `get_state`, and `screenshot`.
5. **Reset, debug, or stop**: Use `reset_machine`, `control_command`, GDB (`gdb_port` + `gdb_halt`), and `stop_machine` when done.

### MCP Tool Summary

| Category | Tools |
|---|---|
| **Skill & Discovery** | `get_skill` (`section`: `"all" \| "overview" \| "configure" \| "run" \| "debug"`), `list_boards`, `list_cpus`, `inspect_board`, `validate_board_config` |
| **Session Lifecycle** | `start_machine`, `list_sessions`, `reset_machine`, `control_command`, `stop_machine` |
| **Inspection & Sync** | `screenshot`, `wait_for_display`, `get_state`, `get_crash_report`, `get_uart_logs`, `get_event_logs`, `wait_for_uart` |
| **Inputs & Peripherals** | `touch`, `button`, `send_peripheral_command` |
| **Virtual SD Card (FAT32)** | `sd_list_files`, `sd_read_file`, `sd_write_file`, `sd_delete_file` |
| **Artifact Uploads** *(when available)* | `upload_artifact`, `list_uploads`, `delete_upload` |

Useful MCP resources: `skill://microemu/SKILL.md`, `microemu://boards`, `microemu://sessions`, `microemu://session/active/state`, and `microemu://session/active/screenshot.png`.

---

## 2. How to Configure a Device (Board TOML)

### Built-In Boards

Seven ESP32-S3 boards ship in `boards/`:

| Board ID | Device | Display | Highlights |
|---|---|---|---|
| `m5-papers3` | M5Stack PaperS3 | 960×540 16-gray `ed047tc1` parallel EPD | `gt911`, `bmi270`, `bm8563`, `battery-adc`, `buzzer`, SPI SD |
| `m5-papermono` | M5Stack PaperMono | 800×480 4-gray `ssd1677` SPI EPD | `ft6336`, `m5pm1`, `m5ioe1`, `ip2315`, `sx1262`, `st25r3916`, `pdm-mic`, `rx8130`, 4-bit SDMMC |
| `m5-papercolor` | M5Stack PaperColor | 400×600 Spectra 6 `ed2208` SPI EPD | `es8311`, `es7210`, `sht40`, `rx8130`, `m5pm1`, `ws2812`, `ir-transceiver`, 3 buttons |
| `m5-stackchan` | M5Stack Stack-Chan | 320×240 `ili9342c` IPS LCD | CoreS3 (`ft6336`, `gc0308`, `aw88298`, `es7210`, `bmi270`, `bmm150`, `ltr553`, `bm8563`, `axp2101`, `aw9523`) + Base (`scs0009-bus`, `m5ioe1`, `si12t`, `ina226`, `st25r3916`, `ir-transceiver`) |
| `m5-stopwatch` | M5Stack StopWatch | 468×468 1.75" round `co5300` QSPI AMOLED | `cst820`, `bmi270`, `rx8130`, `es8311`, haptic `pwm-output`, `m5pm1`, `m5ioe1`, 2 buttons |
| `eegoread-a4` | EEGOREAD A4 | 768×552 `uc8279c` SPI EPD | `gslx680`, `lm3630a`, `cw2015`, `battery-adc`, `bm8563`, 3 buttons, SPI SD |
| `seeed-sticky` | Seeed Studio reTerminal Sticky | 800×480 4-gray `ssd1677` SPI EPD | `gt911`, `bq27220`, `lsm6ds3`, `sht40`, `bm8563`, `pdm-mic`, `buzzer`, 3 buttons, SPI SD |

Inspect built-in boards and CPU backends before writing a custom board:
- Call `list_boards` to see all discovered board IDs and paths.
- Call `list_cpus` to see supported SoCs and reserved GPIO ranges (e.g. `esp32s3` SPI flash pins `26..=32` and OPI PSRAM pins `33..=37` when `psram_mode = "octal"`).
- Call `inspect_board` with `{ "board": "m5-stopwatch" }` or `{ "board": "/path/to/custom.toml" }` to inspect every bus, pin, and peripheral claim.

### Board TOML Structure

A board file consists of these top-level sections:
- `[board]` — `id`, `name`, `manufacturer`, optional `model`, optional `url` (official documentation URL), `description`.
- `[soc]` — `chip` (`"esp32s3"`), `flash_mb` (default `16`), `psram_mb` (default `8`), `psram_mode` (`"octal" | "quad" | "none"`), `console` (default `"auto"`), `usb_otg`, `rmt_loopback` (`[[tx, rx], ...]`).
- `[ui]` — `primary_display`, `primary_touch`, `shape` (`"rect" | "round" | "rounded-rect"`), `corner_radius`, `rotation` (`0 | 90 | 180 | 270`).
- `[buses.i2c.<name>]` — `sda`, `scl`, `freq_hz` (default `400000`), optional `port`.
- `[buses.spi.<name>]` — `sclk`, optional `mosi`, `miso`, QSPI `io0..io3`, `three_wire`.
- `[buses.uart.<name>]` — `tx`, `rx`, `baud` (default `115200`).
- `[buses.i2s.<name>]` — optional `mclk`, `bclk`, `ws`, `data_out`, `data_in`.
- `[[storage]]` — `kind = "sd-spi"` (`id`, `spi_bus`, `cs`, optional `cd`, `power`, `power_active_low`) or `kind = "sdmmc"` (`id`, `slot`, `clk`, `cmd`, `d0`, optional `d1..d3`, `cd`).
- `[network]` — `wifi`, `ble`, `default_ssid`, `default_password`.
- `[[peripherals]]` — Array of peripherals, each with `id`, optional `label`, `type`, and IC-specific fields.

### Virtual Expander Pin Syntax (`PinRef`)

Any pin field accepting `PinRef` supports either:
- A direct MCU GPIO integer: `rst = 13`, `pin = 0`
- A virtual pin on an I/O expander or PMIC (`"<expander_id>:<pin>"`): `rst = "ioe1:5"`, `power = "pm1:0"`, `pa_en = "aw9523:3"`

`microemu-machine` automatically builds the Virtual Expander Pin Graph so firmware writes to `m5ioe1`, `m5pm1`, or `aw9523` propagate directly to downstream displays, touch controllers, codecs, buttons, LEDs, and wireless ICs.

### Supported Peripheral `type` Reference (All 42 IC Models)

- **Displays (6)**: `ed047tc1` (parallel 16-gray EPD), `ssd1677` (SPI 4-gray EPD), `ed2208` (SPI Spectra 6 color EPD), `uc8279c` (SPI EPD), `co5300` (QSPI AMOLED), `ili9342c` (SPI IPS LCD)
- **Touch Controllers (5)**: `gt911`, `ft6336`, `cst820`, `gslx680`, `si12t`
- **PMICs, Chargers & Power Monitors (6)**: `m5pm1`, `axp2101`, `ip2315`, `cw2015`, `bq27220`, `ina226`
- **I/O Expanders (2)**: `m5ioe1`, `aw9523`
- **RTCs (2)**: `bm8563`, `rx8130`
- **Sensors (6)**: `bmi270`, `lsm6ds3`, `bmm150`, `sht40`, `ltr553`, `battery-adc`
- **Audio (5)**: `es8311`, `es7210`, `aw88298`, `pdm-mic`, `buzzer`
- **Wireless & Optical (3)**: `sx1262`, `st25r3916`, `ir-transceiver`
- **Actuators, Frontlights, LEDs & Buttons (6)**: `scs0009-bus`, `ws2812`, `lm3630a`, `pwm-output`, `rgb-composite-led`, `button`
- **Camera (1)**: `gc0308`

### Example Custom Board TOML

```toml
[board]
id = "my-esp32s3-dev"
name = "My ESP32-S3 LCD DevKit"
manufacturer = "Custom"
description = "ESP32-S3 with 320x240 ILI9342C SPI LCD, FT6336 touch, BMI270 IMU, and a user button."

[soc]
chip = "esp32s3"
flash_mb = 16
psram_mb = 8
psram_mode = "quad"
console = "auto"

[ui]
primary_display = "lcd"
primary_touch = "touch"
shape = "rect"
rotation = 0

[buses.i2c.sys]
sda = 12
scl = 11
freq_hz = 400000

[buses.spi.lcd_spi]
sclk = 36
mosi = 37
miso = 35

[[storage]]
id = "sdcard"
kind = "sd-spi"
spi_bus = "lcd_spi"
cs = 4

[network]
wifi = true
ble = true

[[peripherals]]
id = "lcd"
type = "ili9342c"
spi_bus = "lcd_spi"
width = 320
height = 240
cs = 3
dc = 38
rst = 15

[[peripherals]]
id = "touch"
type = "ft6336"
i2c_bus = "sys"
address = 0x38
width = 320
height = 240
int = 21

[[peripherals]]
id = "imu"
type = "bmi270"
i2c_bus = "sys"
address = 0x68

[[peripherals]]
id = "btn_user"
label = "User Button"
type = "button"
pin = 0
```

### Validating, Saving, and Running Inline

1. Validate TOML (and optionally persist it to disk) with `validate_board_config`:
   ```json
   {
     "toml_content": "[board]\nid = \"my-esp32s3-dev\"\n...",
     "save_path": "boards/my-esp32s3-dev.toml"
   }
   ```
2. Run without even writing a file by passing `board_toml` directly to `start_machine`:
   ```json
   {
     "board_toml": "[board]\nid = \"my-esp32s3-dev\"\n...",
     "firmware": "build/merged-flash.bin"
   }
   ```

---

## 3. How to Run ESP32 Firmware

### Building a Merged Flash Image

`esp-emu` expects a **full merged flash binary** (bootloader + partition table + app at flash offset `0x0`), **not** an app-only `.bin`:

```sh
# ESP-IDF v5+ (recommended)
idf.py build
idf.py merge-bin -o build/merged-flash.bin

# Or directly with esptool.py from inside build/
esptool.py --chip esp32s3 merge_bin -o build/merged-flash.bin @flash_args
```

Optional files and options you can pass alongside `firmware` in `start_machine`:
- `elf` — Application `.elf` for panic backtrace decoding, BLE symbols, and GDB source-level debugging.
- `efuse` — Custom eFuse binary image.
- `sd_image` — Raw FAT/disk image mounted on the board's `[[storage]]` (`sd-spi` or `sdmmc`).
- `net` (`"user"`), `wifi_ssid`, `wifi_password` — Emulated Wi-Fi / TCP-IP networking.
- `ui_addr` — Optional live Web UI bind address (e.g. `"127.0.0.1:0"` to auto-pick a port; `start_machine` returns `ui_url`).
- `connect_cosim` + `cosim_tcp` — Attach to an already-running external `esp-emu` instead of spawning one.

Pass file paths directly for `firmware`, `elf`, `efuse`, and `sd_image`. If `upload_artifact` is available in your tool list, you can also upload files first and pass `firmware_upload_id`, `elf_upload_id`, `efuse_upload_id`, or `sd_upload_id`.

### Starting and Managing Sessions

Call `start_machine` (ports for `cosim_tcp`, `control_tcp`, and `gdb_port: 0` are auto-allocated on `127.0.0.1` so concurrent sessions never collide):

```json
{
  "board": "m5-stopwatch",
  "firmware": "/path/to/build/merged-flash.bin",
  "elf": "/path/to/build/app.elf",
  "ui_addr": "127.0.0.1:0",
  "session_id": "watch-test"
}
```

- `session_id` is optional on all subsequent tools — when omitted, the most recently started/active session is targeted.
- Use `list_sessions` to view running sessions and their status, `reset_machine` to hard/soft reset, and `stop_machine` to terminate `esp-emu` and free ports.

---

## 4. How to Debug ESP32 Programs

### 1. UART Log Inspection & Synchronization

- **Wait for boot or a specific log milestone** with `wait_for_uart`:
  ```json
  { "pattern": "app_main", "timeout_ms": 10000 }
  ```
  On match, `wait_for_uart` returns `matched_line_index` and `next_line` (`matched_line_index + 1`). Pass `next_line` as `since_line` in follow-up calls so chained waits never skip lines. If the session exits or fails while waiting, `wait_for_uart` returns immediately with `"session_exited": true` and includes `"crash"` if a firmware crash was detected.
- **Read logs incrementally** using the monotonic `next_line` cursor returned by `get_uart_logs` (also reports `total_lines` and `dropped_lines` if the 2000-line ring buffer wraps):
  ```json
  { "since_line": 0, "tail": 100 }
  ```
- **Hunt for crashes and errors** using `filter` (case-insensitive by default):
  - `{ "filter": "Guru Meditation" }`
  - `{ "filter": "assert" }`
  - `{ "filter": "Backtrace" }`
  - `{ "filter": "E (", "case_sensitive": true }`
- Inspect bus/peripheral host events and raw IC registers with `get_event_logs` and `get_state` (`peripheral_id` filters to one IC).

### 2. Visual Display Verification (`wait_for_display` & `screenshot`)

- Wait for the first frame or a UI redraw after interaction (exits early with `"session_exited": true` if the session stops):
  ```json
  { "wait_change": true, "wait_idle": true, "timeout_ms": 8000 }
  ```
- Capture a screenshot via `screenshot` — returns BOTH structured JSON metadata (`generation`, `refresh_count`, `busy`, `width`, `height`, `sim_time_ns`) AND a native MCP `image/png` block so multimodal agents can inspect the screen directly:
  ```json
  {
    "wait_idle": true,
    "min_generation": 2,
    "timeout_ms": 5000,
    "save_path": "/tmp/screen-after-tap.png"
  }
  ```
- For e-paper displays (`ssd1677`, `ed2208`, `uc8279c`, `ed047tc1`), always set `"wait_idle": true` so capture waits until the EPD refresh finishes.

### 3. Simulating Touch, Buttons, Sensors & Wireless Inputs

- **Touch** (`touch` auto-resolves the board's `primary_touch` if `peripheral_id` is omitted):
  ```json
  { "action": "tap", "x": 234, "y": 234, "duration_ms": 80 }
  ```
  Actions: `"tap"`, `"down"`, `"move"`, `"up"`, `"zone"` (for `si12t` capacitive zones with `zone` and `intensity`).
- **Buttons** (`button`):
  ```json
  { "peripheral_id": "btn_a", "action": "click", "duration_ms": 120 }
  ```
  Actions: `"click"`, `"press"`, `"release"`.
- **Any peripheral via `send_peripheral_command`** (`{ "peripheral_id": "<id>", "command": { "cmd": "...", ... } }`):
  - Touch:
    - `{ "cmd": "touch_down", "x": 120, "y": 80, "id": 0 }`
    - `{ "cmd": "touch_move", "x": 160, "y": 80, "id": 0 }`
    - `{ "cmd": "touch_up", "id": 0 }`
    - `{ "cmd": "touch_tap", "x": 120, "y": 80, "duration_ms": 80 }`
    - `{ "cmd": "touch_zone", "zone": 1, "intensity": 220 }`
  - Buttons:
    - `{ "cmd": "button_press" }`
    - `{ "cmd": "button_release" }`
    - `{ "cmd": "button_click", "duration_ms": 100 }`
  - Sensors & Power:
    - `{ "cmd": "set_imu", "ax": 0.0, "ay": 0.0, "az": 1.0, "gx": 0.0, "gy": 15.0, "gz": 0.0 }`
    - `{ "cmd": "set_mag", "mx": 25.0, "my": -10.0, "mz": 42.0 }`
    - `{ "cmd": "set_environment", "temp_c": 26.5, "humidity_pct": 55.0 }`
    - `{ "cmd": "set_light_prox", "lux": 450.0, "proximity": 120 }`
    - `{ "cmd": "set_battery", "voltage_mv": 3850, "percent": 65, "charging": true, "vbus_present": true }`
  - Wireless, Audio & Camera:
    - `{ "cmd": "lora_inject_rx", "payload": [72, 101, 108, 108, 111], "rssi": -72, "snr": 9 }`
    - `{ "cmd": "nfc_tag_present", "uid": [4, 17, 34, 51, 68, 85, 102], "ndef_text": "https://example.com" }`
    - `{ "cmd": "nfc_tag_remove" }`
    - `{ "cmd": "ir_send_nec", "address": 4, "command": 8 }`
    - `{ "cmd": "mic_inject_tone", "freq_hz": 440.0, "duration_ms": 250 }`
    - `{ "cmd": "camera_set_pattern", "pattern": "colorbars" }`
  - Extensible:
    - `{ "cmd": "custom", "action": "my_action", "args": {} }`

### 4. Hardware Control, Reset & Virtual SD Card

- `reset_machine`: `{ "soft": false }` (hard reset via `--control-tcp`) or `{ "soft": true }` (software reset).
- `control_command`: raw `esp-emu --control-tcp` commands:
  - `{ "command": "ping" }`
  - `{ "command": "en low" }` / `{ "command": "en high" }` (hold or release CHIP_EN reset pin)
  - `{ "command": "sd eject" }` / `{ "command": "sd insert /path/to/sd.img,cs=4" }`
- **Virtual FAT32 SD Card** (`sd_list_files`, `sd_read_file`, `sd_write_file`, `sd_delete_file`):
  - `sd_write_file` creates and attaches a 64 MiB FAT32 SD image automatically if none is attached, writes UTF-8 or base64 data (creating parent directories), and remounts the live SD card (`remount: true` by default) so firmware sees updated files immediately.
  - `sd_list_files` (`path`, `recursive`), `sd_read_file` (`path`, optional `encoding: "utf8" | "base64"`), and `sd_delete_file` (`path`, `remount`) inspect and maintain SD contents without external mount tools.

### 5. Automatic Crash Detection & Symbolized Stack Traces (`get_crash_report`)

- `microemu` continuously monitors UART and `esp-emu` stderr for ESP32 crash signatures (`Guru Meditation Error`, `abort()`, `assert failed`, task/interrupt watchdog, stack canary watchpoint, RISC-V/Xtensa register dumps, `Backtrace:` lines, and non-zero `esp-emu` exits) and drains output pipes on exit so backtraces are never truncated.
- **Automatic ELF/DWARF symbolization**: Pass `elf` to `start_machine`, or place the application `.elf` next to the merged firmware `.bin` (sibling `.elf` files are auto-discovered automatically, ignoring `bootloader`/`partition`/`rom` ELFs). Stack trace addresses are resolved in pure Rust to function names, inlined frames, and `file:line`.
- **Inspect or re-symbolize a crash on demand** with `get_crash_report`:
  ```json
  { "elf": "build/app.elf", "include_logs": true }
  ```
  Returns `{ crashed, session_id, status, crash }` with `reason`, `pc`, `excvaddr`, `registers`, `frames`, `formatted` (human-readable stack trace), and optional `uart_tail`/`stderr_tail`.
- Crashes are also surfaced automatically in `list_sessions` (`crashed`, `crash_reason`, `crash_summary`), `get_state` (`last_crash`, plus optional `include_stderr: true`), and early exits of `wait_for_uart` / `wait_for_display` (`"session_exited": true`, `"crash": ...`).

### 6. Source-Level GDB Debugging

1. Start the session with `gdb_port` (`0` auto-allocates a free TCP port, or pass an explicit port like `3333`), `gdb_halt: true`, and `elf`:
   ```json
   {
     "board": "m5-stopwatch",
     "firmware": "build/merged-flash.bin",
     "elf": "build/app.elf",
     "gdb_port": 0,
     "gdb_halt": true
   }
   ```
   Read the assigned `gdb_port` from the `start_machine` response.
2. Connect with `xtensa-esp32s3-elf-gdb`:
   ```sh
   # Interactive GDB session
   xtensa-esp32s3-elf-gdb build/app.elf \
     -ex "target remote 127.0.0.1:<gdb_port>" \
     -ex "break app_main" \
     -ex "continue"

   # Non-interactive batch backtrace & register dump
   xtensa-esp32s3-elf-gdb -batch build/app.elf \
     -ex "target remote 127.0.0.1:<gdb_port>" \
     -ex "info registers" \
     -ex "bt full"
   ```

### 7. Troubleshooting

- **Firmware produces no UART output or crashes immediately at boot**: Verify `firmware` is a **merged flash image** starting at `0x0` (including bootloader + partition table + app), not `build/<project>.bin`.
- **E-paper screenshot looks stale or partially updated**: Pass `"wait_idle": true` (and `"min_generation"` after interactions) to `screenshot` or `wait_for_display`.
- **M5PaperS3 (`ed047tc1`) blank framebuffer**: Upstream `esp-emu` does not yet expose an ESP32-S3 `LCD_CAM` parallel i80 DMA pixel stream in `esp_cosim.proto`. Control GPIOs, `gt911` touch, `bmi270` IMU, `bm8563` RTC, `battery-adc`, `buzzer`, and LEDs work over cosim, while live `ed047tc1` pixel streaming awaits upstream `esp-emu` support.
- **Port collisions across concurrent sessions**: Omit `cosim_tcp` and `control_tcp` (and set `gdb_port: 0` when debugging) so `microemu` auto-allocates ephemeral free localhost ports.
