# microemu

A modular, full-machine ESP32 emulator built on top of [`espressif/esp-emulator`](https://github.com/espressif/esp-emulator) (`esp-emu`).

Each target hardware device is described purely as a declarative `.toml` configuration file in [`boards/`](boards/), completely decoupled from peripheral IC implementations and CPU/SoC backends.

## Supported Boards (ESP32-S3)

| Board ID | Device | Display | Key Peripherals |
|---|---|---|---|
| `m5-papers3` | **M5Stack PaperS3** | 4.7" 960×540 16-gray ED047TC1 parallel EPD | GT911 touch, BMI270 IMU, BM8563 RTC, Battery ADC + CHG_STAT, PWM Buzzer, Status LED, Power-off latch, SPI microSD |
| `m5-papermono` | **M5Stack PaperMono** | 3.97" 800×480 4-gray SSD1677 SPI EPD | FT6336G touch, Frontlight (M5PM1 PWM0), SX1262 LoRa, ST25R3916 NFC, PDM Mic, Buzzer, BMI270 IMU, RX8130CE RTC, M5PM1, IP2315 charger, M5IOE1, Composite RGB LED, 2 buttons, 4-bit SDMMC |
| `m5-papercolor` | **M5Stack PaperColor** | 4.0" 400×600 Spectra 6 (ED2208) 6-color SPI EPD | ES8311 DAC + AW8737A PA, ES7210 Mic ADC, SHT40 Temp/Humidity, RX8130CE RTC, M5PM1, 2× WS2812 RGB LEDs, IR TX, 3 tactile buttons, SPI microSD |
| `m5-stackchan` | **M5Stack Stack-Chan** | 2.0" 320×240 ILI9342C IPS LCD | CoreS3 (FT6336U touch, GC0308 0.3MP DVP camera, AW88298 I2S amp, ES7210 mic ADC, BMI270 IMU, BMM150 mag, LTR-553 ALS/Prox, BM8563 RTC, AXP2101 PMIC, AW9523 IOE, SPI microSD) + Base (2× Feetech SCS0009 UART servos, PY32 IOE + 12× RGB LEDs, Si12T 3-zone top touch, INA226 power monitor, ST25R3916 NFC, IR TX/RX) |
| `m5-stopwatch` | **M5Stack StopWatch** | 1.75" 468×468 Round CO5300 QSPI AMOLED | CST820 touch, BMI270 IMU, RX8130CE RTC, ES8311 codec + AW8737A amp, Haptic vibration motor, M5PM1, M5IOE1, 2 side buttons |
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
│   ├── microemu-machine           # Machine orchestrator + Virtual Expander Pin Graph (M5PM1/M5IOE1/AW9523 -> downstream ICs) + ELF/DWARF crash symbolizer
│   ├── microemu-ui                # Embedded single-session Web UI & reusable 60 FPS WebSocket streamer (`handle_ws`)
│   ├── microemu-server               # Unified `microemu serve` backend: Web UI workbench, REST API, artifact uploads, pure-Rust FAT32 virtual SD card, MCP (HTTP/stdio), and Agent Skill (`SKILL.md`)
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
   cargo run -- inspect m5-stackchan
   ```

3. Launch the unified **Web UI workbench, REST API, and MCP server**:
   ```sh
   cargo run -- serve --bind 127.0.0.1:8090
   ```
   Open `http://127.0.0.1:8090/` in your browser:
   - **Live Emulator Workbench**: Multi-session live 60 FPS WebSocket display, touch/button/sensor/wireless controls, UART & peripheral event logs, automatic crash detection + ELF/DWARF backtrace symbolization, and PNG screenshots.
   - **Board Editor & Artifact Uploads**: Browse, edit, validate, and save custom `.toml` boards; drag-and-drop firmware `.bin`/`.hex`, `.elf` symbols, `.efuse`, and SD images.
   - **Virtual FAT32 SD Card & Local Folder Sync**: Create, browse, edit, upload/download, and delete files in virtual FAT32 SD images pre-launch or live (with automatic `sd eject`/`sd insert` remounting), plus one-click local folder Push/Pull/Auto-Sync via the browser File System Access API.
   - **Real Hardware (Web Serial)**: Flash ESP32 devices directly from Chrome/Edge over Web Serial, view live serial output, symbolize real-hardware panics via `POST /api/crash/analyze`, and manage real-hardware SD cards via the browser File System Access API.

4. Or run a single board directly from the CLI:
   ```sh
   cargo run -- run --board m5-stopwatch --firmware path/to/merged-binary.bin --ui 127.0.0.1:8080
   ```

5. Run the full test suite (including live `esp-emu` co-simulation registration across all 6 boards):
   ```sh
   cargo test --workspace
   ```

## `microemu serve` & `microemu mcp`

- **`microemu serve`** — Unified HTTP server exposing the **Web UI workbench**, **stateless REST API**, **connection-scoped WebSocket session**, and **HTTP MCP**:
  ```sh
  microemu serve --bind 127.0.0.1:8090
  ```
  - Ephemeral disk temp-dir storage: each server creates a single unique directory under the OS temp dir (`microemu-server-<pid>-<seq>/`), isolates every WebSocket, HTTP MCP, and crash-analysis workspace as a subdirectory inside it, removes each subdirectory immediately on disconnect / `DELETE /mcp` / request completion, and deletes the entire temp directory on server shutdown.
  - Web UI workbench: `http://127.0.0.1:8090/`
  - Stateless REST API: `http://127.0.0.1:8090/api` (`/api/boards`, `/api/boards/{board}`, `/api/boards/validate`, `/api/cpus`, `/api/crash/analyze`, `/api/skill`)
  - Connection-scoped WebSocket session: `ws://127.0.0.1:8090/api/session/ws` — owns all firmware/ELF/eFuse uploads, virtual FAT32 SD card images, and the active `esp-emu` instance; disconnecting immediately stops the emulator and deletes its workspace subdirectory.
  - Streamable HTTP MCP: `http://127.0.0.1:8090/mcp` — each initialized `Mcp-Session-Id` gets its own isolated ephemeral workspace subdirectory; `DELETE /mcp` deletes that session's subdirectory, and server shutdown stops all sessions and deletes the entire server temp directory (health at `/health`, skill at `/skill`).

- **`microemu mcp`** — Pure [Model Context Protocol (MCP)](https://modelcontextprotocol.io/) server + Agent Skill (`SKILL.md`) **without Web UI or REST API**:
  - Uses a single server-owned disk temp directory under the OS temp dir; cleans up per-session subdirectories on `DELETE /mcp` and deletes the entire temp directory on `stdio` EOF / Ctrl-C / server shutdown.
  - **Local `stdio` transport (default, for Claude Desktop / Cursor / Windsurf / CLI MCP clients):**
    ```sh
    microemu mcp
    # or explicitly: microemu mcp --transport stdio
    ```
    In `stdio` mode, upload tools are disabled and local file paths (`firmware`, `elf`, `efuse`, `sd_image`) are passed and used directly without copying into temporary upload storage.
  - **MCP-only HTTP transport (Streamable HTTP `/mcp`, no `/` Web UI or `/api/*`):**
    ```sh
    microemu mcp --transport http --bind 127.0.0.1:8090
    ```
    HTTP MCP sessions enable `upload_artifact`, `list_uploads`, and `delete_upload` (and `*_upload_id` parameters) backed by each session's ephemeral temp workspace.
  - **Print or export the shipped Agent Skill (`SKILL.md`):**
    ```sh
    microemu mcp --print-skill
    microemu mcp --export-skill ~/.agents/skills/microemu
    ```

### Docker Compose

Build and launch the unified `microemu serve` container (with `esp-emu` bundled) using [`compose.yaml`](compose.yaml):

```sh
docker compose up --build -d
```

- **Web UI workbench:** `http://127.0.0.1:8090/`
- **REST API:** `http://127.0.0.1:8090/api`
- **Streamable HTTP MCP endpoint:** `http://127.0.0.1:8090/mcp` (health check: `http://127.0.0.1:8090/health`)
- **Mount a host firmware workspace into `/workspace`:**
  ```sh
  MICROEMU_WORKSPACE=/path/to/project docker compose up --build -d
  ```
