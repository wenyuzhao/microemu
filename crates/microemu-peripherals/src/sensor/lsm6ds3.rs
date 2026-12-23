use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;

const REG_WHO_AM_I: usize = 0x0F;
const REG_CTRL1_XL: usize = 0x10;
const REG_CTRL2_G: usize = 0x11;
const REG_CTRL3_C: usize = 0x12;
const REG_STATUS: usize = 0x1E;
const REG_OUT_TEMP_L: usize = 0x20;
const REG_OUTX_L_G: usize = 0x22;
const REG_OUTX_L_XL: usize = 0x28;
const REG_OUTZ_H_XL: usize = 0x2D;

const CTRL3_SW_RESET: u8 = 0x01;
const CTRL3_IF_INC: u8 = 0x04;

/// STMicroelectronics LSM6DS3 / LSM6DS3TR-C / LSM6DSL 6-Axis IMU (0x6A/0x6B).
///
/// Supports configurable `WHO_AM_I` (`0x6A` for LSM6DS3TR-C / LSM6DSL, `0x69` for classic LSM6DS3),
/// accelerometer/gyroscope full-scale range selection (`CTRL1_XL`, `CTRL2_G`), `SW_RESET` and
/// `IF_INC` auto-increment (`CTRL3_C`), data-ready flags (`STATUS_REG`), and 16-bit LE output
/// registers for temperature, gyroscope, and accelerometer.
pub struct Lsm6ds3 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    who_am_i: u8,
    int1: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 128],
    ax_g: f32,
    ay_g: f32,
    az_g: f32,
    gx_dps: f32,
    gy_dps: f32,
    gz_dps: f32,
    temp_c: f32,
}

impl Lsm6ds3 {
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        who_am_i: u8,
        int1: Option<PinRef>,
    ) -> Self {
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            who_am_i,
            int1,
            reg_ptr: 0,
            regs: [0u8; 128],
            ax_g: 0.0,
            ay_g: 0.0,
            az_g: 1.0,
            gx_dps: 0.0,
            gy_dps: 0.0,
            gz_dps: 0.0,
            temp_c: 25.0,
        };
        s.reset_regs();
        s
    }

    fn reset_regs(&mut self) {
        self.regs.fill(0);
        self.regs[REG_WHO_AM_I] = self.who_am_i;
        self.regs[REG_CTRL3_C] = CTRL3_IF_INC;
        self.sync_sensor_regs();
    }

    fn acc_lsb_per_g(&self) -> f32 {
        match (self.regs[REG_CTRL1_XL] >> 2) & 0x03 {
            0b00 => 1.0 / 0.000_061, // ±2g
            0b10 => 1.0 / 0.000_122, // ±4g
            0b11 => 1.0 / 0.000_244, // ±8g
            _ => 1.0 / 0.000_488,    // ±16g
        }
    }

    fn gyro_lsb_per_dps(&self) -> f32 {
        let ctrl2 = self.regs[REG_CTRL2_G];
        if (ctrl2 & 0x02) != 0 {
            return 1.0 / 0.004_375; // ±125 dps (FS_125)
        }
        match (ctrl2 >> 2) & 0x03 {
            0b00 => 1.0 / 0.008_75, // ±250 dps
            0b01 => 1.0 / 0.017_50, // ±500 dps
            0b10 => 1.0 / 0.035,    // ±1000 dps
            _ => 1.0 / 0.070,       // ±2000 dps
        }
    }

    fn sync_sensor_regs(&mut self) {
        self.regs[REG_WHO_AM_I] = self.who_am_i;

        let xl_on = (self.regs[REG_CTRL1_XL] >> 4) != 0;
        let g_on = (self.regs[REG_CTRL2_G] >> 4) != 0;
        let mut status = 0u8;
        if xl_on {
            status |= 0x01; // XLDA
        }
        if g_on {
            status |= 0x02; // GDA
        }
        if xl_on || g_on {
            status |= 0x04; // TDA
        }
        self.regs[REG_STATUS] = status;

        let raw_t = ((self.temp_c - 25.0) * 256.0).clamp(-32768.0, 32767.0) as i16;
        let tb = raw_t.to_le_bytes();
        self.regs[REG_OUT_TEMP_L] = tb[0];
        self.regs[REG_OUT_TEMP_L + 1] = tb[1];

        let gscale = self.gyro_lsb_per_dps();
        let gvals = [
            (self.gx_dps * gscale).clamp(-32768.0, 32767.0) as i16,
            (self.gy_dps * gscale).clamp(-32768.0, 32767.0) as i16,
            (self.gz_dps * gscale).clamp(-32768.0, 32767.0) as i16,
        ];
        for (i, v) in gvals.iter().enumerate() {
            let b = v.to_le_bytes();
            self.regs[REG_OUTX_L_G + i * 2] = b[0];
            self.regs[REG_OUTX_L_G + i * 2 + 1] = b[1];
        }

        let ascale = self.acc_lsb_per_g();
        let avals = [
            (self.ax_g * ascale).clamp(-32768.0, 32767.0) as i16,
            (self.ay_g * ascale).clamp(-32768.0, 32767.0) as i16,
            (self.az_g * ascale).clamp(-32768.0, 32767.0) as i16,
        ];
        for (i, v) in avals.iter().enumerate() {
            let b = v.to_le_bytes();
            self.regs[REG_OUTX_L_XL + i * 2] = b[0];
            self.regs[REG_OUTX_L_XL + i * 2 + 1] = b[1];
        }
    }
}

impl Peripheral for Lsm6ds3 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "lsm6ds3".to_string(),
            category: "sensor".to_string(),
            description: format!("LSM6DS3 6-Axis IMU (0x{:02X})", self.address),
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
            for (i, &b) in payload.iter().enumerate() {
                let if_inc = (self.regs[REG_CTRL3_C] & CTRL3_IF_INC) != 0;
                let r = if if_inc {
                    (self.reg_ptr as usize + i) & 0x7F
                } else {
                    (self.reg_ptr as usize) & 0x7F
                };
                if r == REG_WHO_AM_I
                    || r == REG_STATUS
                    || (REG_OUT_TEMP_L..=REG_OUTZ_H_XL).contains(&r)
                {
                    continue;
                }
                if r == REG_CTRL3_C && (b & CTRL3_SW_RESET) != 0 {
                    self.reset_regs();
                    let kept = b & !CTRL3_SW_RESET;
                    if kept != 0 {
                        self.regs[REG_CTRL3_C] = kept;
                    }
                    continue;
                }
                self.regs[r] = b;
            }
        }
        self.sync_sensor_regs();
        let if_inc = (self.regs[REG_CTRL3_C] & CTRL3_IF_INC) != 0;
        let mut out = Vec::with_capacity(req.read_len);
        for i in 0..req.read_len {
            let r = if if_inc {
                (self.reg_ptr as usize + i) & 0x7F
            } else {
                (self.reg_ptr as usize) & 0x7F
            };
            out.push(self.regs[r]);
        }
        Some(out)
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        _sim_time_ns: u64,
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
            self.sync_sensor_regs();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "lsm6ds3".to_string(),
            category: "sensor".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "who_am_i": format!("0x{:02X}", self.who_am_i),
                "accel_g": [self.ax_g, self.ay_g, self.az_g],
                "gyro_dps": [self.gx_dps, self.gy_dps, self.gz_dps],
                "temp_c": self.temp_c,
            }),
        }
    }
}
