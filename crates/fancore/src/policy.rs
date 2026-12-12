//! Control policies: a named choice between the PI controller and the curve.

use crate::{Curve, CurveConfig, Pi, PiConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicyConfig {
    Pi(PiConfig),
    Curve(CurveConfig),
}

impl PolicyConfig {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            PolicyConfig::Pi(c) => c.validate(),
            PolicyConfig::Curve(c) => c.validate(),
        }
    }

    pub fn build(&self) -> Policy {
        match self {
            PolicyConfig::Pi(c) => Policy::Pi(Pi::new(c.clone())),
            PolicyConfig::Curve(c) => Policy::Curve(Curve::new(c.clone())),
        }
    }
}

pub enum Policy {
    Pi(Pi),
    Curve(Curve),
}

impl Policy {
    /// Next fan power for smoothed temperature `t`, `dt` seconds after the last tick.
    pub fn update(&mut self, t: f32, dt: f32) -> f32 {
        match self {
            Policy::Pi(p) => p.update(t, dt),
            Policy::Curve(c) => c.update(t),
        }
    }

    /// Continue smoothly from the fan power `current` at temperature `t`
    /// (after a policy switch, a manual override or a forced 100 %).
    pub fn bump(&mut self, current: f32, t: f32) {
        match self {
            Policy::Pi(p) => p.bump(current, t),
            Policy::Curve(c) => c.sync(current),
        }
    }

    /// The temperature a PI policy aims for.
    pub fn target(&self) -> Option<f32> {
        match self {
            Policy::Pi(p) => Some(p.config().target),
            Policy::Curve(_) => None,
        }
    }
}
