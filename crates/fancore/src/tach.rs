//! Fan speed feedback from the tachometer wire.
//!
//! The tach output is open-drain and pulls the line low a fixed number of
//! times per revolution (2 for Noctua). The line needs a pull-up to 3.3 V,
//! either from a device-tree overlay or an external resistor.

use anyhow::Result;

pub trait Tach: Send {
    /// Measure the speed. `Ok(None)` means "no sensor configured".
    /// This call may block for the measurement window.
    fn rpm(&mut self) -> Result<Option<f32>>;
}

/// Used when no tach wire is connected.
pub struct NoTach;

impl Tach for NoTach {
    fn rpm(&mut self) -> Result<Option<f32>> {
        Ok(None)
    }
}

/// Convert a pulse count over `window_secs` into RPM.
pub fn pulses_to_rpm(pulses: u32, window_secs: f32, pulses_per_rev: u32) -> f32 {
    if window_secs <= 0.0 || pulses_per_rev == 0 {
        return 0.0;
    }
    pulses as f32 / pulses_per_rev as f32 / window_secs * 60.0
}

#[cfg(feature = "tach")]
pub use gpio::GpioTach;

#[cfg(feature = "tach")]
mod gpio {
    use super::*;
    use anyhow::Context;
    use gpiocdev::line::EdgeDetection;
    use gpiocdev::Request;
    use std::time::{Duration, Instant};

    pub struct GpioTach {
        req: Request,
        pulses_per_rev: u32,
        window: Duration,
    }

    impl GpioTach {
        /// `chip` is e.g. `/dev/gpiochip1`, `line` the offset within it
        /// (header pin 13 = GPIO1_A7 = gpiochip1 line 7).
        pub fn open(chip: &str, line: u32, pulses_per_rev: u32, window: Duration) -> Result<Self> {
            let req = Request::builder()
                .on_chip(chip)
                .with_consumer("fand-tach")
                .with_line(line)
                .as_input()
                .with_edge_detection(EdgeDetection::FallingEdge)
                .request()
                .with_context(|| format!("requesting {chip} line {line}"))?;
            Ok(Self {
                req,
                pulses_per_rev,
                window,
            })
        }
    }

    impl Tach for GpioTach {
        fn rpm(&mut self) -> Result<Option<f32>> {
            // Drop events queued since the last measurement.
            while self.req.has_edge_event()? {
                self.req.read_edge_event()?;
            }
            let start = Instant::now();
            let deadline = start + self.window;
            let mut pulses = 0u32;
            loop {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                if self.req.wait_edge_event(deadline - now)? {
                    self.req.read_edge_event()?;
                    pulses += 1;
                }
            }
            let secs = start.elapsed().as_secs_f32();
            Ok(Some(pulses_to_rpm(pulses, secs, self.pulses_per_rev)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpm_math() {
        // Noctua: 2 pulses per revolution; 100 pulses in 1 s = 3000 RPM
        assert_eq!(pulses_to_rpm(100, 1.0, 2), 3000.0);
        assert_eq!(pulses_to_rpm(0, 1.0, 2), 0.0);
        assert_eq!(pulses_to_rpm(10, 0.0, 2), 0.0);
    }
}
