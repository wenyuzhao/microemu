use microemu_core::{
    BusClaims, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral, PeripheralAction,
    PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

const MEAS_HIGH_NS: u64 = 8_300_000; // 8.3 ms (0xFD)
const MEAS_MED_NS: u64 = 4_500_000;  // 4.5 ms (0xF6)
const MEAS_LOW_NS: u64 = 1_600_000;  // 1.6 ms (0xE0)
const SOFT_RESET_NS: u64 = 1_000_000; // 1.0 ms (0x94)

/// Sensirion SHT40 Temperature & Humidity Sensor (0x44, CRC-8 poly 0x31, M5PaperColor).
///
/// Enforces real datasheet conversion durations (8.3 ms high / 4.5 ms med / 1.6 ms low):
/// I2C reads attempted before `ready_at_ns` return NACK (`None`), matching real silicon.
pub struct Sht40 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    temp_c: f32,
    humidity_pct: f32,
    last_cmd: u8,
    ready_at_ns: u64,
}

impl Sht40 {
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        temp_c: f32,
        humidity_pct: f32,
    ) -> Self {
        Self {
            id,
            address,
            sda,
            scl,
            temp_c,
            humidity_pct,
            last_cmd: 0xFD,
            ready_at_ns: 0,
        }
    }

    pub fn crc8(data: &[u8]) -> u8 {
        let mut crc = 0xFFu8;
        for &b in data {
            crc ^= b;
            for _ in 0..8 {
                if (crc & 0x80) != 0 {
                    crc = (crc << 1) ^ 0x31;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn encode_measurement(&self) -> [u8; 6] {
        let raw_t = (((self.temp_c + 45.0) / 175.0) * 65535.0).clamp(0.0, 65535.0) as u16;
        let raw_h = (((self.humidity_pct + 6.0) / 125.0) * 65535.0).clamp(0.0, 65535.0) as u16;
        let tb = raw_t.to_be_bytes();
        let hb = raw_h.to_be_bytes();
        [tb[0], tb[1], Self::crc8(&tb), hb[0], hb[1], Self::crc8(&hb)]
    }
}

impl Peripheral for Sht40 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "sht40".to_string(),
            category: "sensor".to_string(),
            description: format!("SHT40 Temp/Humidity Sensor (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        BusClaims {
            i2c: vec![I2cClaimSpec {
                address: self.address,
                sda: self.sda,
                scl: self.scl,
            }],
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
            self.last_cmd = cmd;
            let delay = match cmd {
                0xFD => MEAS_HIGH_NS,
                0xF6 => MEAS_MED_NS,
                0xE0 => MEAS_LOW_NS,
                0x94 => SOFT_RESET_NS,
                0x39 | 0x32 | 0x2F | 0x24 | 0x1E | 0x15 => 100_000_000, // heater + measure
                _ => 0,
            };
            self.ready_at_ns = req.sim_time_ns.saturating_add(delay);
        }
        if req.read_len == 0 {
            return Some(Vec::new());
        }
        // Real SHT40 NACKs read requests while a measurement or soft reset is still in progress
        if req.sim_time_ns < self.ready_at_ns {
            return None;
        }
        let resp = if self.last_cmd == 0x89 {
            let s1 = [0x12, 0x34];
            let s2 = [0x56, 0x78];
            [s1[0], s1[1], Self::crc8(&s1), s2[0], s2[1], Self::crc8(&s2)]
        } else {
            self.encode_measurement()
        };
        let mut out = vec![0u8; req.read_len];
        let n = out.len().min(resp.len());
        out[..n].copy_from_slice(&resp[..n]);
        Some(out)
    }

    fn on_host_command(
        &mut self,
        cmd: HostCommand,
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::SetEnvironment {
            temp_c,
            humidity_pct,
        } = cmd
        {
            self.temp_c = temp_c.clamp(-40.0, 125.0);
            self.humidity_pct = humidity_pct.clamp(0.0, 100.0);
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "sht40".to_string(),
            category: "sensor".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "temp_c": self.temp_c,
                "humidity_pct": self.humidity_pct,
            }),
        }
    }
}
