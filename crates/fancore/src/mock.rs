//! Simulated hardware, so the daemon and bot can be developed on a laptop.
//!
//! [`ThermalModel`] is built from the measurements on the real board (idle
//! and full-load sweeps, see `fan-policy-handoff.md`); [`Sim`] runs it in
//! real time with a load that alternates between idle and full load.

use crate::{FanActuator, Tach, TempSource, ZoneReading};
use anyhow::Result;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Steady-state max temperature (°C) by fan power (%), OS idle.
const IDLE: [(f32, f32); 20] = [
    (0.0, 50.0),
    (10.0, 49.0),
    (15.0, 46.0),
    (20.0, 42.5),
    (25.0, 41.0),
    (30.0, 40.0),
    (35.0, 38.0),
    (40.0, 37.0),
    (45.0, 36.0),
    (50.0, 35.0),
    (55.0, 34.0),
    (60.0, 34.0),
    (65.0, 33.0),
    (70.0, 33.0),
    (75.0, 33.0),
    (80.0, 32.0),
    (85.0, 32.0),
    (90.0, 32.0),
    (95.0, 31.5),
    (100.0, 31.0),
];

/// Steady-state max temperature (°C) by fan power (%), `stress-ng --cpu 0`.
/// 20 % is extrapolated from an aborted step; 0 % is a guess (never measured).
const FULL: [(f32, f32); 7] = [
    (0.0, 110.0),
    (20.0, 87.5),
    (30.0, 75.4),
    (45.0, 67.8),
    (60.0, 63.1),
    (80.0, 59.8),
    (100.0, 57.1),
];

/// Heatsink time constant (s) by fan power (%), fitted from the load sweep.
const TAU: [(f32, f32); 6] = [
    (20.0, 227.0),
    (30.0, 201.0),
    (45.0, 140.0),
    (60.0, 109.0),
    (80.0, 136.0),
    (100.0, 55.0),
];

/// Die temperature jump at full load, on top of the heatsink, and its time constant.
const DIE_RISE: f32 = 11.0;
const DIE_TAU: f32 = 3.0;

/// The board's sensors report in steps of this size.
pub const SENSOR_STEP: f32 = 0.923;

fn interp(table: &[(f32, f32)], x: f32) -> f32 {
    if x <= table[0].0 {
        return table[0].1;
    }
    for w in table.windows(2) {
        let ((x0, y0), (x1, y1)) = (w[0], w[1]);
        if x <= x1 {
            return y0 + (y1 - y0) * (x - x0) / (x1 - x0);
        }
    }
    table[table.len() - 1].1
}

/// Two-node model of the board: the heatsink settles towards the measured
/// steady state with the measured time constant, and the die adds a fast
/// jump proportional to the load.
#[derive(Debug, Clone)]
pub struct ThermalModel {
    /// Heatsink part of the temperature (°C).
    pub heatsink: f32,
    /// Fast die part on top of the heatsink (°C).
    pub die: f32,
    noise: u32,
}

impl ThermalModel {
    /// Start in the steady state for this fan power and load.
    pub fn settled(duty: f32, load: f32) -> Self {
        let mut m = Self {
            heatsink: 0.0,
            die: DIE_RISE * load,
            noise: 1,
        };
        m.heatsink = Self::steady(duty, load) - m.die;
        m
    }

    /// Measured steady-state temperature; `load` from 0 (idle) to 1 (all cores busy).
    pub fn steady(duty: f32, load: f32) -> f32 {
        let idle = interp(&IDLE, duty);
        idle + load.clamp(0.0, 1.0) * (interp(&FULL, duty) - idle)
    }

    /// Advance by `dt` seconds.
    pub fn step(&mut self, duty: f32, load: f32, dt: f32) {
        let load = load.clamp(0.0, 1.0);
        let die_goal = DIE_RISE * load;
        let sink_goal = Self::steady(duty, load) - die_goal;
        // Exact solution of dT/dt = (goal - T) / tau over the step.
        self.die += (die_goal - self.die) * (1.0 - (-dt / DIE_TAU).exp());
        self.heatsink += (sink_goal - self.heatsink) * (1.0 - (-dt / interp(&TAU, duty)).exp());
    }

