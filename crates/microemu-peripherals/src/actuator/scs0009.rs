use microemu_config::ScsServoDef;
use microemu_core::{
    BusClaims, Peripheral, PeripheralAction, PeripheralInfo, PeripheralSnapshot, PinRef,
    UartClaimSpec,
};
use serde_json::json;
use std::collections::BTreeMap;

/// SCS0009 rated no-load speed at 6V: ~0.10 s / 60 deg = 600 deg/s = 1920 steps/s (0.3125 deg/step).
const MAX_STEPS_PER_SEC: f32 = 1920.0;

#[derive(Debug, Clone)]
struct ServoState {
    id: u8,
    name: String,
    mem: [u8; 72],
    present_pos: f32,
    goal_pos: u16,
    goal_speed_steps_s: f32,
    present_speed_steps_s: f32,
    pwm_velocity: f32,
    min_pos: u16,
    max_pos: u16,
    torque_enabled: bool,
    pwm_mode: bool,
}

impl ServoState {
    fn new(def: &ScsServoDef) -> Self {
        let mut mem = [0u8; 72];
        mem[3] = 0x03;
        mem[4] = 0x09;
        mem[5] = def.id;
        mem[6] = 0x00; // 1 Mbps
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
            goal_speed_steps_s: MAX_STEPS_PER_SEC,
            present_speed_steps_s: 0.0,
            pwm_velocity: 0.0,
            min_pos: def.min_pos,
            max_pos: def.max_pos,
            torque_enabled: false,
            pwm_mode: false,
        }
    }

    fn step_physics(&mut self, dt_s: f32, powered: bool) {
        if !powered || !self.torque_enabled || dt_s <= 0.0 {
            self.present_speed_steps_s = 0.0;
            self.sync_read_regs();
            return;
        }
        if self.pwm_mode {
            self.present_speed_steps_s = self.pwm_velocity;
            self.present_pos = (self.present_pos + self.pwm_velocity * dt_s).rem_euclid(1024.0);
        } else {
            let diff = self.goal_pos as f32 - self.present_pos;
            let max_step = self.goal_speed_steps_s.clamp(1.0, MAX_STEPS_PER_SEC) * dt_s;
            if diff.abs() <= max_step {
                self.present_pos = self.goal_pos as f32;
                self.present_speed_steps_s = 0.0;
            } else {
                let dir = diff.signum();
                self.present_pos += dir * max_step;
                self.present_speed_steps_s = dir * self.goal_speed_steps_s.min(MAX_STEPS_PER_SEC);
            }
        }
        self.sync_read_regs();
    }

    fn sync_read_regs(&mut self) {
        let p = (self.present_pos.round() as u16).clamp(0, 1023);
        let pb = p.to_be_bytes();
        self.mem[56] = pb[0];
        self.mem[57] = pb[1];

        let spd_mag = (self.present_speed_steps_s.abs().round() as u16).min(0x7FFF);
        let spd_reg = if self.present_speed_steps_s < 0.0 {
            spd_mag | 0x8000
        } else {
            spd_mag
        };
        let sb = spd_reg.to_be_bytes();
        self.mem[58] = sb[0];
        self.mem[59] = sb[1];

        let moving = self.present_speed_steps_s.abs() > 0.5;
        self.mem[66] = u8::from(moving);
        let load: u16 = if moving { 120 } else { 0 };
        let lb = load.to_be_bytes();
        self.mem[60] = lb[0];
        self.mem[61] = lb[1];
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

        let end = addr as usize + data.len();
        if self.pwm_mode && addr <= 45 && end >= 46 {
            let raw = u16::from_be_bytes([self.mem[44], self.mem[45]]);
            let mag = (raw & 0x03FF) as f32 / 1023.0;
            let dir = if (raw & 0x0400) != 0 { -1.0 } else { 1.0 };
            self.pwm_velocity = dir * mag * MAX_STEPS_PER_SEC;
        } else if addr <= 47 && end >= 44 {
            let g = u16::from_be_bytes([self.mem[42], self.mem[43]]);
            self.goal_pos = g.clamp(self.min_pos, self.max_pos);
            let time_ms = u16::from_be_bytes([self.mem[44], self.mem[45]]);
            let speed = u16::from_be_bytes([self.mem[46], self.mem[47]]);
            if time_ms > 0 {
                let dist = (self.goal_pos as f32 - self.present_pos).abs();
                self.goal_speed_steps_s =
                    (dist / (time_ms as f32 / 1000.0)).clamp(1.0, MAX_STEPS_PER_SEC);
            } else if speed > 0 {
                self.goal_speed_steps_s = (speed as f32).min(MAX_STEPS_PER_SEC);
            } else {
                self.goal_speed_steps_s = MAX_STEPS_PER_SEC;
            }
            if !self.torque_enabled && addr <= 43 {
                // Writing Goal Position auto-enables torque on real SCSCL servos
                self.torque_enabled = true;
                self.mem[40] = 1;
            }
        }
        self.sync_read_regs();
    }

    fn angle_deg(&self) -> f32 {
        (self.present_pos - 512.0) * 0.3125
    }
}

