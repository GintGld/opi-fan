//! Decision logic, kept free of I/O so it can be unit-tested.

use crate::config::SafetyConfig;
use anyhow::Result;
use fancore::proto::{Level, Mode, Request, Response, Sample, Status, MAX_MANUAL_SECS};
use fancore::thermal::max_celsius;
use fancore::{Curve, ZoneReading};
use std::collections::VecDeque;
use std::time::Instant;

pub struct Controller {
    safety: SafetyConfig,
    curve: Curve,
    ema_alpha: f32,

    manual: Option<Manual>,
    zones: Vec<ZoneReading>,
    max_temp: Option<f32>,
    smoothed: Option<f32>,
    temp_level: Level,
    sensor_failures: u32,
    fan_write_failed: bool,
    stall_ticks: u32,
    rpm: Option<f32>,
    duty: f32,

    history: VecDeque<Sample>,
    history_cap: usize,
    started: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Manual {
    percent: f32,
    until: u64,
}

/// Ticks the tach must report a stopped fan before it counts as a fault.
const STALL_TICKS: u32 = 3;

impl Controller {
    pub fn new(safety: SafetyConfig, curve: Curve, ema_alpha: f32, history_cap: usize) -> Self {
        Self {
            safety,
            curve,
            ema_alpha,
            manual: None,
            zones: Vec::new(),
            max_temp: None,
            smoothed: None,
            temp_level: Level::Normal,
            sensor_failures: 0,
            fan_write_failed: false,
            stall_ticks: 0,
            rpm: None,
            duty: 100.0,
            history: VecDeque::new(),
            history_cap: history_cap.max(1),
            started: Instant::now(),
        }
    }

    /// One control step. Returns the fan power to write.
    pub fn tick(&mut self, readings: Result<Vec<ZoneReading>>, rpm: Option<f32>, now: u64) -> f32 {
        match readings {
            Ok(z) => {
                self.sensor_failures = 0;
                self.max_temp = max_celsius(&z);
                if let Some(t) = self.max_temp {
                    self.smoothed = Some(match self.smoothed {
                        Some(s) => s + self.ema_alpha * (t - s),
                        None => t,
                    });
                }
                self.zones = z;
            }
            Err(e) => {
                self.sensor_failures += 1;
                log::warn!("sensor read failed ({}x): {e:#}", self.sensor_failures);
            }
        }
        if self.manual.is_some_and(|m| now >= m.until) {
            log::info!("manual override expired, back to auto");
            self.manual = None;
        }
        self.rpm = rpm;
        self.update_temp_level();
        self.update_stall();

        let level = self.level();
        let duty = if level != Level::Normal {
            100.0
        } else if self.sensor_failures > 0 {
            // A single failed read: hold the current speed.
            self.duty
        } else if let Some(m) = self.manual {
            m.percent
        } else {
            match self.smoothed {
                Some(t) => {
                    let d = self.curve.update(t);
                    return self.commit(d, now);
                }
                None => 100.0,
            }
        };
        self.curve.sync(duty);
        self.commit(duty, now)
    }

    fn commit(&mut self, duty: f32, now: u64) -> f32 {
        self.duty = duty;
        if let Some(t) = self.max_temp {
            if self.history.len() == self.history_cap {
                self.history.pop_front();
            }
            self.history.push_back(Sample {
                ts: now,
                max_temp: t,
                duty,
                rpm: self.rpm,
            });
        }
        duty
    }

    fn update_temp_level(&mut self) {
        let Some(t) = self.max_temp else { return };
        let s = &self.safety;
        let thresholds = [
            (Level::Critical, s.critical_at),
            (Level::Hot, s.hot_at),
            (Level::Warm, s.force_full_at),
        ];
        // Enter a level at its threshold; leave it only `level_hysteresis` below.
        let mut level = Level::Normal;
        for (lvl, at) in thresholds {
            let enter = if self.temp_level >= lvl {
                at - s.level_hysteresis
            } else {
                at
            };
            if t >= enter {
                level = lvl;
                break;
            }
        }
        if level != self.temp_level {
            log::info!(
                "temperature level {:?} -> {:?} at {t:.1} °C",
                self.temp_level,
                level
            );
            self.temp_level = level;
        }
    }

    fn update_stall(&mut self) {
        match self.rpm {
            Some(r) if self.duty >= self.safety.stall_min_duty && r < self.safety.stall_rpm => {
                self.stall_ticks += 1
            }
            _ => self.stall_ticks = 0,
        }
    }

    /// Report whether writing the PWM worked.
    pub fn fan_write_result(&mut self, ok: bool) {
        if self.fan_write_failed != !ok {
            log::warn!("fan PWM write {}", if ok { "recovered" } else { "FAILED" });
        }
        self.fan_write_failed = !ok;
    }

    pub fn level(&self) -> Level {
        let mut level = self.temp_level;
        if self.sensor_failures >= self.safety.max_sensor_failures {
            level = level.max(Level::SensorFault);
        }
        if self.fan_write_failed || self.stall_ticks >= STALL_TICKS {
            level = level.max(Level::FanFault);
        }
        level
    }

    pub fn status(&self) -> Status {
        Status {
            mode: if self.manual.is_some() {
                Mode::Manual
            } else {
                Mode::Auto
            },
            manual_until: self.manual.map(|m| m.until),
            duty_percent: self.duty,
            max_temp: self.max_temp,
            smoothed_temp: self.smoothed,
            zones: self.zones.clone(),
            rpm: self.rpm,
            level: self.level(),
            uptime_secs: self.started.elapsed().as_secs(),
        }
    }

