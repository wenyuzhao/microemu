# microemu

Modular, full-machine ESP32 emulator built on [`espressif/esp-emulator`](https://github.com/espressif/esp-emulator) (`esp-emu`). Boards are defined declaratively in [`boards/`](boards/), decoupled from peripheral IC models and CPU backends. Includes an interactive Web UI workbench and an MCP server for AI-assisted debugging alongside the CLI.

## Supported SoCs & Boards

**SoCs:** `esp32s3`

| Board ID | Device | SoC |
|---|---|---|
| [`m5-papers3`](boards/m5-papers3.toml) | [M5Stack PaperS3](https://docs.m5stack.com/en/core/PaperS3) | `esp32s3` |
| [`m5-papermono`](boards/m5-papermono.toml) | [M5Stack PaperMono](https://docs.m5stack.com/en/core/PaperMono) | `esp32s3` |
| [`m5-papercolor`](boards/m5-papercolor.toml) | [M5Stack PaperColor](https://docs.m5stack.com/en/core/PaperColor) | `esp32s3` |
| [`m5-stackchan`](boards/m5-stackchan.toml) | [M5Stack Stack-Chan](https://docs.m5stack.com/en/StackChan) | `esp32s3` |
| [`m5-stopwatch`](boards/m5-stopwatch.toml) | [M5Stack StopWatch](https://docs.m5stack.com/en/core/StopWatch) | `esp32s3` |
| [`eegoread-a4`](boards/eegoread-a4.toml) | [EEGOREAD A4](https://www.eegoread.com/products/eegoread-a4) | `esp32s3` |
| [`seeed-sticky`](boards/seeed-sticky.toml) | [Seeed Studio reTerminal Sticky](https://github.com/Seeed-Projects/OSHW-reTerminal-Sticky) | `esp32s3` |

## Quick Start

```sh
# 1. List / inspect boards
cargo run -- list-boards
cargo run -- inspect m5-stopwatch

# 2. Start unified HTTP server (Web UI at /, REST/WS at /api, HTTP MCP at /mcp)
cargo run -- serve --bind 127.0.0.1:8090

# 3. Start local stdio MCP server (or `--transport http` for MCP-only HTTP)
cargo run -- mcp

# 4. Or run a single board directly from CLI
cargo run -- run --board m5-stopwatch --firmware merged.bin --ui 127.0.0.1:8080

# 5. Run tests
cargo test --workspace
```

## Docker Compose

```sh
docker compose up --build -d
# Mount host firmware into /workspace:
MICROEMU_WORKSPACE=/path/to/project docker compose up --build -d
```

Exposes Web UI (`http://127.0.0.1:8090/`), REST/WS (`/api`), and HTTP MCP (`http://127.0.0.1:8090/mcp`).
