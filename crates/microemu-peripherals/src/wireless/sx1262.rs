use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, Peripheral, PeripheralAction, PeripheralInfo,
    PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;
use std::collections::HashMap;

const CMD_BUSY_NS: u64 = 100_000; // 100 us typical SX1262 SPI command processing BUSY
const CALIBRATE_BUSY_NS: u64 = 3_500_000; // 3.5 ms full RC/PLL/ADC calibration

/// Semtech SX1262 LoRa Sub-GHz SPI Transceiver (M5PaperMono).
///
/// Computes real Semtech SX1261/2 Datasheet §6.1.4 LoRa Time-on-Air (ToA) from
/// `SetModulationParams` (`0x8B`: SF, BW, CR, LDRO) & `SetPacketParams` (`0x8C`:
/// preamble, header type, payload length, CRC), schedules `TX_DONE` + `DIO1` at
/// `sim_time_ns + toa_ns`, and drives real `BUSY` pin timing on SPI commands.
pub struct Sx1262 {
    id: String,
    cs: u8,
    clk: u8,
    mosi: Option<u8>,
    miso: Option<u8>,
    busy: Option<PinRef>,
    dio1: Option<PinRef>,
    rst: Option<PinRef>,
    power: Option<PinRef>,
    ant_sw: Option<PinRef>,
    powered: bool,
    mode: u8, // 2=STDBY_RC, 3=STDBY_XOSC, 5=RX, 6=TX
    packet_type: u8,
    rf_freq_hz: u64,
    // LoRa modulation params
    sf: u8,
    bw_hz: f64,
    cr: u8, // 1=4/5 .. 4=4/8
    ldro: bool,
    // LoRa packet params
    preamble_len: u16,
    implicit_header: bool,
    payload_len: u8,
    crc_on: bool,
    tx_base: u8,
    rx_base: u8,
    buffer: [u8; 256],
    regs: HashMap<u16, u8>,
    irq_status: u16,
    dio1_mask: u16,
    tx_done_at_ns: Option<u64>,
    last_toa_ms: f64,
    last_rx_len: u8,
    last_rx_start: u8,
    last_rssi: i16,
    last_snr: i8,
    tx_history: Vec<String>,
    rx_history: Vec<String>,
}

impl Sx1262 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        cs: u8,
        clk: u8,
        mosi: Option<u8>,
        miso: Option<u8>,
        busy: Option<PinRef>,
        dio1: Option<PinRef>,
        rst: Option<PinRef>,
        power: Option<PinRef>,
        ant_sw: Option<PinRef>,
    ) -> Self {
        let mut regs = HashMap::new();
        for (i, &b) in b"SX1262 V2D\0\0\0\0\0\0".iter().enumerate() {
            regs.insert(0x0320 + i as u16, b);
        }
        regs.insert(0x0740, 0x14);
        regs.insert(0x0741, 0x24);
        regs.insert(0x08E7, 0x38);
        Self {
            id,
            cs,
            clk,
            mosi,
            miso,
            busy,
            dio1,
            rst,
            power,
            ant_sw,
            powered: true,
            mode: 2,
            packet_type: 1,
            rf_freq_hz: 868_000_000,
            sf: 7,
            bw_hz: 125_000.0,
            cr: 1,
            ldro: false,
            preamble_len: 8,
            implicit_header: false,
            payload_len: 16,
            crc_on: true,
            tx_base: 0,
            rx_base: 0,
            buffer: [0u8; 256],
            regs,
            irq_status: 0,
            dio1_mask: 0,
            tx_done_at_ns: None,
            last_toa_ms: 0.0,
            last_rx_len: 0,
            last_rx_start: 0,
            last_rssi: -65,
            last_snr: 9,
            tx_history: Vec::new(),
            rx_history: Vec::new(),
        }
    }

    fn decode_bw_hz(code: u8) -> f64 {
        match code {
            0x00 => 7_810.0,
            0x08 => 10_420.0,
            0x01 => 15_630.0,
            0x09 => 20_830.0,
            0x02 => 31_250.0,
            0x0A => 41_670.0,
            0x03 => 62_500.0,
            0x04 => 125_000.0,
            0x05 => 250_000.0,
            0x06 => 500_000.0,
            _ => 125_000.0,
        }
    }

    /// Semtech SX1261/2 Datasheet §6.1.4 LoRa Time-on-Air calculation (in nanoseconds).
    pub fn compute_lora_toa_ns(&self) -> u64 {
        let sf = self.sf.clamp(5, 12) as u32;
        let bw = self.bw_hz.max(7_810.0);
        let t_sym_s = (1u32 << sf) as f64 / bw;
        let n_preamble = (self.preamble_len as f64) + 4.25;
        let de = if self.ldro || t_sym_s >= 0.016 { 2.0 } else { 0.0 };
        let ih = if self.implicit_header { 1.0 } else { 0.0 };
        let crc = if self.crc_on { 1.0 } else { 0.0 };
        let cr = self.cr.clamp(1, 4) as f64;
        let pl = self.payload_len as f64;

        let num = (8.0 * pl - 4.0 * (sf as f64) + 28.0 + 16.0 * crc - 20.0 * ih).max(0.0);
        let den = (4.0 * ((sf as f64) - de)).max(1.0);
        let n_payload = 8.0 + (num / den).ceil() * (cr + 4.0);
        let total_s = (n_preamble + n_payload) * t_sym_s;
        (total_s * 1_000_000_000.0).round() as u64
    }

    fn status_byte(&self) -> u8 {
        ((self.mode & 0x07) << 4) | (0x02 << 1)
    }

    fn pulse_busy(&self, start_ns: u64, duration_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(pin)) = self.busy {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: true,
                at_ns: start_ns,
            });
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: false,
                at_ns: start_ns.saturating_add(duration_ns),
            });
        }
    }

    fn update_dio1(&self, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(pin)) = self.dio1 {
            let active = (self.irq_status & self.dio1_mask) != 0;
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: active,
                at_ns,
            });
        }
    }

    fn check_tx_completion(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(done_ns) = self.tx_done_at_ns
            && sim_time_ns >= done_ns {
                self.tx_done_at_ns = None;
                self.mode = 2; // STDBY_RC
                self.irq_status |= 0x0001; // TX_DONE
                self.update_dio1(sim_time_ns, actions);
            }
    }
}

