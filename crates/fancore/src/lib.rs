//! Hardware layer for the Orange Pi 5 Plus fan project.
//!
//! Everything that touches hardware sits behind a small trait
//! ([`TempSource`], [`FanActuator`], [`Tach`]) so the daemon logic can be
//! tested on a laptop with the implementations in [`mock`].

pub mod curve;
pub mod logging;
pub mod mock;
pub mod pi;
pub mod policy;
pub mod proto;
pub mod pwm;
pub mod tach;
pub mod thermal;

pub use curve::{Curve, CurveConfig};
pub use pi::{Pi, PiConfig};
pub use policy::{Policy, PolicyConfig};
pub use pwm::{FanActuator, PwmConfig, SysfsPwmFan};
pub use tach::{NoTach, Tach};
pub use thermal::{SysfsThermal, TempSource, ZoneReading};

/// Seconds since the Unix epoch.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
