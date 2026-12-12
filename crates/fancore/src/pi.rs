//! Target-temperature PI controller.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PiConfig {
    /// Temperature to hold (°C), compared with the smoothed maximum.
    pub target: f32,
    /// Output range (%).
    pub min: f32,
    pub max: f32,
    /// Above this temperature the output may go up to 100 %, until it drops
    /// below `escape_release`. Set both or neither.
    #[serde(default)]
    pub escape_above: Option<f32>,
    #[serde(default)]
    pub escape_release: Option<f32>,
    /// Proportional gain (% per °C).
    pub kp: f32,
    /// Integral gain (% per °C·s).
    pub ki: f32,
    /// No integration while |error| is below this (°C), so the sensor's
    /// quantisation does not make the output hunt.
    #[serde(default = "default_deadband")]
    pub deadband: f32,
    /// Maximum decrease per tick (percentage points). Unset = unlimited.
    /// Increases are never limited.
    #[serde(default)]
    pub max_step_down: Option<f32>,
}

fn default_deadband() -> f32 {
    0.5
}

impl PiConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(30.0..=85.0).contains(&self.target) {
            return Err("target must be within 30..=85 °C".into());
        }
        if !(0.0 <= self.min && self.min <= self.max && self.max <= 100.0) {
            return Err("need 0 <= min <= max <= 100".into());
        }
        match (self.escape_above, self.escape_release) {
            (None, None) => {}
            (Some(above), Some(release)) if release < above => {}
            (Some(_), Some(_)) => return Err("need escape_release < escape_above".into()),
            _ => return Err("set both escape_above and escape_release, or neither".into()),
        }
        if self.kp < 0.0 || self.ki < 0.0 || self.deadband < 0.0 {
            return Err("kp, ki and deadband must be >= 0".into());
        }
        if self.max_step_down.is_some_and(|s| s <= 0.0) {
            return Err("max_step_down must be > 0".into());
        }
        Ok(())
    }
}

/// Stateful controller built from a [`PiConfig`].
pub struct Pi {
    cfg: PiConfig,
    integral: f32,
    last: f32,
    escaped: bool,
}

impl Pi {
    /// Starts at 100 %; call [`Pi::bump`] before the first update to start elsewhere.
    pub fn new(cfg: PiConfig) -> Self {
        Self {
            integral: 100.0,
            last: 100.0,
            escaped: false,
            cfg,
        }
    }

    pub fn config(&self) -> &PiConfig {
        &self.cfg
    }

    fn range(&self) -> (f32, f32) {
        let max = if self.escaped { 100.0 } else { self.cfg.max };
        (self.cfg.min, max)
    }

    /// Bumpless transfer: continue from `current` % at temperature `t`
    /// instead of jumping to wherever the integral was left.
    pub fn bump(&mut self, current: f32, t: f32) {
        self.update_escape(t);
        let (lo, hi) = self.range();
        let p = self.cfg.kp * (t - self.cfg.target);
        self.integral = (current - p).clamp(lo - p, hi - p);
        self.last = current;
    }

    fn update_escape(&mut self, t: f32) {
        if let (Some(above), Some(release)) = (self.cfg.escape_above, self.cfg.escape_release) {
            if !self.escaped && t > above {
                log::info!("{t:.1} °C: above {above} °C, fan cap lifted to 100 %");
                self.escaped = true;
            } else if self.escaped && t < release {
                log::info!(
                    "{t:.1} °C: below {release} °C, fan cap back to {} %",
                    self.cfg.max
                );
                self.escaped = false;
            }
        }
    }

    /// Next fan power for smoothed temperature `t`, `dt` seconds after the last call.
    pub fn update(&mut self, t: f32, dt: f32) -> f32 {
        self.update_escape(t);
        let (lo, hi) = self.range();
        let e = t - self.cfg.target;
        let p = self.cfg.kp * e;
        if e.abs() >= self.cfg.deadband {
            self.integral += self.cfg.ki * e * dt;
        }
        // Anti-windup: keep the integral where it can still move the output.
        self.integral = self.integral.clamp(lo - p, hi - p);
        let mut out = (p + self.integral).clamp(lo, hi);
        if let Some(step) = self.cfg.max_step_down {
            out = out.max(self.last - step);
        }
        self.last = out;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> PiConfig {
        PiConfig {
            target: 65.0,
            min: 20.0,
            max: 60.0,
            escape_above: Some(72.0),
            escape_release: Some(70.0),
            kp: 1.5,
            ki: 0.011,
            deadband: 0.5,
            max_step_down: None,
        }
    }

    #[test]
    fn bump_continues_from_current_power() {
        let mut pi = Pi::new(cfg());
        pi.bump(45.0, 63.0);
        // Two degrees below target: integrates down a little.
        let out = pi.update(63.0, 2.0);
        assert!(out < 45.0 && out > 44.9, "{out}");
        // Inside the dead band nothing integrates; only the proportional part moves.
        pi.bump(45.0, 65.0);
        assert!((pi.update(65.0, 2.0) - 45.0).abs() < 1e-4);
        assert!((pi.update(65.4, 2.0) - 45.6).abs() < 1e-4);
    }

    #[test]
    fn integrates_towards_target_and_clamps() {
        let mut pi = Pi::new(cfg());
        pi.bump(30.0, 66.0);
        let a = pi.update(66.0, 2.0);
        let b = pi.update(66.0, 2.0);
        assert!(b > a, "hotter than target: output keeps rising");
        for _ in 0..10_000 {
            pi.update(68.0, 2.0);
        }
        assert_eq!(pi.update(68.0, 2.0), 60.0, "capped at max");
        // Wound up against the cap? One tick cooler must already lower it.
        assert!(pi.update(64.0, 2.0) < 60.0);
    }

    #[test]
    fn escape_lifts_the_cap_with_hysteresis() {
        let mut pi = Pi::new(cfg());
        pi.bump(60.0, 68.0);
        assert_eq!(pi.update(71.0, 2.0), 60.0);
        assert!(pi.update(73.0, 2.0) > 60.0);
        assert!(pi.update(71.0, 2.0) > 60.0, "still escaped above release");
        assert!(pi.update(69.0, 2.0) <= 60.0);
    }

    #[test]
    fn ramps_down_slowly() {
        let mut pi = Pi::new(PiConfig {
            max_step_down: Some(3.0),
            ..cfg()
        });
        pi.bump(100.0, 40.0);
        assert_eq!(pi.update(40.0, 2.0), 97.0);
        assert_eq!(pi.update(40.0, 2.0), 94.0);
    }

    #[test]
    fn validation() {
        assert!(cfg().validate().is_ok());
        for bad in [
            PiConfig {
                target: 90.0,
                ..cfg()
            },
            PiConfig { min: 70.0, ..cfg() },
            PiConfig {
                escape_release: Some(75.0),
                ..cfg()
            },
            PiConfig {
                escape_release: None,
                ..cfg()
            },
            PiConfig {
                max_step_down: Some(0.0),
                ..cfg()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}