    /// True temperature (°C).
    pub fn temp(&self) -> f32 {
        self.heatsink + self.die
    }

    /// What the sensor reports: the true value with a little noise,
    /// quantised like the real sensor.
    pub fn reading(&mut self) -> f32 {
        // xorshift: deterministic, so tests are repeatable.
        self.noise ^= self.noise << 13;
        self.noise ^= self.noise >> 17;
        self.noise ^= self.noise << 5;
        let jitter = (self.noise % 1000) as f32 / 1000.0 - 0.5; // ±0.5 °C
        ((self.temp() + 0.6 * jitter) / SENSOR_STEP).round() * SENSOR_STEP
    }
}

#[derive(Debug)]
struct State {
    model: ThermalModel,
    fan_percent: f32,
    last: Instant,
    started: Instant,
}

/// Shared simulation; hand out its sensor, fan and tach.
#[derive(Clone)]
pub struct Sim(Arc<Mutex<State>>);

impl Default for Sim {
    fn default() -> Self {
        let now = Instant::now();
        // Idle and settled at the speed the real fan starts with.
        let duty = 100.0;
        Sim(Arc::new(Mutex::new(State {
            model: ThermalModel::settled(duty, 0.0),
            fan_percent: duty,
            last: now,
            started: now,
        })))
    }
}

impl Sim {
    /// Load pattern: 10 min idle, then 10 min with all cores busy, repeating.
    fn load_at(secs: f32) -> f32 {
        if secs % 1200.0 < 600.0 {
            0.0
        } else {
            1.0
        }
    }

    fn step(&self) -> f32 {
        let mut s = self.0.lock().unwrap();
        let dt = s.last.elapsed().as_secs_f32().min(10.0);
        s.last = Instant::now();
        let load = Self::load_at(s.started.elapsed().as_secs_f32());
        let duty = s.fan_percent;
        s.model.step(duty, load, dt);
        s.model.reading()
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
        let t = self.0.step();
        Ok(vec![
            ZoneReading {
                name: "soc-thermal".into(),
                celsius: t - 1.8,
            },
            ZoneReading {
                name: "bigcore0-thermal".into(),
                celsius: t,
            },
            ZoneReading {
                name: "littlecore-thermal".into(),
                celsius: t - 0.9,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_measured_tables() {
        assert_eq!(ThermalModel::steady(20.0, 0.0), 42.5);
        assert_eq!(ThermalModel::steady(45.0, 1.0), 67.8);
        assert!((ThermalModel::steady(50.0, 1.0) - 66.23).abs() < 0.01);
        // Settles to the steady state.
        let mut m = ThermalModel::settled(100.0, 0.0);
        for _ in 0..3000 {
            m.step(60.0, 1.0, 1.0);
        }
        assert!((m.temp() - 63.1).abs() < 0.01);
    }

    #[test]
    fn die_jumps_fast_heatsink_follows_slowly() {
        // Load sweep at 100 %: 35.2 °C, then 47.2 °C after 5 s.
        let mut m = ThermalModel::settled(100.0, 0.0);
        let start = m.temp();
        m.step(100.0, 1.0, 5.0);
        let jump = m.temp() - start;
        assert!((9.0..13.0).contains(&jump), "die jump {jump}");
        // One time constant later the heatsink has done ~63 % of the rest.
        for _ in 0..55 {
            m.step(100.0, 1.0, 1.0);
        }
        assert!((m.temp() - 53.0).abs() < 1.5, "{}", m.temp());
    }

    #[test]
    fn readings_are_quantised() {
        let mut m = ThermalModel::settled(50.0, 0.5);
        let r = m.reading();
        assert!(((r / SENSOR_STEP) - (r / SENSOR_STEP).round()).abs() < 1e-3);
        assert!((r - m.temp()).abs() < 1.3);
    }
}
