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
}

impl Ws2812 {
    pub fn new(id: String, pin: u8, count: u16) -> Self {
        Self {
            id,
            pin,
            leds: vec![[0, 0, 0]; count as usize],
            cur_bits: Vec::new(),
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
    }

    fn on_gpio_edges(
        &mut self,
        pin: u8,
        initial_high: bool,
        durations_ns: &[u32],
        _sim_time_ns: u64,
        _actions: &mut Vec<PeripheralAction>,
    ) {
        if pin != self.pin {
            return;
        }
        let mut high = initial_high;
        for &w in durations_ns {
            if high {
                // T0H ~ 350ns, T1H ~ 700-800ns; threshold at 550ns
                self.cur_bits.push(u8::from(w >= 550));
            } else if w >= 40_000 {
                // >40 us low reset pulse latches strip
                self.latch();
            }
            high = !high;
        }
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