impl Peripheral for Sx1262 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "sx1262".to_string(),
            category: "wireless".to_string(),
            description: "SX1262 LoRa Transceiver (868/915 MHz)".to_string(),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        for pin in [&self.busy, &self.dio1] {
            if let Some(PinRef::Mcu(g)) = pin {
                gpio.drive_pins.push(*g);
            }
        }
        for p in [&self.rst, &self.power, &self.ant_sw].into_iter().flatten() {
            match p {
                PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
            }
        }
        BusClaims {
            spi: vec![SpiClaimSpec {
                cs: self.cs,
                clk: Some(self.clk),
                mosi: self.mosi,
                miso: self.miso,
                wp: None,
                hd: None,
                cs_active_high: false,
            }],
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn reset(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.mode = 2;
        self.irq_status = 0;
        self.tx_done_at_ns = None;
        if let Some(PinRef::Mcu(pin)) = self.busy {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: false,
                at_ns: sim_time_ns,
            });
        }
        self.update_dio1(sim_time_ns, actions);
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.check_tx_completion(sim_time_ns, actions);
    }

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        self.check_tx_completion(req.sim_time_ns, actions);
        let tx = &req.tx;
        let rx_len = req.rx_len.max(tx.len());
        let mut rx = vec![self.status_byte(); rx_len];
        if tx.is_empty() {
            return Some(rx[..req.rx_len].to_vec());
        }
        let op = tx[0];
        match op {
            0xC0 => {
                if rx.len() > 1 {
                    rx[1] = self.status_byte();
                }
            }
            0x80 if tx.len() >= 2 => {
                self.mode = if tx[1] == 0 { 2 } else { 3 };
                self.tx_done_at_ns = None;
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
            }
            0x89 => {
                // Calibrate: real 3.5 ms BUSY
                self.pulse_busy(req.sim_time_ns, CALIBRATE_BUSY_NS, actions);
            }
            0x8A if tx.len() >= 2 => {
                self.packet_type = tx[1];
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
            }
            0x11 => {
                if rx.len() > 2 {
                    rx[2] = self.packet_type;
                }
            }
            0x86 if tx.len() >= 5 => {
                let raw = u32::from_be_bytes([tx[1], tx[2], tx[3], tx[4]]) as u64;
                self.rf_freq_hz = (raw * 32_000_000) >> 25;
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
            }
            0x8B if tx.len() >= 5 => {
                // SetModulationParams (LoRa: sf, bw, cr, ldro)
                self.sf = tx[1].clamp(5, 12);
                self.bw_hz = Self::decode_bw_hz(tx[2]);
                self.cr = tx[3].clamp(1, 4);
                self.ldro = tx[4] != 0;
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
            }
            0x8C if tx.len() >= 6 => {
                // SetPacketParams (LoRa: preamble_h, preamble_l, headerType, payloadLen, crcType, invertIQ)
                self.preamble_len = u16::from_be_bytes([tx[1], tx[2]]);
                self.implicit_header = tx[3] != 0;
                self.payload_len = tx[4];
                self.crc_on = tx[5] != 0;
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
            }
            0x8F if tx.len() >= 3 => {
                self.tx_base = tx[1];
                self.rx_base = tx[2];
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
            }
            0x0D if tx.len() >= 4 => {
                let start = u16::from_be_bytes([tx[1], tx[2]]);
                for (i, &b) in tx[3..].iter().enumerate() {
                    self.regs.insert(start.wrapping_add(i as u16), b);
                }
            }
            0x1D if tx.len() >= 4 => {
                let start = u16::from_be_bytes([tx[1], tx[2]]);
                for (offset, slot) in rx.iter_mut().skip(4).enumerate() {
                    let addr = start.wrapping_add(offset as u16);
                    *slot = self.regs.get(&addr).copied().unwrap_or(0x00);
                }
            }
            0x0E if tx.len() >= 3 => {
                let off = tx[1];
                for (i, &b) in tx[2..].iter().enumerate() {
                    self.buffer[off.wrapping_add(i as u8) as usize] = b;
                }
            }
            0x1E if tx.len() >= 3 => {
                let off = tx[1];
                for (offset, slot) in rx.iter_mut().skip(3).enumerate() {
                    *slot = self.buffer[off.wrapping_add(offset as u8) as usize];
                }
            }
            0x08 if tx.len() >= 9 => {
                self.dio1_mask = u16::from_be_bytes([tx[3], tx[4]]);
                self.update_dio1(req.sim_time_ns, actions);
            }
            0x12 => {
                if rx.len() > 3 {
                    let b = self.irq_status.to_be_bytes();
                    rx[2] = b[0];
                    rx[3] = b[1];
                }
            }
            0x02 if tx.len() >= 3 => {
                let mask = u16::from_be_bytes([tx[1], tx[2]]);
                self.irq_status &= !mask;
                self.update_dio1(req.sim_time_ns, actions);
            }
            0x83 => {
                // SetTx -> schedule real Time-on-Air completion!
                let len = self.payload_len as usize;
                let mut payload = Vec::with_capacity(len);
                for i in 0..len {
                    payload.push(self.buffer[self.tx_base.wrapping_add(i as u8) as usize]);
                }
                let toa_ns = self.compute_lora_toa_ns();
                self.last_toa_ms = toa_ns as f64 / 1_000_000.0;
                let text = String::from_utf8_lossy(&payload).into_owned();
                if self.tx_history.len() >= 32 {
                    self.tx_history.remove(0);
                }
                self.tx_history.push(text.clone());
                actions.push(PeripheralAction::Log {
                    source: self.id.clone(),
                    message: format!(
                        "LoRa TX ({len}B, SF{}, {:.1}kHz, ToA {:.1}ms @ {:.1}MHz): {text}",
                        self.sf,
                        self.bw_hz / 1000.0,
                        self.last_toa_ms,
                        self.rf_freq_hz as f64 / 1_000_000.0,
                    ),
                });
                self.mode = 6; // TX active
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
                let done_at = req.sim_time_ns.saturating_add(toa_ns);
                self.tx_done_at_ns = Some(done_at);
                // Schedule DIO1 edge at exact ToA completion if TX_DONE is routed to DIO1
                if (self.dio1_mask & 0x0001) != 0
                    && let Some(PinRef::Mcu(pin)) = self.dio1 {
                        actions.push(PeripheralAction::DriveGpio {
                            pin,
                            high: true,
                            at_ns: done_at,
                        });
                    }
            }
            0x82 => {
                self.mode = 5;
                self.pulse_busy(req.sim_time_ns, CMD_BUSY_NS, actions);
            }
            0x13 => {
                if rx.len() > 3 {
                    rx[2] = self.last_rx_len;
                    rx[3] = self.last_rx_start;
                }
            }
            0x14 => {
                if rx.len() > 4 {
                    rx[2] = ((-self.last_rssi) * 2).clamp(0, 255) as u8;
                    rx[3] = (self.last_snr.saturating_mul(4)) as u8;
                    rx[4] = rx[2];
                }
            }
            0x17
                if rx.len() > 3 => {
                    rx[2] = 0;
                    rx[3] = 0;
                }
            _ => {}
        }
        rx.truncate(req.rx_len);
        Some(rx)
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if self.power.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.powered = high;
        }
        if self.rst.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) && !high {
            self.reset(sim_time_ns, actions);
        }
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::LoraInjectRx { payload, rssi, snr } = cmd {
            let len = payload.len().min(255);
            self.last_rx_start = self.rx_base;
            self.last_rx_len = len as u8;
            self.last_rssi = rssi;
            self.last_snr = snr;
            for (i, &b) in payload[..len].iter().enumerate() {
                self.buffer[self.rx_base.wrapping_add(i as u8) as usize] = b;
            }
            let text = String::from_utf8_lossy(&payload[..len]).into_owned();
            if self.rx_history.len() >= 32 {
                self.rx_history.remove(0);
            }
            self.rx_history.push(text);
            self.irq_status |= 0x0002; // RX_DONE
            self.update_dio1(sim_time_ns, actions);
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "sx1262".to_string(),
            category: "wireless".to_string(),
            state: json!({
                "powered": self.powered,
                "mode": self.mode,
                "rf_freq_mhz": self.rf_freq_hz as f64 / 1_000_000.0,
                "sf": self.sf,
                "bw_khz": self.bw_hz / 1000.0,
                "last_toa_ms": self.last_toa_ms,
                "tx_in_flight": self.tx_done_at_ns.is_some(),
                "irq_status": format!("0x{:04X}", self.irq_status),
                "tx_history": self.tx_history,
                "rx_history": self.rx_history,
            }),
        }
    }
}
