# AGENTS.md

Guidance for coding agents working in `microemu`.

## Overview

`microemu` is a modular, full-machine ESP32 emulator (Rust edition 2024 workspace) built on `espressif/esp-emulator` (`esp-emu`). Hardware boards are declared in `boards/*.toml`, decoupled from CPU backends and virtual peripheral ICs.

## Workspace Layout

- `boards/*.toml` — Declarative board configs (`<vendor>-<product>.toml`, single dash).
- `proto/esp_cosim.proto` — Official `esp-emu` co-simulation v1 protobuf contract.
- `crates/microemu-core` — CPU/peripheral traits (`CpuBackend`, `Peripheral`, `HostCommand`, `PinRef`, `Framebuffer`).
- `crates/microemu-config` — TOML board schema (`BoardConfig`, `BoardMeta`, `PeripheralSpec`), loader, and bus/pin/address conflict validator.
- `crates/microemu-cosim` — Protobuf cosim client (`--cosim-tcp`), control client (`--control-tcp`), `esp-emu` process runner (captures stdout + stderr and drains pipes on exit), and `build.rs` bundling/extracting `esp-emu`.
- `crates/microemu-peripherals` — Reusable protocol-accurate virtual IC models (displays, touch, PMICs, IO expanders, RTCs, sensors, audio, LoRa, NFC, IR, servos, camera, LEDs, buttons).
- `crates/microemu-machine` — Machine orchestrator, Virtual Expander Pin Graph, screenshot capture (`Screenshot`, `ScreenshotOptions`), and pure-Rust cross-arch ELF/DWARF crash analyzer (`crash.rs`, sibling `.elf` auto-discovery).
- `crates/microemu-ui` — Single-session Web UI for `microemu run --ui` and reusable 60 FPS WebSocket streamer (`handle_ws`).
- `crates/microemu-server` — Unified `serve` & `mcp` backend:
  - `rest.rs` — Stateless HTTP endpoints + embedded Web UI (`/`).
  - `ws_session.rs` — Connection-scoped ephemeral WebSocket session (`GET /api/session/ws`).
  - `protocol.rs`, `tools.rs`, `transport.rs`, `skill.rs` — Streamable HTTP (`/mcp`) & `stdio` MCP server + bundled `skill/SKILL.md`.
  - `session.rs`, `uploads.rs`, `sdcard.rs` — Session manager, ephemeral temp workspaces, pure-Rust MBR/FAT32 LFN SD card image engine.
  - `static/workbench.html`, `static/esp_flasher.js` — Embedded zero-CDN Web UI workbench + Web Serial ESP32 flasher/monitor/SD bridge.
- `crates/microemu-cli` — `microemu` CLI binary (`list-boards`, `list-cpus`, `inspect`, `validate-all`, `run`, `serve`, `mcp`) and integration tests.

## Architecture & Invariants

1. **Board Naming & Schema**
   - Every board file in `boards/` MUST follow `<vendor>-<product>.toml` with a single dash (e.g., `m5-papers3.toml`, `eegoread-a4.toml`) and matching `[board].id`.
   - `[board]` supports optional `url` for official hardware documentation; keep built-in board URLs verified and live.
   - Adding a board must require only a `.toml` file — no Rust code changes.

2. **Bundled `esp-emu` (`crates/microemu-cosim/build.rs`)**
   - `build.rs` resolves/downloads and gzip-compresses `esp-emu` (`flate2`) into `OUT_DIR` and embeds it into `microemu`. Env overrides: `MICROEMU_ESP_EMU_BIN`, `MICROEMU_ESP_EMU_VERSION`, `MICROEMU_ESP_EMU_FORCE_DOWNLOAD`, `MICROEMU_ESP_EMU_SKIP_EMBED`.
   - At runtime, `resolve_esp_emu_bin` atomically extracts the embedded binary once to `~/.cache/microemu/esp-emu-<hash>` unless `--esp-emu <PATH>` is explicitly provided.

3. **CLI Subcommand Boundaries & MCP Transports**
   - `microemu serve` — Unified HTTP server: `/` (Web UI), stateless `/api/*` (`cpus`, `boards`, `boards/{board}`, `boards/validate`, `crash/analyze`, `skill`), connection-scoped `/api/session/ws`, and Streamable HTTP `/mcp` (`POST` & `DELETE` only).
   - `microemu mcp` — MCP-only (`stdio` default, or `--transport http` at `/mcp` with **no** Web UI and **no** `/api/*`).
   - Do **not** add legacy SSE MCP endpoints (`/sse`, `/messages`, or `GET /mcp` SSE).
   - Always parse `Cli::parse()` before initializing tracing; `serve` and `mcp` MUST write tracing logs exclusively to `stderr` so `stdio` `stdout` stays 100% valid JSON-RPC.
   - In `stdio` MCP mode (`allow_uploads: false`), upload tools (`upload_artifact`, `list_uploads`, `delete_upload`) and `*_upload_id` schema parameters MUST be hidden and rejected at runtime. Local file paths (`firmware`, `elf`, `efuse`, `sd_image`) MUST be used directly in place — never copied into `ArtifactStore` and never deleted on stop/shutdown.

4. **Stateless REST & Ephemeral Disk TempDir Lifecycle**
   - Do not add stateful `/api/sessions*`, `/api/uploads*`, or `/api/sd/images*` REST routes; all stateful emulator/upload/SD operations belong inside `GET /api/session/ws`.
   - Do not expose CLI flags for upload storage or temp directories. Each server creates one unique temp root under `std::env::temp_dir()`.
   - Every WS connection, HTTP MCP `Mcp-Session-Id`, and stateless `/api/crash/analyze` request gets a child subdir under that temp root, deleted immediately on disconnect / `DELETE /mcp` / request exit. Server shutdown (`Ctrl-C` / `shutdown()` / `Drop`) MUST stop all child processes and delete the entire server temp root.

5. **Embedded `SKILL.md` (`crates/microemu-server/skill/SKILL.md`)**
   - Written strictly for an **already-connected** MCP agent: do NOT include MCP server installation, startup, client JSON config, or transport jargon (`stdio`, `HTTP MCP`, `--transport`, `--print-skill`).
   - `skill::render_skill(allow_uploads)` dynamically adapts upload instructions to the active session's capabilities.
   - Keep the custom board TOML example in `SKILL.md` valid (tests parse, validate, and offline-instantiate it).

6. **Web UI & Virtual FAT32 SD Card**
   - `static/workbench.html` and `static/esp_flasher.js` are embedded via `include_str!` and must have zero external CDN dependencies.
   - In `esp_flasher.js`, ROM bootloader compressed writes MUST stay at 1 KiB (`0x400`) SLIP packet size (no RAM stub assumed).
   - `sdcard.rs` must keep per-image mutex locking across all public operations and remain `fsck.vfat -n -S -U` clean.

## Verification Checklist

Run these before finishing changes:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

When touching specific areas, also run:
- `docker compose -f compose.yaml config` (when editing `Dockerfile` or `compose.yaml`)
- `node --check crates/microemu-server/static/esp_flasher.js` and syntax-check the extracted `<script>` block from `crates/microemu-server/static/workbench.html` (when editing Web UI static assets)
