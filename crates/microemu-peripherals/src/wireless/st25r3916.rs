use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// STMicroelectronics ST25R3916 NFC Reader/Emulator (I2C 0x50, used in M5PaperMono & M5Stack-Chan).
///
/// Reports IC Identity register `0x3F` = `0x28` (IC type `0x05` << 3 | rev 0),
/// passes M5PaperMono & M5Unit-NFC probes, and supports virtual NFC tag presentation!
pub struct St25r3916 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int: Option<PinRef>,
    power: Option<PinRef>,
    powered: bool,
    reg_ptr: u8,
    regs: [u8; 64],
    tag_uid: Option<Vec<u8>>,
    tag_ndef: Option<String>,
    fifo: Vec<u8>,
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
            regs,
            tag_uid: None,
            tag_ndef: None,
            fifo: Vec::new(),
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

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            let cmd = req.write[0];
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
                    // FIFO write/read
                    if req.write.len() > 1 {
                        self.fifo.extend_from_slice(&req.write[1..]);
                    }
                }
                0xC0 => {
                    // Direct commands (SET_DEFAULT 0xC1, CLEAR_FIFO 0xC2, TRANSMIT_REQA 0xC6, etc.)
                    if cmd == 0xC1 {
                        self.regs[0x1A] = 0;
                        self.fifo.clear();
                    } else if cmd == 0xC6 || cmd == 0xC7 {
                        // REQA / WUPA -> if virtual tag present, populate ATQA (0x04, 0x00)
                        if self.tag_uid.is_some() {
                            self.fifo = vec![0x04, 0x00];
                            self.regs[0x1A] |= 0x20; // RXE
                            self.regs[0x1E] = self.fifo.len() as u8;
                        }
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x3F;
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.power.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.powered = high;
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
                self.tag_uid = Some(uid.clone());
                self.tag_ndef = ndef_text;
                self.regs[0x1A] |= 0x10; // field/tag event
                if let Some(PinRef::Mcu(p)) = self.int {
                    actions.push(PeripheralAction::DriveGpio {
                        pin: p,
                        high: true,
                        at_ns: sim_time_ns,
                    });
                }
            }
            HostCommand::NfcTagRemove => {
                self.tag_uid = None;
                self.tag_ndef = None;
                if let Some(PinRef::Mcu(p)) = self.int {
                    actions.push(PeripheralAction::DriveGpio {
                        pin: p,
                        high: false,
                        at_ns: sim_time_ns,
                    });
                }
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
                "tag_present": self.tag_uid.is_some(),
                "tag_uid": self.tag_uid.as_ref().map(|u| u.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")),
                "tag_ndef": self.tag_ndef,
            }),
        }
    }
}
