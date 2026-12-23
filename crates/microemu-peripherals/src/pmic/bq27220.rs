use microemu_core::{
    BusClaims, GpioClaimSpec, HostCommand, I2cClaimSpec, I2cTransferRequest, Peripheral,
    PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
};
use serde_json::json;
use std::collections::BTreeMap;

const REG_CONTROL: usize = 0x00;
const REG_TEMPERATURE: usize = 0x06;
const REG_VOLTAGE: usize = 0x08;
const REG_BATTERY_STATUS: usize = 0x0A;
const REG_CURRENT: usize = 0x0C;
const REG_REMAINING_CAP: usize = 0x10;
const REG_FULL_CHARGE_CAP: usize = 0x12;
const REG_AVG_CURRENT: usize = 0x14;
const REG_TIME_TO_EMPTY: usize = 0x16;
const REG_TIME_TO_FULL: usize = 0x18;
const REG_STANDBY_CURRENT: usize = 0x1A;
const REG_MAX_LOAD_CURRENT: usize = 0x1E;
const REG_AVG_POWER: usize = 0x24;
const REG_INTERNAL_TEMP: usize = 0x28;
const REG_CYCLE_COUNT: usize = 0x2A;
const REG_SOC: usize = 0x2C;
const REG_SOH: usize = 0x2E;
const REG_CHARGE_VOLTAGE: usize = 0x30;
const REG_CHARGE_CURRENT: usize = 0x32;
const REG_OPERATION_STATUS: usize = 0x3A;
const REG_DESIGN_CAP: usize = 0x3C;
const REG_ALT_MAC: usize = 0x3E;
const REG_MAC_DATA: usize = 0x40;
const REG_MAC_DATA_END: usize = 0x5F;
const REG_MAC_DATA_SUM: usize = 0x60;
const REG_MAC_DATA_LEN: usize = 0x61;

const SUBCMD_DEVICE_NUMBER: u16 = 0x0001;
const SUBCMD_FW_VERSION: u16 = 0x0002;
const SUBCMD_HW_VERSION: u16 = 0x0003;
const SUBCMD_SEALED: u16 = 0x0030;
const SUBCMD_RESET: u16 = 0x0041;
const SUBCMD_ENTER_CFG_UPDATE: u16 = 0x0090;
const SUBCMD_EXIT_CFG_UPDATE_REINIT: u16 = 0x0091;
const SUBCMD_EXIT_CFG_UPDATE: u16 = 0x0092;
const SUBCMD_UNSEAL_KEY1: u16 = 0x0414;
const SUBCMD_UNSEAL_KEY2: u16 = 0x3672;
const SUBCMD_FULL_ACCESS_KEY: u16 = 0xFFFF;

const DM_FULL_CHARGE_CAP: u16 = 0x929D;
const DM_DESIGN_CAP: u16 = 0x929F;

const SEC_FULL: u8 = 0b01;
const SEC_UNSEALED: u8 = 0b10;
const SEC_SEALED: u8 = 0b11;

const DEFAULT_TEMP_DK: u16 = 2982; // 25.05 °C in 0.1 K

/// Texas Instruments BQ27220 I2C System-Side Battery Fuel Gauge (0x55).
///
/// Implements little-endian standard commands (`0x00..=0x3C`), control subcommands
/// (device/FW/HW ID, unseal/full-access/seal, CFGUPDATE, reset), OperationStatus (`0x3A`),
/// and Data Memory / MAC access (`0x3E`, `0x40..=0x5F`, `0x60`, `0x61`).
pub struct Bq27220 {
    id: String,
    address: u8,
    sda: u8,
    scl: u8,
    int: Option<PinRef>,
    reg_ptr: u8,
    regs: [u8; 128],
    battery_mv: u16,
    percent: u8,
    charging: bool,
    design_capacity_mah: u16,
    full_charge_capacity_mah: u16,
    temp_dk: u16,
    sec_state: u8,
    cfg_update: bool,
    pending_unseal: bool,
    selected_mac_addr: Option<u16>,
    mac_buf: [u8; 32],
    mac_sum: u8,
    mac_len: u8,
    data_memory: BTreeMap<u16, u8>,
}

