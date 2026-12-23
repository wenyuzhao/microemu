use microemu_core::{
    BusClaims, GpioClaimSpec, Peripheral, PeripheralAction, PeripheralInfo, PeripheralSnapshot,
};
use serde_json::json;

/// WS2812 / NeoPixel Addressable RGB LED Strip (decodes RMT/GPIO edge pulse timings, GRB order).
/// Used in M5PaperColor (2x RGB LEDs on GPIO 21).
pub struct Ws2812 {
    id: String,
    pin: u8,
    leds: Vec<[u8; 3]>,
    cur_bits: Vec<u8>,
    open_edge: Option<(bool, u64)>,
}

impl Ws2812 {
    pub fn new(id: String, pin: u8, count: u16) -> Self {
        Self {
            id,
            pin,
            leds: vec![[0, 0, 0]; count as usize],
            cur_bits: Vec::new(),
            open_edge: None,
        }
    }

    fn feed_pulse(&mut self, high: bool, width_ns: u32) {
        if high {
            // T0H ~ 350-400ns, T1H ~ 700-800ns; threshold at 550ns
            self.cur_bits.push(u8::from(width_ns >= 550));
        } else if width_ns >= 40_000 {
            // >40 us low reset pulse latches strip
            self.latch();
        }
    }

    fn latch(&mut self) {
        let bytes: Vec<u8> = self
            .cur_bits
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bits| {
                bits.iter()
                    .enumerate()
                    .fold(0u8, |acc, (i, &b)| acc | ((b & 1) << (7 - i)))
            })
            .collect();
        for (i, grb) in bytes.as_chunks::<3>().0.iter().enumerate() {
            if i < self.leds.len() {
                self.leds[i] = [grb[1], grb[0], grb[2]]; // GRB -> RGB
            }
        }
        self.cur_bits.clear();
    }
}

impl Peripheral for Ws2812 {
    fn info(&self) -> PeripheralInfo {
        PeripheralInfo {
            id: self.id.clone(),
            kind: "ws2812".to_string(),
            category: "led".to_string(),
            description: format!(
                "WS2812 RGB Strip ({} LEDs, GPIO {})",
                self.leds.len(),
                self.pin
            ),
        }
    }

    fn claims(&self) -> BusClaims {
        let mut gpio = GpioClaimSpec::default();
        gpio.edge_pins.push(self.pin);
        BusClaims {
            gpio,
            ..Default::default()
        }
    }

    fn reset(&mut self, _sim_time_ns: u64, _actions: &mut Vec<PeripheralAction>) {
        self.leds.fill([0, 0, 0]);
        self.cur_bits.clear();
        self.open_edge = None;
    }

    fn on_gpio_edges(
        &mut self,
        pin: u8,
        initial_high: bool,
        durations_ns: &[u32],
        sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if pin != self.pin {
            return;
        }
        // Close the open trailing level from the previous GpioEdges message (esp_cosim.proto).
        if let Some((prev_high, prev_ns)) = self.open_edge.take() {
            let delta = sim_time_ns.saturating_sub(prev_ns);
            if delta > 0 && delta < u32::MAX as u64 {
                self.feed_pulse(prev_high, delta as u32);
            }
        }

        let mut high = initial_high;
        let mut cursor_ns = sim_time_ns;
        for &w in durations_ns {
            self.feed_pulse(high, w);
            cursor_ns = cursor_ns.saturating_add(w as u64);
            high = !high;
        }
        self.open_edge = Some((high, cursor_ns));

        if self.cur_bits.len() >= self.leds.len() * 24 {
            self.latch();
        }
    }

    fn snapshot(&self) -> PeripheralSnapshot {
        PeripheralSnapshot {
            id: self.id.clone(),
            kind: "ws2812".to_string(),
            category: "led".to_string(),
            state: json!({
                "pin": self.pin,
                "leds": self.leds,
            }),
        }
    }
}
