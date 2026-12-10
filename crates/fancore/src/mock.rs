//! Simulated hardware, so the daemon and bot can be developed on a laptop.
//!
//! A first-order thermal model couples the fake fan to the fake sensor:
//! `C dT/dt = P - k(fan) (T - T_ambient)`, with a load that wanders over time.

use crate::{FanActuator, Tach, TempSource, ZoneReading};
use anyhow::Result;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug)]
struct Model {
    temp: f32,
    fan_percent: f32,
    last: Instant,
    started: Instant,
}

/// Shared simulation; hand out its sensor, fan and tach.
#[derive(Clone)]
pub struct Sim(Arc<Mutex<Model>>);

impl Default for Sim {
    fn default() -> Self {
        let now = Instant::now();
        Sim(Arc::new(Mutex::new(Model {
            temp: 45.0,
            fan_percent: 100.0,
            last: now,
            started: now,
        })))
    }
}

impl Sim {
    fn step(&self) -> (f32, f32) {
        let mut m = self.0.lock().unwrap();
        let dt = m.last.elapsed().as_secs_f32().min(10.0);
        m.last = Instant::now();
        let t = m.started.elapsed().as_secs_f32();
        // Load swings between ~2 W and ~9 W with a 3-minute period.
        let power = 5.5 + 3.5 * (t / 180.0 * std::f32::consts::TAU).sin();
        let ambient = 25.0;
        let k = 0.08 + 0.25 * m.fan_percent / 100.0; // W/K
        let capacity = 30.0; // J/K
        m.temp += dt * (power - k * (m.temp - ambient)) / capacity;
        (m.temp, m.fan_percent)
    }

    pub fn sensor(&self) -> MockThermal {
        MockThermal(self.clone())
    }
    pub fn fan(&self) -> MockFan {
        MockFan(self.clone())
    }
    pub fn tach(&self) -> MockTach {
        MockTach(self.clone())
    }
}

pub struct MockThermal(Sim);
pub struct MockFan(Sim);
pub struct MockTach(Sim);

impl TempSource for MockThermal {
    fn read(&mut self) -> Result<Vec<ZoneReading>> {
        let (t, _) = self.0.step();
        Ok(vec![
            ZoneReading {
                name: "soc-thermal".into(),
                celsius: t,
            },
            ZoneReading {
                name: "bigcore0-thermal".into(),
                celsius: t + 1.5,
            },
            ZoneReading {
                name: "littlecore-thermal".into(),
                celsius: t - 1.0,
            },
        ])
    }
}

impl FanActuator for MockFan {
    fn set_percent(&mut self, percent: f32) -> Result<()> {
        self.0 .0.lock().unwrap().fan_percent = percent.clamp(0.0, 100.0);
        Ok(())
    }
    fn percent(&self) -> f32 {
        self.0 .0.lock().unwrap().fan_percent
    }
}

impl Tach for MockTach {
    fn rpm(&mut self) -> Result<Option<f32>> {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let p = self.0 .0.lock().unwrap().fan_percent;
        // Noctua NF-A4x10 5V PWM: ~5000 RPM at 100 %, stops at 0 %.
        Ok(Some(if p <= 0.0 { 0.0 } else { 1000.0 + 40.0 * p }))
    }
}
