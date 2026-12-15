use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

/// Bosch BMI270 6-Axis IMU (0x68/0x69, chip ID 0x24, used in M5PaperS3, M5PaperMono, M5Stack-Chan, M5StopWatch).
///
/// Implements the full Bosch BMI270 config-file upload handshake (`INIT_CTRL` 0x59 ->
/// `INIT_DATA` 0x5E -> `INTERNAL_STATUS` 0x21 = 0x01 `init_ok`), live 16-bit accel/gyro
/// data registers (`0x0C..0x17`), temperature (`0x22..0x23`), and dynamic host IMU overrides.
pub struct Bmi270 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int1: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 128],
    initialized: bool,
    config_bytes_loaded: usize,
    ax_g: f32,
    ay_g: f32,
    az_g: f32,
    gx_dps: f32,
    gy_dps: f32,
    gz_dps: f32,
    temp_c: f32,
}

impl Bmi270 {
    pub fn new(id: String, address: u8, sda: u8, scl: u8, int1: Option<PinRef>) -> Self {
        let mut regs = [0u8; 128];
        regs[0x00] = 0x24; // CHIP_ID
        regs[0x03] = 0xC0; // STATUS: drdy_acc | drdy_gyr
        regs[0x21] = 0x01; // INTERNAL_STATUS: message = init_ok
        regs[0x40] = 0xA8; // ACC_CONF
        regs[0x41] = 0x01; // ACC_RANGE = +/-4g (8192 LSB/g)
        regs[0x42] = 0xA9; // GYR_CONF
        regs[0x43] = 0x00; // GYR_RANGE = +/-2000dps (16.384 LSB/dps)
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            int1,
            reg_ptr: 0,
            regs,
            initialized: true,
            config_bytes_loaded: 0,
            ax_g: 0.0,
            ay_g: 0.0,
            az_g: 1.0, // resting flat, +1g Z
            gx_dps: 0.0,
            gy_dps: 0.0,
            gz_dps: 0.0,
            temp_c: 25.0,
        };
        s.sync_sensor_regs(0);
        s
    }

    fn acc_lsb_per_g(&self) -> f32 {
        match self.regs[0x41] & 0x03 {
            0 => 16384.0, // 2g
            1 => 8192.0,  // 4g
            2 => 4096.0,  // 8g
            _ => 2048.0,  // 16g
        }
    }

    fn gyr_lsb_per_dps(&self) -> f32 {
        match self.regs[0x43] & 0x07 {
            0 => 16.384,  // 2000 dps
            1 => 32.768,  // 1000 dps
            2 => 65.536,  // 500 dps
            3 => 131.072, // 250 dps
            _ => 262.144, // 125 dps
        }
    }

    fn sync_sensor_regs(&mut self, sim_time_ns: u64) {
        let ascale = self.acc_lsb_per_g();
        let gscale = self.gyr_lsb_per_dps();
        let vals = [
            (self.ax_g * ascale).clamp(-32768.0, 32767.0) as i16,
            (self.ay_g * ascale).clamp(-32768.0, 32767.0) as i16,
            (self.az_g * ascale).clamp(-32768.0, 32767.0) as i16,
            (self.gx_dps * gscale).clamp(-32768.0, 32767.0) as i16,
            (self.gy_dps * gscale).clamp(-32768.0, 32767.0) as i16,
            (self.gz_dps * gscale).clamp(-32768.0, 32767.0) as i16,
        ];
        for (i, v) in vals.iter().enumerate() {
            let b = v.to_le_bytes();
            self.regs[0x0C + i * 2] = b[0];
            self.regs[0x0C + i * 2 + 1] = b[1];
        }
        // Sensor time (39.0625 us/LSB) at 0x18..0x1A
        let ticks = (sim_time_ns / 39_062) as u32;
        self.regs[0x18] = (ticks & 0xFF) as u8;
        self.regs[0x19] = ((ticks >> 8) & 0xFF) as u8;
        self.regs[0x1A] = ((ticks >> 16) & 0xFF) as u8;
        // Temp: 0x0000 = 23C, 1/512 C per LSB
        let raw_t = ((self.temp_c - 23.0) * 512.0).clamp(-32768.0, 32767.0) as i16;
        let tb = raw_t.to_le_bytes();
        self.regs[0x22] = tb[0];
        self.regs[0x23] = tb[1];
        self.regs[0x03] = 0xC0;
    }
}

impl Peripheral for Bmi270 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "bmi270".to_string(),
            category: "sensor".to_string(),
            description: format!("BMI270 6-Axis IMU (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(PinRef::Mcu(p)) = self.int1 {
            gpio.drive_pins.push(p);
        }
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
            gpio,
            ..Default::default()
        }
    }

    fn on_i2c(
        &mut self,
        req: &I2cTransferRequest,
        _actions: &mut Vec<PeripheralAction>,
    ) -> Option<Vec<u8>> {
        if !req.write.is_empty() {
            self.reg_ptr = req.write[0];
            let payload = &req.write[1..];
            match self.reg_ptr {
                0x5E => {
                    // INIT_DATA burst config upload
                    self.config_bytes_loaded += payload.len();
                }
                0x59 if !payload.is_empty() => {
                    self.regs[0x59] = payload[0];
                    if payload[0] == 0x00 {
                        self.initialized = false;
                        self.regs[0x21] = 0x00;
                    } else if payload[0] == 0x01 {
                        self.initialized = true;
                        self.regs[0x21] = 0x01; // init_ok!
                    }
                }
                0x7E if !payload.is_empty() && payload[0] == 0xB6 => {
                    // Soft reset
                    self.config_bytes_loaded = 0;
                    self.initialized = false;
                    self.regs[0x21] = 0x00;
                }
                _ => {
                    for (i, &b) in payload.iter().enumerate() {
                        let r = (self.reg_ptr as usize + i) & 0x7F;
                        if r != 0x00 && r != 0x21 {
                            self.regs[r] = b;
                        }
                    }
                }
            }
        }
        self.sync_sensor_regs(req.sim_time_ns);
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = (self.reg_ptr as usize + i) & 0x7F;
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::SetImu {
            ax,
            ay,
            az,
            gx,
            gy,
            gz,
        } = cmd
        {
            self.ax_g = ax;
            self.ay_g = ay;
            self.az_g = az;
            self.gx_dps = gx;
            self.gy_dps = gy;
            self.gz_dps = gz;
            self.sync_sensor_regs(sim_time_ns);
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "bmi270".to_string(),
            category: "sensor".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "initialized": self.initialized,
                "config_bytes_loaded": self.config_bytes_loaded,
                "accel_g": [self.ax_g, self.ay_g, self.az_g],
                "gyro_dps": [self.gx_dps, self.gy_dps, self.gz_dps],
                "temp_c": self.temp_c,
            }),
        }
    }
}