    pub fn handle(&mut self, req: Request, now: u64) -> Response {
        match req {
            Request::Status => Response::Status(self.status()),
            Request::Auto => {
                self.manual = None;
                Response::Ok
            }
            Request::SetManual { percent, for_secs } => {
                if !(0.0..=100.0).contains(&percent) {
                    return Response::Error("percent must be within 0..=100".into());
                }
                if for_secs.is_some_and(|s| s == 0 || s > MAX_MANUAL_SECS) {
                    return Response::Error(format!(
                        "duration must be 1..={MAX_MANUAL_SECS} seconds"
                    ));
                }
                self.manual = Some(Manual {
                    percent,
                    until: now + for_secs.unwrap_or(self.safety.default_manual_sec),
                });
                if self.level() != Level::Normal {
                    return Response::Error(format!(
                        "override stored, but ignored while the board is {}",
                        self.level().describe()
                    ));
                }
                Response::Ok
            }
            Request::History {
                minutes,
                max_points,
            } => {
                let since = now.saturating_sub(minutes as u64 * 60);
                let recent: Vec<&Sample> = self.history.iter().filter(|s| s.ts >= since).collect();
                let max_points = max_points.clamp(1, 2000);
                let stride = recent.len().div_ceil(max_points).max(1);
                Response::History(recent.into_iter().step_by(stride).cloned().collect())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use fancore::CurveConfig;

    fn ctl() -> Controller {
        Controller::new(
            SafetyConfig::default(),
            Curve::new(CurveConfig::default()),
            1.0,
            100,
        )
    }

    fn at(t: f32) -> Result<Vec<ZoneReading>> {
        Ok(vec![ZoneReading {
            name: "soc".into(),
            celsius: t,
        }])
    }

    #[test]
    fn follows_curve_and_forces_full_when_warm() {
        let mut c = ctl();
        assert_eq!(c.tick(at(55.0), None, 0), 45.0);
        assert_eq!(c.tick(at(71.0), None, 1), 100.0);
        assert_eq!(c.level(), Level::Warm);
        // 69 °C is inside the level hysteresis: still Warm.
        c.tick(at(69.0), None, 2);
        assert_eq!(c.level(), Level::Warm);
        c.tick(at(67.0), None, 3);
        assert_eq!(c.level(), Level::Normal);
    }

    #[test]
    fn manual_override_and_expiry() {
        let mut c = ctl();
        assert_eq!(
            c.handle(
                Request::SetManual {
                    percent: 80.0,
                    for_secs: Some(10)
                },
                100
            ),
            Response::Ok
        );
        assert_eq!(c.tick(at(45.0), None, 105), 80.0);
        // Expired: back on the curve (ramping down from 80).
        assert_eq!(c.tick(at(45.0), None, 111), 75.0);
        assert!(
            matches!(c.handle(Request::Status, 111), Response::Status(s) if s.mode == Mode::Auto)
        );
    }

    #[test]
    fn manual_ignored_when_hot() {
        let mut c = ctl();
        c.handle(
            Request::SetManual {
                percent: 0.0,
                for_secs: None,
            },
            0,
        );
        assert_eq!(c.tick(at(80.0), None, 1), 100.0);
        assert_eq!(c.level(), Level::Hot);
        assert!(matches!(
            c.handle(
                Request::SetManual {
                    percent: 0.0,
                    for_secs: None
                },
                2
            ),
            Response::Error(_)
        ));
    }

    #[test]
    fn sensor_failures_hold_then_force_full() {
        let mut c = ctl();
        c.tick(at(55.0), None, 0);
        assert_eq!(
            c.tick(Err(anyhow!("x")), None, 1),
            45.0,
            "one failure holds speed"
        );
        c.tick(Err(anyhow!("x")), None, 2);
        assert_eq!(c.tick(Err(anyhow!("x")), None, 3), 100.0);
        assert_eq!(c.level(), Level::SensorFault);
        c.tick(at(55.0), None, 4);
        assert_eq!(c.level(), Level::Normal);
    }

    #[test]
    fn stall_and_write_failures_are_faults() {
        let mut c = ctl();
        for i in 0..4 {
            c.tick(at(65.0), Some(0.0), i);
        }
        assert_eq!(c.level(), Level::FanFault);
        c.tick(at(65.0), Some(3000.0), 5);
        assert_eq!(c.level(), Level::Normal);
        c.fan_write_result(false);
        assert_eq!(c.level(), Level::FanFault);
    }

    #[test]
    fn rejects_bad_requests_and_thins_history() {
        let mut c = ctl();
        assert!(matches!(
            c.handle(
                Request::SetManual {
                    percent: 150.0,
                    for_secs: None
                },
                0
            ),
            Response::Error(_)
        ));
        for i in 0..50 {
            c.tick(at(50.0), None, i);
        }
        match c.handle(
            Request::History {
                minutes: 60,
                max_points: 10,
            },
            50,
        ) {
            Response::History(h) => assert!(h.len() <= 10 && h.len() >= 9),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn override_without_duration_expires() {
        let mut c = ctl();
        c.handle(Request::SetManual { percent: 30.0, for_secs: None }, 0);
        assert_eq!(c.tick(at(45.0), None, c.safety.default_manual_sec - 1), 30.0);
        c.tick(at(45.0), None, c.safety.default_manual_sec);
        assert!(matches!(c.handle(Request::Status, 0), Response::Status(s) if s.mode == Mode::Auto));
    }
}