/// Feetech SCS0009 Serial Servo Bus on UART (M5Stack-Chan Yaw ID=1 & Pitch ID=2).
///
/// Integrates real angular motion physics (600 deg/s max, Goal Time / Goal Speed / PWM mode)
/// in `sim_time_ns` and replies with realistic 1 Mbps half-duplex serial turnaround latency.
pub struct Scs0009Bus {
    id: String,
    tx_pin: u8,
    rx_pin: u8,
    baud: u32,
    power: Option<PinRef>,
    powered: bool,
    servos: BTreeMap<u8, ServoState>,
    rx_parser: Vec<u8>,
    last_tick_ns: u64,
}

impl Scs0009Bus {
    pub fn new(
        id: String,
        tx_pin: u8,
        rx_pin: u8,
        baud: u32,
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
            baud: baud.max(9_600),
            power,
            powered: true,
            servos,
            rx_parser: Vec::new(),
            last_tick_ns: 0,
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

    fn reply_delay_ns(&self, reply_len: usize) -> u64 {
        // 50 us half-duplex bus turnaround + 10 bits/byte at baud
        let wire_ns = (reply_len as u64) * 10 * 1_000_000_000 / (self.baud.max(9600) as u64);
        50_000 + wire_ns
    }

    fn advance_physics(&mut self, sim_time_ns: u64) {
        if sim_time_ns > self.last_tick_ns {
            let dt_s = (sim_time_ns - self.last_tick_ns) as f32 / 1_000_000_000.0;
            self.last_tick_ns = sim_time_ns;
            let pwr = self.powered;
            for s in self.servos.values_mut() {
                s.step_physics(dt_s, pwr);
            }
        }
    }

    fn process_packet(
        &mut self,
        pkt: &[u8],
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        if pkt.len() < 4 || !self.powered {
            return;
        }
        let id = pkt[0];
        let inst = pkt[2];
        let params = &pkt[3..pkt.len() - 1];

        match inst {
            0x01 => {
                if self.servos.contains_key(&id) {
                    let data = Self::make_reply(id, 0, &[]);
                    let delay = self.reply_delay_ns(data.len());
                    actions.push(PeripheralAction::UartRx {
                        rx_pin: self.rx_pin,
                        data,
                        at_ns: sim_time_ns.saturating_add(delay),
                    });
                }
            }
            0x02 if params.len() >= 2 => {
                let addr = params[0] as usize;
                let rlen = params[1] as usize;
                if let Some(s) = self.servos.get_mut(&id) {
                    s.sync_read_regs();
                    let mut out = vec![0u8; rlen];
                    for (i, dst) in out.iter_mut().enumerate() {
                        *dst = s.mem.get(addr + i).copied().unwrap_or(0);
                    }
                    let data = Self::make_reply(id, 0, &out);
                    let delay = self.reply_delay_ns(data.len());
                    actions.push(PeripheralAction::UartRx {
                        rx_pin: self.rx_pin,
                        data,
                        at_ns: sim_time_ns.saturating_add(delay),
                    });
                }
            }
            0x03 if !params.is_empty() => {
                let addr = params[0];
                let data_slice = &params[1..];
                if id == 0xFE {
                    for s in self.servos.values_mut() {
                        s.write_mem(addr, data_slice);
                    }
                } else if let Some(s) = self.servos.get_mut(&id) {
                    s.write_mem(addr, data_slice);
                    let data = Self::make_reply(id, 0, &[]);
                    let delay = self.reply_delay_ns(data.len());
                    actions.push(PeripheralAction::UartRx {
                        rx_pin: self.rx_pin,
                        data,
                        at_ns: sim_time_ns.saturating_add(delay),
                    });
                }
            }
            0x83 if params.len() >= 2 => {
                let addr = params[0];
                let dlen = params[1] as usize;
                let mut idx = 2;
                while idx + 1 + dlen <= params.len() {
                    let sid = params[idx];
                    let data_slice = &params[idx + 1..idx + 1 + dlen];
                    if let Some(s) = self.servos.get_mut(&sid) {
                        s.write_mem(addr, data_slice);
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

    fn reset(&mut self, sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.last_tick_ns = sim_time_ns;
    }

    fn tick(&mut self, sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.advance_physics(sim_time_ns);
    }

    fn on_uart_tx(
        &mut self,
        _tx_pin: u8,
        data: &[u8],
        sim_time_ns: u64,
        actions: &mut Vec<PeripheralAction>,
    ) {
        self.advance_physics(sim_time_ns);
        self.rx_parser.extend_from_slice(data);
        loop {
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
                    "speed_steps_s": s.present_speed_steps_s.round() as i32,
                    "moving": s.present_speed_steps_s.abs() > 0.5,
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
