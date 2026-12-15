use microemu_config::ScsServoDef;
use microemu_core::{
    BusClaims, Peripheral, PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
    UartClaimSpec,
};
use serde_json::json;
use std::collections::BTreeMap;

/// Individual Feetech SCS0009 Serial Bus Servo state (big-endian SCSCL register map).
#[derive(Debug, Clone)]
struct ServoState {
    id: u8,
    name: String,
    mem: [u8; 72],
    present_pos: f32,
    goal_pos: u16,
    min_pos: u16,
    max_pos: u16,
    torque_enabled: bool,
    pwm_mode: bool,
}

impl ServoState {
    fn new(def: &ScsServoDef) -> Self {
        let mut mem = [0u8; 72];
        mem[3] = 0x03; // Version L
        mem[4] = 0x09; // Version H
        mem[5] = def.id;
        mem[6] = 0x00; // 1 Mbps
        // SCSCL uses big-endian 16-bit fields!
        let min_b = def.min_pos.to_be_bytes();
        let max_b = def.max_pos.to_be_bytes();
        let pos_b = def.default_pos.to_be_bytes();
        mem[9] = min_b[0];
        mem[10] = min_b[1];
        mem[11] = max_b[0];
        mem[12] = max_b[1];
        mem[42] = pos_b[0];
        mem[43] = pos_b[1];
        mem[56] = pos_b[0];
        mem[57] = pos_b[1];
        mem[62] = 60; // 6.0 V
        mem[63] = 32; // 32 C
        Self {
            id: def.id,
            name: def.name.clone(),
            mem,
            present_pos: def.default_pos as f32,
            goal_pos: def.default_pos,
            min_pos: def.min_pos,
            max_pos: def.max_pos,
            torque_enabled: false,
            pwm_mode: false,
        }
    }

    fn sync_read_regs(&mut self) {
        let p = (self.present_pos.round() as u16).clamp(self.min_pos, self.max_pos);
        let b = p.to_be_bytes();
        self.mem[56] = b[0];
        self.mem[57] = b[1];
        self.mem[66] = u8::from((self.present_pos - self.goal_pos as f32).abs() > 1.0);
    }

    fn write_mem(&mut self, addr: u8, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let a = addr as usize + i;
            if a < self.mem.len() {
                self.mem[a] = b;
            }
        }
        self.torque_enabled = self.mem[40] != 0;
        let min_lim = u16::from_be_bytes([self.mem[9], self.mem[10]]);
        let max_lim = u16::from_be_bytes([self.mem[11], self.mem[12]]);
        self.pwm_mode = min_lim == 0 && max_lim == 0;
        if addr <= 43 && (addr as usize + data.len()) >= 44 {
            let g = u16::from_be_bytes([self.mem[42], self.mem[43]]);
            self.goal_pos = g.clamp(self.min_pos, self.max_pos);
            // Smooth immediate follow in emulator so ReadPos sees movement right away
            if self.torque_enabled {
                self.present_pos = self.goal_pos as f32;
            }
            self.sync_read_regs();
        }
    }

    fn angle_deg(&self) -> f32 {
        // 0.3125 deg/step centered around 512
        (self.present_pos - 512.0) * 0.3125
    }
}

/// Feetech SCS0009 Serial Servo Bus on UART (used in M5Stack-Chan for Yaw ID=1 & Pitch ID=2).
pub struct Scs0009Bus {
    id: String,
    tx_pin: u8,
    rx_pin: u8,
    power: Option<PinRef>,
    powered: bool,
    servos: BTreeMap<u8, ServoState>,
    rx_parser: Vec<u8>,
}

impl Scs0009Bus {
    pub fn new(
        id: String,
        tx_pin: u8,
        rx_pin: u8,
        power: Option<PinRef>,
        defs: &[ScsServoDef],
    ) -> Self {
        let mut servos = BTreeMap::new();
        for d in defs {
            servos.insert(d.id, ServoState::new(d));
        }
        Self {
            id,
            tx_pin,
            rx_pin,
            power,
            powered: true,
            servos,
            rx_parser: Vec::new(),
        }
    }

    fn checksum(bytes: &[u8]) -> u8 {
        let sum: u8 = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        !sum
    }

    fn make_reply(id: u8, err: u8, params: &[u8]) -> Vec<u8> {
        let len = (params.len() + 2) as u8;
        let mut pkt = Vec::with_capacity(6 + params.len());
        pkt.push(0xFF);
        pkt.push(0xFF);
        pkt.push(id);
        pkt.push(len);
        pkt.push(err);
        pkt.extend_from_slice(params);
        let ck = Self::checksum(&pkt[2..]);
        pkt.push(ck);
        pkt
    }

