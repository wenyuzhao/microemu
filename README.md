# microemu

A modular, full-machine ESP32 emulator built on top of [`espressif/esp-emulator`](https://github.com/espressif/esp-emulator) (`esp-emu`).

Each target hardware device is described purely as a declarative `.toml` configuration file in [`boards/`](boards/), completely decoupled from peripheral IC implementations and CPU/SoC backends.

## Supported Boards (ESP32-S3)

| Board ID | Device | Display | Key Peripherals |
|---|---|---|---|
| `m5papers3` | **M5Stack PaperS3** | 4.7" 960×540 16-gray ED047TC1 parallel EPD | GT911 touch, BMI270 IMU, BM8563 RTC, Battery ADC + CHG_STAT, PWM Buzzer, Status LED, Power-off latch, SPI microSD |
| `m5papermono` | **M5Stack PaperMono** | 3.97" 800×480 4-gray SSD1677 SPI EPD | FT6336G touch, Frontlight (M5PM1 PWM0), SX1262 LoRa, ST25R3916 NFC, PDM Mic, Buzzer, BMI270 IMU, RX8130CE RTC, M5PM1, IP2315 charger, M5IOE1, Composite RGB LED, 2 buttons, 4-bit SDMMC |
| `m5papercolor` | **M5Stack PaperColor** | 4.0" 400×600 Spectra 6 (ED2208) 6-color SPI EPD | ES8311 DAC + AW8737A PA, ES7210 Mic ADC, SHT40 Temp/Humidity, RX8130CE RTC, M5PM1, 2× WS2812 RGB LEDs, IR TX, 3 tactile buttons, SPI microSD |
| `m5stack-chan` | **M5Stack Stack-Chan** | 2.0" 320×240 ILI9342C IPS LCD | CoreS3 (FT6336U touch, GC0308 0.3MP DVP camera, AW88298 I2S amp, ES7210 mic ADC, BMI270 IMU, BMM150 mag, LTR-553 ALS/Prox, BM8563 RTC, AXP2101 PMIC, AW9523 IOE, SPI microSD) + Base (2× Feetech SCS0009 UART servos, PY32 IOE + 12× RGB LEDs, Si12T 3-zone top touch, INA226 power monitor, ST25R3916 NFC, IR TX/RX) |
| `m5stopwatch` | **M5Stack StopWatch** | 1.75" 466×466 Round CO5300 QSPI AMOLED | CST820 touch, BMI270 IMU, RX8130CE RTC, ES8311 codec + AW8737A amp, Haptic vibration motor, M5PM1, M5IOE1, 2 side buttons |
| `eegoread-a4` | **EEGOREAD A4** | 3.98" 768×552 UC8279C SPI EPD | GSLX680 touch (with FW upload & calibration), LM3630A dual warm/cool frontlight, CW2015 fuel gauge, Battery ADC fallback, PCF8563/BM8563 RTC, Power latch, 3 tactile buttons (Up/Down/Power), SPI microSD |

## Architecture

```text
microemu
├── proto/esp_cosim.proto          # Official esp-emu co-simulation v1 protobuf contract
├── boards/*.toml                  # Pure declarative board definitions (buses, storage, peripherals)
├── crates/
│   ├── microemu-core              # CPU-agnostic traits (CpuBackend, Peripheral, PinRef, Framebuffer, AudioBuffer)
│   ├── microemu-config            # TOML schema, loader, bus/pin/address conflict validator
│   ├── microemu-cosim             # Protobuf wire client (--cosim-tcp), host control (--control-tcp), esp-emu runner
│   ├── microemu-peripherals       # Reusable protocol-accurate IC models (displays, touch, PMICs, IOEs, sensors, audio, LoRa, NFC, IR, servos, camera)
│   ├── microemu-machine           # Machine orchestrator + Virtual Expander Pin Graph (M5PM1/M5IOE1/AW9523 -> downstream ICs)
│   ├── microemu-ui                # Embedded Web UI + REST API (live display, screenshots, touch, buttons, sensors, LEDs, LoRa/NFC/IR injectors, UART log)
│   ├── microemu-mcp               # Model Context Protocol (MCP) server (stdio + Streamable HTTP / legacy SSE) & shipped Agent Skill (`SKILL.md`)
│   └── microemu-cli               # CLI binary (`microemu`) & integration tests
```

### Extending with New CPUs or Boards

- **Add a new board:** Create a `.toml` file under `boards/` referencing existing peripheral IC types and bus pin assignments — zero Rust changes needed.
- **Add a new CPU/SoC:** Implement `microemu_core::CpuBackend` (chip descriptor, GPIO bounds, `esp-emu` CLI translation) and register it in `CpuBackendRegistry::with_builtins()`.

## Quick Start

1. Install `esp-emu` from `espressif/esp-emulator`:
   ```sh
   curl -fsSL https://raw.githubusercontent.com/espressif/esp-emulator/main/install.sh | sh
   ```

2. Inspect & validate all boards:
   ```sh
   cargo run -- list-boards
   cargo run -- validate-all
   cargo run -- inspect m5stack-chan
   ```

3. Run a board with a merged ESP32-S3 firmware image:
   ```sh
   cargo run -- run --board m5stopwatch --firmware path/to/merged-binary.bin --ui 127.0.0.1:8080
   ```
   Open `http://127.0.0.1:8080` in your browser for the live interactive display, touch, buttons, sensors, LEDs, wireless injectors, and UART console.

   The embedded REST API also supports scripted screenshot capture via `/api/screenshot`:
   - `GET /api/screenshot` — Returns PNG (`?display=<id>&wait_idle=true&min_generation=N&timeout_ms=5000&download=true`) or JSON metadata + base64 PNG (`?format=json`).
   - `POST /api/screenshot` — Accepts JSON `{ "display", "wait_idle", "min_generation", "timeout_ms", "save_path", "include_base64" }` and optionally writes the PNG directly to `save_path`.

4. Run the full test suite (including live `esp-emu` co-simulation registration across all 6 boards):
   ```sh
   cargo test --workspace
   ```

## MCP Server & Agent Skill

`microemu` ships an integrated [Model Context Protocol (MCP)](https://modelcontextprotocol.io/) server and an embedded Agent Skill (`SKILL.md`) so AI agents can configure boards, launch ESP32 firmware, inspect UART logs, capture native PNG screenshots, simulate touch/buttons/sensors, and drive GDB debugging.

- **Local stdio transport (default, for Claude Desktop / Cursor / Windsurf / CLI MCP clients):**
  ```sh
  microemu mcp --transport stdio
  ```
- **HTTP transport (Streamable HTTP at `/mcp`, legacy SSE at `/sse` + `/messages`, `/health`, `/skill`):**
  ```sh
  microemu mcp --transport http --bind 127.0.0.1:8090 --path /mcp
  ```
- **Print or export the shipped Agent Skill (`SKILL.md`):**
  ```sh
  microemu mcp --print-skill
  microemu mcp --export-skill ~/.agents/skills/microemu
  ```

### Docker Compose

Build and launch the HTTP MCP server (with `esp-emu` bundled) using [`compose.yaml`](compose.yaml):

```sh
docker compose up --build -d
```

- **Streamable HTTP MCP endpoint:** `http://127.0.0.1:8090/mcp` (health check: `http://127.0.0.1:8090/health`)
- **Mount a host firmware workspace into `/workspace`:**
  ```sh
  MICROEMU_WORKSPACE=/path/to/project docker compose up --build -d
  ```