impl Bq27220 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        address: u8,
        sda: u8,
        scl: u8,
        battery_mv: u16,
        percent: u8,
        design_capacity_mah: u16,
        charging: bool,
        int: Option<PinRef>,
    ) -> Self {
        let mut data_memory = BTreeMap::new();
        let cap_be = design_capacity_mah.to_be_bytes();
        data_memory.insert(DM_FULL_CHARGE_CAP, cap_be[0]);
        data_memory.insert(DM_FULL_CHARGE_CAP + 1, cap_be[1]);
        data_memory.insert(DM_DESIGN_CAP, cap_be[0]);
        data_memory.insert(DM_DESIGN_CAP + 1, cap_be[1]);
        let mut s = Self {
            id,
            address,
            sda,
            scl,
            int,
            reg_ptr: 0,
            regs: [0u8; 128],
            battery_mv,
            percent: percent.min(100),
            charging,
            design_capacity_mah,
            full_charge_capacity_mah: design_capacity_mah,
            temp_dk: DEFAULT_TEMP_DK,
            sec_state: SEC_SEALED,
            cfg_update: false,
            pending_unseal: false,
            selected_mac_addr: None,
            mac_buf: [0u8; 32],
            mac_sum: 0,
            mac_len: 0,
            data_memory,
        };
        s.sync_regs();
        s
    }

    fn compute_mac_checksum(addr: u16, data: &[u8]) -> u8 {
        let mut sum: u8 = (addr & 0xFF) as u8;
        sum = sum.wrapping_add((addr >> 8) as u8);
        for &b in data {
            sum = sum.wrapping_add(b);
        }
        !sum
    }

    fn write_word(&mut self, addr: usize, val: u16) {
        let bytes = val.to_le_bytes();
        self.regs[addr] = bytes[0];
        self.regs[addr + 1] = bytes[1];
    }

    fn remaining_capacity_mah(&self) -> u16 {
        ((self.full_charge_capacity_mah as u32 * self.percent as u32) / 100) as u16
    }

    fn current_ma(&self) -> i16 {
        if self.charging {
            if self.percent < 100 { 350 } else { 0 }
        } else {
            -80
        }
    }

    fn operation_status(&self) -> u16 {
        ((self.cfg_update as u16) << 10) | (1 << 7) | ((self.sec_state as u16 & 0x03) << 1)
    }

    fn temperature_c(&self) -> f64 {
        ((self.temp_dk as f64 / 10.0 - 273.15) * 100.0).round() / 100.0
    }

    fn set_mac_word_le(&mut self, addr: u16, word: u16) {
        self.selected_mac_addr = None;
        self.mac_buf = [0u8; 32];
        let bytes = word.to_le_bytes();
        self.mac_buf[0] = bytes[0];
        self.mac_buf[1] = bytes[1];
        self.mac_len = 4;
        self.mac_sum = Self::compute_mac_checksum(addr, &bytes);
    }

    fn handle_control_subcmd(&mut self, subcmd: u16) {
        let was_pending_unseal = self.pending_unseal;
        self.pending_unseal = false;

        match subcmd {
            SUBCMD_DEVICE_NUMBER => self.set_mac_word_le(subcmd, 0x0220),
            SUBCMD_FW_VERSION => self.set_mac_word_le(subcmd, 0x0001),
            SUBCMD_HW_VERSION => self.set_mac_word_le(subcmd, 0x0001),
            SUBCMD_UNSEAL_KEY1 => {
                self.pending_unseal = true;
            }
            SUBCMD_UNSEAL_KEY2 => {
                if was_pending_unseal {
                    self.sec_state = SEC_UNSEALED;
                }
            }
            SUBCMD_FULL_ACCESS_KEY => {
                if self.sec_state == SEC_UNSEALED {
                    self.sec_state = SEC_FULL;
                }
            }
            SUBCMD_SEALED => {
                self.sec_state = SEC_SEALED;
                self.cfg_update = false;
            }
            SUBCMD_ENTER_CFG_UPDATE => {
                self.cfg_update = true;
            }
            SUBCMD_EXIT_CFG_UPDATE_REINIT | SUBCMD_EXIT_CFG_UPDATE => {
                self.cfg_update = false;
            }
            SUBCMD_RESET => {
                self.cfg_update = false;
                self.sec_state = SEC_SEALED;
                self.selected_mac_addr = None;
            }
            _ => {}
        }
    }

    fn read_dm_u16_be(&self, addr: u16) -> u16 {
        let hi = self.data_memory.get(&addr).copied().unwrap_or(0);
        let lo = self
            .data_memory
            .get(&addr.wrapping_add(1))
            .copied()
            .unwrap_or(0);
        u16::from_be_bytes([hi, lo])
    }

    fn select_data_memory(&mut self, addr: u16) {
        self.selected_mac_addr = Some(addr);
        self.mac_buf = [0u8; 32];
        for (i, dst) in self.mac_buf.iter_mut().enumerate() {
            *dst = self
                .data_memory
                .get(&addr.wrapping_add(i as u16))
                .copied()
                .unwrap_or(0);
        }
        self.mac_len = 4;
        self.mac_sum = Self::compute_mac_checksum(addr, &self.mac_buf[0..2]);
    }

    fn commit_selected_data_memory(&mut self, offset: usize, len: usize) {
        if let Some(addr) = self.selected_mac_addr {
            let end = offset.saturating_add(len).min(self.mac_buf.len());
            for i in offset..end {
                self.data_memory
                    .insert(addr.wrapping_add(i as u16), self.mac_buf[i]);
            }
            let write_start = addr.wrapping_add(offset as u16);
            let write_end = addr.wrapping_add(end as u16);
            if write_start < DM_DESIGN_CAP + 2 && write_end > DM_DESIGN_CAP {
                self.design_capacity_mah = self.read_dm_u16_be(DM_DESIGN_CAP);
            }
            if write_start < DM_FULL_CHARGE_CAP + 2 && write_end > DM_FULL_CHARGE_CAP {
                self.full_charge_capacity_mah = self.read_dm_u16_be(DM_FULL_CHARGE_CAP);
            }
            if end > 0 {
                self.mac_sum = Self::compute_mac_checksum(addr, &self.mac_buf[..end]);
            }
        }
    }

    fn sync_regs(&mut self) {
        let mut status: u16 = 1 << 3; // BATTPRES
        if !self.charging {
            status |= 1 << 0; // DSG
        }
        if self.percent >= 100 {
            status |= 1 << 9; // FC
        }

        let current = self.current_ma();
        let remaining = self.remaining_capacity_mah();
        let fcc = self.full_charge_capacity_mah;
        let tte = if self.charging {
            0xFFFF
        } else {
            ((remaining as u32 * 60) / 80).min(0xFFFE) as u16
        };
        let ttf = if !self.charging || self.percent >= 100 {
            0xFFFF
        } else {
            ((fcc.saturating_sub(remaining) as u32 * 60) / 350).min(0xFFFE) as u16
        };
        let avg_power = ((self.battery_mv as i32 * current as i32) / 1000)
            .clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16;
        let op_status = self.operation_status();

        self.write_word(
            REG_CONTROL,
            (1 << 7) | ((self.sec_state as u16 & 0x03) << 1),
        );
        self.write_word(REG_TEMPERATURE, self.temp_dk);
        self.write_word(REG_VOLTAGE, self.battery_mv);
        self.write_word(REG_BATTERY_STATUS, status);
        self.write_word(REG_CURRENT, current as u16);
        self.write_word(REG_REMAINING_CAP, remaining);
        self.write_word(REG_FULL_CHARGE_CAP, fcc);
        self.write_word(REG_AVG_CURRENT, current as u16);
        self.write_word(REG_TIME_TO_EMPTY, tte);
        self.write_word(REG_TIME_TO_FULL, ttf);
        self.write_word(REG_STANDBY_CURRENT, (-10i16) as u16);
        self.write_word(REG_MAX_LOAD_CURRENT, (-250i16) as u16);
        self.write_word(REG_AVG_POWER, avg_power);
        self.write_word(REG_INTERNAL_TEMP, self.temp_dk);
        self.write_word(REG_CYCLE_COUNT, 1);
        self.write_word(REG_SOC, self.percent as u16);
        self.write_word(REG_SOH, 100);
        self.write_word(REG_CHARGE_VOLTAGE, 4200);
        self.write_word(REG_CHARGE_CURRENT, 500);
        self.write_word(REG_OPERATION_STATUS, op_status);
        self.write_word(REG_DESIGN_CAP, self.design_capacity_mah);
        if let Some(addr) = self.selected_mac_addr {
            self.write_word(REG_ALT_MAC, addr);
        }
        self.regs[REG_MAC_DATA..=REG_MAC_DATA_END].copy_from_slice(&self.mac_buf);
        self.regs[REG_MAC_DATA_SUM] = self.mac_sum;
        self.regs[REG_MAC_DATA_LEN] = self.mac_len;
    }
}

