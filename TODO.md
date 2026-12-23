# TODO

## ESP32-S3 LCD_CAM (i80 8-bit Parallel DMA) Pixel Stream — M5PaperS3 (`ED047TC1`)

### Current Status
- **Affected board**: `boards/m5-papers3.toml` (M5PaperS3, 960×540 16-level grayscale EPD `ED047TC1`).
- **Already implemented in `microemu`**:
  - `ED047TC1` display driver (`crates/microemu-peripherals/src/display/ed047tc1.rs`) models the 2-bit-per-pixel electrophoretic LUT (`0b00`=hold, `0b01`=darken, `0b10`=lighten), GPIO control signals (`CKV`, `SPV`, `SPH`, `LE`, `OE`, `PWR`, `MODE`), frame/row timing, and `on_parallel_write(&[u8], sim_time_ns, &mut actions)`.
  - Board definition (`boards/m5-papers3.toml`) maps all 8 data lines (`D0..D7`: GPIO 6, 14, 7, 12, 9, 11, 8, 10) and control signals accurately.
- **Upstream blocker**:
  - `espressif/esp-emulator` (`esp-emu` v1.5.0) is distributed as a closed-source binary; its core engine source is not public.
  - While `esp-emu` emulates ESP32-S3 LCD (i80 / RGB) registers and GDMA pixel-clock transfer timing internally, `proto/esp_cosim.proto` does **not** yet expose an LCD i80 / RGB parallel pixel output claim or stream message (unlike MIPI DSI on ESP32-P4, which has `DsiClaim` / `DsiEvent`).
  - As a result, `M5PaperS3` firmware runs and its control GPIOs, touch (`GT911`), IMU (`BMI270`), RTC (`BM8563`), battery ADC, buzzer, and LED all work over cosim, but live pixel bytes transferred by the ESP32-S3 LCD_CAM DMA engine cannot yet be received by `Ed047tc1::on_parallel_write`.

### Follow-Up Actions
- [ ] File / track an upstream feature request on `espressif/esp-emulator` to expose ESP32-S3 LCD_CAM (i80 8-bit/16-bit and RGB) pixel output via `esp_cosim.proto` (analogous to `DsiClaim` / `DsiEvent` and `DvpClaim`).
- [ ] Once upstream adds LCD_CAM cosim messages:
  - [ ] Sync `proto/esp_cosim.proto` from `espressif/esp-emulator`.
  - [ ] Add `LcdParallelClaimSpec` to `crates/microemu-core` and wire it in `crates/microemu-cosim/src/client.rs`.
  - [ ] Route incoming parallel DMA bursts in `crates/microemu-machine/src/machine.rs` directly into `Peripheral::on_parallel_write(...)` (feeding `Ed047tc1`).
  - [ ] Add a live `esp-emu` end-to-end pixel test for `m5-papers3`.
- [ ] *(Alternative)* Evaluate adding an open-source `CpuBackend` (e.g. `espressif/qemu` with custom LCD_CAM DMA bridge) if upstream `esp-emu` does not expose LCD_CAM cosim in time.
