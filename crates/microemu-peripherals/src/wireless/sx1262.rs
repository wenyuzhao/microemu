use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, Peripheral, PeripheralAction, PeripheralInfo,
    PeripheralSnapshot, PinRef, SpiClaimSpec, SpiTransferRequest,
};
use serde_json::json;
use std::collections::HashMap;

/// Semtech SX1262 LoRa Sub-GHz SPI Transceiver (used in M5PaperMono).
///
/// Implements the SX126x SPI command set expected by RadioLib:
/// GetStatus (0xC0), SetStandby (0x80), SetPacketType (0x8A), GetPacketType (0x11),
/// SetRfFrequency (0x86), SetModulationParams (0x8B), SetPacketParams (0x8C),
/// SetBufferBaseAddress (0x8F), WriteRegister (0x0D), ReadRegister (0x1D),
/// WriteBuffer (0x0E), ReadBuffer (0x1E), SetDioIrqParams (0x08),
/// GetIrqStatus (0x12), ClearIrqStatus (0x02), SetTx (0x83), SetRx (0x82),
/// GetRxBufferStatus (0x13), GetPacketStatus (0x14), Calibrate (0x89).
/// Supports host RX packet injection (raises DIO1) and captures TX packets!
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
    tx_base: u8,
    rx_base: u8,
    payload_len: u8,
    buffer: [u8; 256],
    regs: HashMap<u16, u8>,
    irq_status: u16,
    dio1_mask: u16,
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
        // Version string "SX1262 V2D\0" at 0x0320 (checked by RadioLib begin!)
        for (i, &b) in b"SX1262 V2D\0\0\0\0\0\0".iter().enumerate() {
            regs.insert(0x0320 + i as u16, b);
        }
        // Default LoRa sync word 0x1424 at 0x0740..0x0741
        regs.insert(0x0740, 0x14);
        regs.insert(0x0741, 0x24);
        // OCP config default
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
            mode: 2, // STDBY_RC
            packet_type: 1, // LoRa
            rf_freq_hz: 868_000_000,
            tx_base: 0,
            rx_base: 0,
            payload_len: 0,
            buffer: [0u8; 256],
            regs,
            irq_status: 0,
            dio1_mask: 0,
            last_rx_len: 0,
            last_rx_start: 0,
            last_rssi: -65,
            last_snr: 9,
            tx_history: Vec::new(),
            rx_history: Vec::new(),
        }
    }

    fn status_byte(&self) -> u8 {
        ((self.mode & 0x07) << 4) | (0x02 << 1) // cmd_status = DataAvailable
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
        for pin in [&self.rst, &self.power, &self.ant_sw] {
            if let Some(p) = pin {
                match p {
                    PinRef::Mcu(g) => gpio.watch_pins.push(*g),
                    PinRef::Expander { device, pin } => virtual_inputs.push((device.clone(), *pin)),
                }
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
        if let Some(PinRef::Mcu(pin)) = self.busy {
            actions.push(PeripheralAction::DriveGpio {
                pin,
                high: false, // ready
                at_ns: sim_time_ns,
            });
        }
        self.update_dio1(sim_time_ns, actions);
    }

    fn on_spi(
        &mut self,
        req: &SpiTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        let tx = &req.tx;
        let rx_len = req.rx_len.max(tx.len());
        let mut rx = vec![self.status_byte(); rx_len];
        if tx.is_empty() {
            return Some(rx[..req.rx_len].to_vec());
        }
        let op = tx[0];
        match op {
            0xC0 => {
                // GetStatus
                if rx.len() > 1 {
                    rx[1] = self.status_byte();
                }
            }
            0x80 if tx.len() >= 2 => {
                // SetStandby
                self.mode = if tx[1] == 0 { 2 } else { 3 };
            }
            0x8A if tx.len() >= 2 => {
                // SetPacketType
                self.packet_type = tx[1];
            }
            0x11 => {
                // GetPacketType: [op, status, packetType]
                if rx.len() > 2 {
                    rx[2] = self.packet_type;
                }
            }
            0x86 if tx.len() >= 5 => {
                // SetRfFrequency: rfFreq = freq * 2^25 / 32e6
                let raw = u32::from_be_bytes([tx[1], tx[2], tx[3], tx[4]]) as u64;
                self.rf_freq_hz = (raw * 32_000_000) >> 25;
            }
            0x8C if tx.len() >= 4 => {
                // SetPacketParams (LoRa: byte3 = payloadLength)
                self.payload_len = tx[3];
            }
            0x8F if tx.len() >= 3 => {
                // SetBufferBaseAddress
                self.tx_base = tx[1];
                self.rx_base = tx[2];
            }
            0x0D if tx.len() >= 4 => {
                // WriteRegister: [0x0D, addr_h, addr_l, data...]
                let start = u16::from_be_bytes([tx[1], tx[2]]);
                for (i, &b) in tx[3..].iter().enumerate() {
                    self.regs.insert(start.wrapping_add(i as u16), b);
                }
            }
            0x1D if tx.len() >= 4 => {
                // ReadRegister: [0x1D, addr_h, addr_l, nop, out...]
                let start = u16::from_be_bytes([tx[1], tx[2]]);
                for i in 4..rx.len() {
                    let addr = start.wrapping_add((i - 4) as u16);
                    rx[i] = self.regs.get(&addr).copied().unwrap_or(0x00);
                }
            }
            0x0E if tx.len() >= 3 => {
                // WriteBuffer: [0x0E, offset, data...]
                let off = tx[1];
                for (i, &b) in tx[2..].iter().enumerate() {
                    self.buffer[off.wrapping_add(i as u8) as usize] = b;
                }
            }
            0x1E if tx.len() >= 3 => {
                // ReadBuffer: [0x1E, offset, nop, out...]
                let off = tx[1];
                for i in 3..rx.len() {
                    rx[i] = self.buffer[off.wrapping_add((i - 3) as u8) as usize];
                }
            }
            0x08 if tx.len() >= 9 => {
                // SetDioIrqParams: [0x08, irqMask(2), dio1Mask(2), dio2Mask(2), dio3Mask(2)]
                self.dio1_mask = u16::from_be_bytes([tx[3], tx[4]]);
                self.update_dio1(req.sim_time_ns, actions);
            }
            0x12 => {
                // GetIrqStatus: [0x12, status, irq_h, irq_l]
                if rx.len() > 3 {
                    let b = self.irq_status.to_be_bytes();
                    rx[2] = b[0];
                    rx[3] = b[1];
                }
            }
            0x02 if tx.len() >= 3 => {
                // ClearIrqStatus
                let mask = u16::from_be_bytes([tx[1], tx[2]]);
                self.irq_status &= !mask;
                self.update_dio1(req.sim_time_ns, actions);
            }
            0x83 => {
                // SetTx -> record transmitted payload & immediately complete TX_DONE (bit 0)
                let len = self.payload_len as usize;
                let mut payload = Vec::with_capacity(len);
                for i in 0..len {
                    payload.push(self.buffer[self.tx_base.wrapping_add(i as u8) as usize]);
                }
                let text = String::from_utf8_lossy(&payload).into_owned();
                if self.tx_history.len() >= 32 {
                    self.tx_history.remove(0);
                }
                self.tx_history.push(text.clone());
                actions.push(PeripheralAction::Log {
                    source: self.id.clone(),
                    message: format!("LoRa TX ({} bytes @ {} MHz): {}", len, self.rf_freq_hz / 1_000_000, text),
                });
                self.mode = 2; // return to STDBY_RC
                self.irq_status |= 0x0001; // TX_DONE
                self.update_dio1(req.sim_time_ns + 1_000_000, actions);
            }
            0x82 => {
                // SetRx
                self.mode = 5;
            }
            0x13 => {
                // GetRxBufferStatus: [0x13, status, payloadLen, rxStartBufPtr]
                if rx.len() > 3 {
                    rx[2] = self.last_rx_len;
                    rx[3] = self.last_rx_start;
                }
            }
            0x14 => {
                // GetPacketStatus: [0x14, status, rssiPkt, snrPkt, signalRssiPkt]
                if rx.len() > 4 {
                    rx[2] = ((-self.last_rssi) * 2).clamp(0, 255) as u8;
                    rx[3] = (self.last_snr.saturating_mul(4)) as u8;
                    rx[4] = rx[2];
                }
            }
            0x17 => {
                // GetDeviceErrors: [0x17, status, err_h, err_l] = 0
                if rx.len() > 3 {
                    rx[2] = 0;
                    rx[3] = 0;
                }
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
                "irq_status": format!("0x{:04X}", self.irq_status),
                "tx_history": self.tx_history,
                "rx_history": self.rx_history,
            }),
        }
    }
}
