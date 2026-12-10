//! Temperature → fan power curve with hysteresis and a gentle ramp-down.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveConfig {
    /// `(°C, %)` points, interpolated linearly. Below the first point the
    /// first percentage applies, above the last point the last one.
    pub points: Vec<(f32, f32)>,
    /// The fan only slows down once the temperature has dropped this many
    /// degrees below the point that sped it up. Prevents oscillation.
    #[serde(default = "default_hysteresis")]
    pub hysteresis: f32,
    /// Smallest non-zero power. Requests between 0 and this become this
    /// value, because small fans stall at very low duty cycles.
    #[serde(default = "default_min_running")]
    pub min_running: f32,
    /// Maximum decrease per control tick, in percentage points.
    /// Increases are applied immediately.
    #[serde(default = "default_max_step_down")]
    pub max_step_down: f32,
}

fn default_hysteresis() -> f32 {
    3.0
}
fn default_min_running() -> f32 {
    20.0
}
fn default_max_step_down() -> f32 {
    5.0
}

impl Default for CurveConfig {
    fn default() -> Self {
        Self {
            points: vec![(40.0, 0.0), (50.0, 30.0), (60.0, 60.0), (70.0, 100.0)],
            hysteresis: default_hysteresis(),
            min_running: default_min_running(),
            max_step_down: default_max_step_down(),
        }
    }
}

impl CurveConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.points.is_empty() {
            return Err("curve needs at least one point".into());
        }
        for w in self.points.windows(2) {
            if w[1].0 <= w[0].0 {
                return Err("curve temperatures must be strictly increasing".into());
            }
        }
        if self
            .points
            .iter()
            .any(|&(_, p)| !(0.0..=100.0).contains(&p))
        {
            return Err("curve percentages must be within 0..=100".into());
        }
        if self.hysteresis < 0.0 || self.max_step_down <= 0.0 {
            return Err("hysteresis must be >= 0 and max_step_down > 0".into());
        }
        Ok(())
    }

    /// Raw curve value at temperature `t`, without hysteresis or limits.
    pub fn lookup(&self, t: f32) -> f32 {
        let pts = &self.points;
        if t <= pts[0].0 {
            return pts[0].1;
        }
        for w in pts.windows(2) {
            let ((t0, p0), (t1, p1)) = (w[0], w[1]);
            if t <= t1 {
                return p0 + (p1 - p0) * (t - t0) / (t1 - t0);
            }
        }
        pts[pts.len() - 1].1
    }
}

/// Stateful controller built from a [`CurveConfig`].
pub struct Curve {
    cfg: CurveConfig,
    last: Option<f32>,
}

impl Curve {
    pub fn new(cfg: CurveConfig) -> Self {
        Self { cfg, last: None }
    }

    pub fn config(&self) -> &CurveConfig {
        &self.cfg
    }

    /// Tell the controller what the fan is actually doing (for example after
    /// a manual override), so automatic mode continues smoothly from there.
    pub fn sync(&mut self, percent: f32) {
        self.last = Some(percent);
    }

    /// Next fan power for temperature `t`.
    pub fn update(&mut self, t: f32) -> f32 {
        let rising = self.cfg.lookup(t);
        // `goal`: where the curve wants to be; `next`: this tick's step towards it.
        let (goal, next) = match self.last {
            None => (rising, rising),
            Some(last) if rising >= last => (rising, rising),
            Some(last) => {
                // Only slow down if we would still be below `last` with
                // `hysteresis` degrees of extra heat.
                let falling = self.cfg.lookup(t + self.cfg.hysteresis);
                if falling < last {
                    (falling, falling.max(last - self.cfg.max_step_down))
                } else {
                    (last, last)
                }
            }
        };
        let out = if next < self.cfg.min_running {
            // Below the stall threshold: either switch off (if that is where
            // the curve is heading) or hold the minimum running speed.
            if goal <= 0.0 {
                0.0
            } else {
                self.cfg.min_running
            }
        } else {
            next
        }
        .clamp(0.0, 100.0);
        self.last = Some(out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates() {
        let c = CurveConfig::default();
        assert_eq!(c.lookup(20.0), 0.0);
        assert_eq!(c.lookup(55.0), 45.0);
        assert_eq!(c.lookup(90.0), 100.0);
    }

    #[test]
    fn rises_immediately_and_falls_with_hysteresis() {
        let mut c = Curve::new(CurveConfig {
            max_step_down: 100.0,
            ..Default::default()
        });
        assert_eq!(c.update(60.0), 60.0);
        // 1 °C cooler: inside the hysteresis band, stay put.
        assert_eq!(c.update(59.0), 60.0);
        // 5 °C cooler: lookup(55 + 3) = 54
        assert!((c.update(55.0) - 54.0).abs() < 1e-4);
        // Hotter again: follow the curve up at once.
        assert_eq!(c.update(65.0), 80.0);
    }

    #[test]
    fn ramps_down_slowly_and_respects_min_running() {
        let mut c = Curve::new(CurveConfig::default());
        assert_eq!(c.update(70.0), 100.0);
        assert_eq!(c.update(30.0), 95.0);
        assert_eq!(c.update(30.0), 90.0);
        c.sync(25.0);
        assert_eq!(c.update(30.0), 20.0);
        assert_eq!(
            c.update(30.0),
            0.0,
            "switches off instead of stalling below min_running"
        );
        // Slightly warm: the curve asks for 3 %, which would stall the fan.
        assert_eq!(c.update(41.0), 20.0, "min_running floor");
    }

    #[test]
    fn validation() {
        assert!(CurveConfig::default().validate().is_ok());
        let bad = CurveConfig {
            points: vec![(50.0, 10.0), (40.0, 20.0)],
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}