    fn process_packet(&mut self, pkt: &[u8], sim_time_ns: u64, actions: &mut Vec<PeripheralAction>) {
        // pkt = [ID, LEN, INST, PARAMS..., CHK]
        if pkt.len() < 4 {
            return;
        }
        let id = pkt[0];
        let inst = pkt[2];
        let params = &pkt[3..pkt.len() - 1];
        if !self.powered {
            return;
        }

        match inst {
            0x01 => {
                // PING
                if self.servos.contains_key(&id) {
                    actions.push(PeripheralAction::UartRx {
                        rx_pin: self.rx_pin,
                        data: Self::make_reply(id, 0, &[]),
                        at_ns: sim_time_ns + 50_000,
                    });
                }
            }
            0x02 if params.len() >= 2 => {
                // READ: params[0]=addr, params[1]=len
                let addr = params[0] as usize;
                let rlen = params[1] as usize;
                if let Some(s) = self.servos.get_mut(&id) {
                    s.sync_read_regs();
                    let mut out = vec![0u8; rlen];
                    for (i, dst) in out.iter_mut().enumerate() {
                        *dst = s.mem.get(addr + i).copied().unwrap_or(0);
                    }
                    actions.push(PeripheralAction::UartRx {
                        rx_pin: self.rx_pin,
                        data: Self::make_reply(id, 0, &out),
                        at_ns: sim_time_ns + 50_000,
                    });
                }
            }
            0x03 if !params.is_empty() => {
                // WRITE: params[0]=addr, params[1..]=data
                let addr = params[0];
                let data = &params[1..];
                if id == 0xFE {
                    for s in self.servos.values_mut() {
                        s.write_mem(addr, data);
                    }
                } else if let Some(s) = self.servos.get_mut(&id) {
                    s.write_mem(addr, data);
                    actions.push(PeripheralAction::UartRx {
                        rx_pin: self.rx_pin,
                        data: Self::make_reply(id, 0, &[]),
                        at_ns: sim_time_ns + 50_000,
                    });
                }
            }
            0x83 if params.len() >= 2 => {
                // SYNC_WRITE: params[0]=addr, params[1]=data_len, then [id, data...] repeating
                let addr = params[0];
                let dlen = params[1] as usize;
                let mut idx = 2;
                while idx + 1 + dlen <= params.len() {
                    let sid = params[idx];
                    let data = &params[idx + 1..idx + 1 + dlen];
                    if let Some(s) = self.servos.get_mut(&sid) {
                        s.write_mem(addr, data);
                    }
                    idx += 1 + dlen;
                }
            }
            _ => {}
        }
    }
}

impl Peripheral for Scs0009Bus {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "scs0009-bus".to_string(),
            category: "actuator".to_string(),
            description: format!("Feetech SCS0009 Servo Bus ({} servos)", self.servos.len()),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut virtual_inputs = Vec::new();
        if let Some(PinRef::Expander { device, pin }) = &self.power {
            virtual_inputs.push((device.clone(), *pin));
        }
        BusClaims {
            uart: vec![UartClaimSpec {
                tx: self.tx_pin,
                rx: self.rx_pin,
            }],
            virtual_inputs,
            ..Default::default()
        }
    }

    fn on_uart_tx(
        &mut self,
        _tx_pin: u8,
        data: &[u8],
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        self.rx_parser.extend_from_slice(data);
        loop {
            // Find 0xFF 0xFF header
            let Some(pos) = self.rx_parser.windows(2).position(|w| w == [0xFF, 0xFF]) else {
                if self.rx_parser.len() > 1 {
                    let last = *self.rx_parser.last().unwrap();
                    self.rx_parser.clear();
                    if last == 0xFF {
                        self.rx_parser.push(0xFF);
                    }
                }
                break;
            };
            if pos > 0 {
                self.rx_parser.drain(..pos);
            }
            if self.rx_parser.len() < 4 {
                break;
            }
            let len = self.rx_parser[3] as usize;
            let total = 4 + len;
            if self.rx_parser.len() < total {
                break;
            }
            let frame: Vec<u8> = self.rx_parser.drain(..total).collect();
            let body = &frame[2..];
            let expected_ck = Self::checksum(&body[..body.len() - 1]);
            if *body.last().unwrap() == expected_ck {
                self.process_packet(body, sim_time_ns, actions);
            }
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
        if self.power.as_ref().and_then(|p| p.as_expander()) == Some((device, pin)) {
            self.powered = high;
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        let servos: Vec<_> = self
            .servos
            .values()
            .map(|s| {
                json!({
                    "id": s.id,
                    "name": s.name,
                    "pos": s.present_pos.round() as u16,
                    "goal_pos": s.goal_pos,
                    "angle_deg": (s.angle_deg() * 10.0).round() / 10.0,
                    "torque_enabled": s.torque_enabled,
                    "pwm_mode": s.pwm_mode,
                })
            })
            .collect();
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "scs0009-bus".to_string(),
            category: "actuator".to_string(),
            state: json!({
                "powered": self.powered,
                "servos": servos,
            }),
        }
    }
}
