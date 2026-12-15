use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Real ISO14443-A REQA/WUPA frame + Guard Time + ATQA response turnaround (~500 us).
const ISO14443A_TURNAROUND_NS: u64 = 500_000;

/// STMicroelectronics ST25R3916 NFC Reader/Emulator (I2C 0x50, used in M5PaperMono & M5Stack-Chan).
///
/// Reports IC Identity register `0x3F` = `0x28` (IC type `0x05` << 3 | rev 0),
/// models real ISO14443-A REQA/WUPA RF turnaround latency (~500 us) before asserting `INT`,
/// clears IRQ on read of `0x1A`, and supports virtual NFC tag presentation.
pub struct St25r3916 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int: Option<PinRef>,
    power: Option<PinRef>,
    powered: bool,
    reg_ptr: u8,
    reading_fifo: bool,
    regs: [u8; 64],
    tag_uid: Option<Vec<u8>>,
    tag_ndef: Option<String>,
    fifo: Vec<u8>,
    rx_ready_ns: u64,
    pending_rx: Vec<u8>,
}

impl St25r3916 {
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        int: Option<PinRef>,
        power: Option<PinRef>,
    ) -> Self {
        let mut regs = [0u8; 64];
        // IC Identity register 0x3F: bits [7:3] = 0b00101 (5 = ST25R3916), bits [2:0] = rev 0 -> 0x28
        regs[0x3F] = 0x28;
        regs[0x1A] = 0x00; // Main IRQ
        Self {
            id,
            address,
            sda,
            scl,
            int,
            power,
            powered: true,
            reg_ptr: 0x3F,
            reading_fifo: false,
            regs,
            tag_uid: None,
            tag_ndef: None,
            fifo: Vec::new(),
            rx_ready_ns: 0,
            pending_rx: Vec::new(),
        }
    }

    fn drive_int(&self, high: bool, at_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if let Some(PinRef::Mcu(p)) = self.int {
            actions.push(PeripheralAction::DriveGpio {
                pin: p,
                high,
                at_ns,
            });
        }
    }

    fn advance_rf(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        if self.rx_ready_ns > 0 && sim_time_ns >= self.rx_ready_ns {
            let at = self.rx_ready_ns;
            self.rx_ready_ns = 0;
            self.fifo = std::mem::take(&mut self.pending_rx);
            self.regs[0x1A] |= 0x20; // RXE (End of Receive)
            self.regs[0x1E] = self.fifo.len() as u8;
            self.drive_int(true, at, actions);
        }
    }
}

impl Peripheral for St25r3916 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "st25r3916".to_string(),
            category: "wireless".to_string(),
            description: format!("ST25R3916 NFC Controller (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        if let Some(PinRef::Mcu(p)) = self.int {
            gpio.drive_pins.push(p);
        }
        if let Some(PinRef::Expander { device, pin }) = &self.power {
            virtual_inputs.push((device.clone(), *pin));
        }
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            gpio,
            virtual_inputs,
            ..Default::default()
        }
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        self.advance_rf(sim_time_ns, actions);
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !self.powered {
            return None;
        }
        self.advance_rf(req.sim_time_ns, actions);

        if !req.write.is_empty() {
            let cmd = req.write[0];
            self.reading_fifo = false;
            // ST25R3916 mode bits [7:6]: 00=write reg, 01=read reg (addr in [5:0]), 10=FIFO, 11=direct cmd
            match cmd & 0xC0 {
                0x40 => {
                    // Read register address in low 6 bits (e.g. 0x7F -> reg 0x3F IC identity!)
                    self.reg_ptr = cmd & 0x3F;
                }
                0x00 => {
                    self.reg_ptr = cmd & 0x3F;
                    for (i, &b) in req.write[1..].iter().enumerate() {
                        let r = (self.reg_ptr as usize + i) & 0x3F;
                        if r != 0x3F {
                            self.regs[r] = b;
                        }
                    }
                }
                0x80 => {
                    // 0x80 = FIFO load, 0x9F = FIFO read
                    if cmd == 0x9F || req.write.len() == 1 {
                        self.reading_fifo = true;
                    } else {
                        self.fifo.extend_from_slice(&req.write[1..]);
                        self.regs[0x1E] = self.fifo.len() as u8;
                    }
                }
                0xC0 => {
                    // Direct commands (SET_DEFAULT 0xC1, CLEAR_FIFO 0xC2, TRANSMIT_REQA 0xC6, WUPA 0xC7)
                    match cmd {
                        0xC1 => {
                            self.regs[0x1A] = 0;
                            self.fifo.clear();
                            self.pending_rx.clear();
                            self.rx_ready_ns = 0;
                            self.regs[0x1E] = 0;
                            self.drive_int(false, req.sim_time_ns, actions);
                        }
                        0xC2 => {
                            self.fifo.clear();
                            self.regs[0x1E] = 0;
                        }
                        0xC6 | 0xC7 => {
                            // REQA / WUPA: schedule real ~500 us RF turnaround for ATQA (0x04, 0x00)
                            self.regs[0x1A] |= 0x10; // TXE
                            if self.tag_uid.is_some() {
                                self.pending_rx = vec![0x04, 0x00];
                                self.rx_ready_ns =
                                    req.sim_time_ns.saturating_add(ISO14443A_TURNAROUND_NS);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        if req.read_len == 0 {
            return Some(Vec::new());
        }

        if self.reading_fifo {
            let n = req.read_len.min(self.fifo.len());
            let mut out: Vec<u8> = self.fifo.drain(..n).collect();
            out.resize(req.read_len, 0x00);
            self.regs[0x1E] = self.fifo.len() as u8;
            return Some(out);
        }

        let mut out = Vec::with_capacity(req.read_len);
        let mut cleared_irq = false;
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x3F;
            out.push(self.regs[r]);
            if r == 0x1A && self.regs[0x1A] != 0 {
                self.regs[0x1A] = 0;
                cleared_irq = true;
            }
        }
        if cleared_irq {
            self.drive_int(false, req.sim_time_ns, actions);
        }
        Some(out)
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
            if !high {
                self.rx_ready_ns = 0;
                self.pending_rx.clear();
                self.regs[0x1A] = 0;
                self.drive_int(false, sim_time_ns, actions);
            }
        }
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        match cmd {
            HostCommand::NfcTagPresent { uid, ndef_text } => {
                self.tag_uid = Some(uid);
                self.tag_ndef = ndef_text;
                self.regs[0x1A] |= 0x40; // WU / field event
                self.drive_int(true, sim_time_ns, actions);
            }
            HostCommand::NfcTagRemove => {
                self.tag_uid = None;
                self.tag_ndef = None;
                self.rx_ready_ns = 0;
                self.pending_rx.clear();
                self.drive_int(false, sim_time_ns, actions);
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "st25r3916".to_string(),
            category: "wireless".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "powered": self.powered,
                "ic_identity": format!("0x{:02X}", self.regs[0x3F]),
                "rf_rx_pending": self.rx_ready_ns > 0,
                "tag_present": self.tag_uid.is_some(),
                "tag_uid": self.tag_uid.as_ref().map(|u| u.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")),
                "tag_ndef": self.tag_ndef,
            }),
        }
    }
}