impl Peripheral for Bq27220 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "bq27220".to_string(),
            category: "pmic".to_string(),
            description: format!("BQ27220 Battery Fuel Gauge (0x{:02X})", self.address),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        if let Some(PinRef::Mcu(p)) = self.int {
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
            match self.reg_ptr as usize {
                REG_CONTROL if payload.len() >= 2 => {
                    let subcmd = u16::from_le_bytes([payload[0], payload[1]]);
                    self.handle_control_subcmd(subcmd);
                }
                REG_ALT_MAC if payload.len() >= 2 => {
                    let addr = u16::from_le_bytes([payload[0], payload[1]]);
                    if matches!(addr, SUBCMD_DEVICE_NUMBER..=SUBCMD_HW_VERSION) {
                        self.handle_control_subcmd(addr);
                    } else {
                        self.select_data_memory(addr);
                        if payload.len() > 2 {
                            let written = payload[2..].len().min(self.mac_buf.len());
                            for (i, &b) in payload[2..2 + written].iter().enumerate() {
                                self.mac_buf[i] = b;
                            }
                            self.mac_len = (payload.len() as u8).saturating_add(2);
                            self.commit_selected_data_memory(0, written);
                        }
                    }
                }
                REG_MAC_DATA..=REG_MAC_DATA_END if !payload.is_empty() => {
                    let start = self.reg_ptr as usize - REG_MAC_DATA;
                    let mut written = 0usize;
                    for (i, &b) in payload.iter().enumerate() {
                        if start + i < self.mac_buf.len() {
                            self.mac_buf[start + i] = b;
                            written += 1;
                        }
                    }
                    self.commit_selected_data_memory(start, written);
                }
                REG_MAC_DATA_SUM if !payload.is_empty() => {
                    self.mac_sum = payload[0];
                    if payload.len() >= 2 {
                        self.mac_len = payload[1];
                    }
                }
                _ => {}
            }
        }
        self.sync_regs();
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
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if let HostCommand::SetBattery {
            voltage_mv,
            percent,
            charging,
            ..
        } = cmd
        {
            self.battery_mv = voltage_mv;
            self.percent = percent.min(100);
            self.charging = charging;
            self.sync_regs();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "bq27220".to_string(),
            category: "pmic".to_string(),
            state: json!({
                "address": format!("0x{:02X}", self.address),
                "voltage_mv": self.battery_mv,
                "percent": self.percent,
                "charging": self.charging,
                "remaining_capacity_mah": self.remaining_capacity_mah(),
                "full_charge_capacity_mah": self.full_charge_capacity_mah,
                "design_capacity_mah": self.design_capacity_mah,
                "temperature_c": self.temperature_c(),
            }),
        }
    }
}
