use microemu_core::{
    BusClaims, DvpClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// GalaxyCore GC0308 0.3MP Camera Sensor (SCCB I2C 0x21, Chip ID 0x9B at reg 0x00, DVP 8-bit).
/// Used in M5Stack-Chan / CoreS3.
pub struct Gc0308 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    data_pins: [u8; 8],
    pclk: u8,
    vsync: u8,
    href: u8,
    xclk: Option<u8>,
    rst: Option<PinRef>,
    width: u32,
    height: u32,
    reg_ptr: u8,
    regs: [u8; 256],
    rst_high: bool,
    capturing: bool,
    pattern: String,
    frames_sent: u64,
    last_frame_ns: u64,
}

impl Gc0308 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        data_pins: [u8; 8],
        pclk: u8,
        vsync: u8,
        href: u8,
        xclk: Option<u8>,
        rst: Option<PinRef>,
        width: u32,
        height: u32,
    ) -> Self {
        let mut regs = [0u8; 256];
        regs[0x00] = 0x9B; // GC0308 Chip ID (checked by M5GFX CoreS3/StackChan autodetect!)
        Self {
            id,
            address,
            sda,
            scl,
            data_pins,
            pclk,
            vsync,
            href,
            xclk,
            rst,
            width,
            height,
            reg_ptr: 0,
            regs,
            rst_high: true,
            capturing: false,
            pattern: "color-bars".to_string(),
            frames_sent: 0,
            last_frame_ns: 0,
        }
    }

    fn generate_rgb565_frame(&self) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let mut data = vec![0u8; w * h * 2];
        let bars: [u16; 8] = [
            0xFFFF, // White
            0xFFE0, // Yellow
            0x07FF, // Cyan
            0x07E0, // Green
            0xF81F, // Magenta
            0xF800, // Red
            0x001F, // Blue
            0x0000, // Black
        ];
        for y in 0..h {
            for x in 0..w {
                let px = if self.pattern == "checker" {
                    if ((x / 16) + (y / 16)) % 2 == 0 {
                        0xFFFF
                    } else {
                        0x0000
                    }
                } else {
                    bars[(x * 8 / w.max(1)).min(7)]
                };
                let idx = (y * w + x) * 2;
                let b = px.to_be_bytes();
                data[idx] = b[0];
                data[idx + 1] = b[1];
            }
        }
        data
    }
}

impl Peripheral for Gc0308 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "gc0308".to_string(),
            category: "camera".to_string(),
            description: format!(
                "GC0308 {}x{} DVP Camera (0x{:02X})",
                self.width, self.height, self.address
            ),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = microemu_core::GpioClaimSpec::default();
        let mut virtual_inputs = Vec::new();
        match &self.rst {
            Some(PinRef::Mcu(p)) => gpio.watch_pins.push(*p),
            Some(PinRef::Expander { device, pin }) => virtual_inputs.push((device.clone(), *pin)),
            None => {}
        }
        BusClaims {
            gpio,
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            dvp: vec![DvpClaimSpec {
                data_pins: self.data_pins,
                pclk: self.pclk,
                vsync: self.vsync,
                href: self.href,
                xclk: self.xclk,
            }],
            virtual_inputs,
            ..Default::default()
        }
    }

    fn tick(&mut self, sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        // Send synthetic frames at 15 FPS while DVP receiver is capturing
        if self.capturing
            && (self.last_frame_ns == 0
                || sim_time_ns.saturating_sub(self.last_frame_ns) >= 66_666_667)
        {
            self.last_frame_ns = sim_time_ns;
            self.frames_sent += 1;
            actions.push(PeripheralAction::CamFrame {
                pclk_pin: self.pclk,
                width: self.width,
                height: self.height,
                fourcc: *b"RGBP", // RGB565
                data: self.generate_rgb565_frame(),
                at_ns: sim_time_ns,
            });
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            for (i, &b) in req.write[1..].iter().enumerate() {
                let r = self.reg_ptr.wrapping_add(i as u8);
                if r != 0x00 {
                    self.regs[r as usize] = b;
                }
            }
        }
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            out.push(self.regs[self.reg_ptr.wrapping_add(i as u8) as usize]);
        }
        Some(out)
    }

    fn on_gpio(
        &mut self,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.rst == Some(PinRef::Mcu(pin)) {
            self.rst_high = high;
        }
    }

    fn on_virtual_pin(
        &mut self,
        device: &str,
        pin: u8,
        high: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if self.rst.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.rst_high = high;
        }
    }

    fn on_dvp_format(
        &mut self,
        _pclk_pin: u8,
        active: bool,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if active && !self.capturing {
            self.last_frame_ns = 0;
        }
        self.capturing = active;
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::CameraSetPattern { pattern } = cmd {
            self.pattern = pattern;
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "gc0308".to_string(),
            category: "camera".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "chip_id": "0x9B",
                "width": self.width,
                "height": self.height,
                "rst_high": self.rst_high,
                "capturing": self.capturing,
                "pattern": self.pattern,
                "frames_sent": self.frames_sent,
            }),
        }
    }
}
