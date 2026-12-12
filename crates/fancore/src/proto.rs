//! Protocol between `fand` and its clients (`fanctl`, the Telegram bot).
//!
//! One JSON request per line over a Unix socket, answered by one JSON line.
//! Only these fixed commands exist, so a compromised client can change fan
//! speed but cannot do anything else as root.

use crate::ZoneReading;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_SOCKET: &str = "/run/fand/fand.sock";

/// Longest manual override a client may request.
pub const MAX_MANUAL_SECS: u64 = 24 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// Hold a fixed fan power. `for_secs: None` = fand's default (2 h).
    SetManual {
        percent: f32,
        for_secs: Option<u64>,
    },
    Auto,
    /// Use this policy (quiet, cool, ...) for `for_secs`, or with `None` until
    /// the schedule next changes (without a schedule: until changed again).
    SetPolicy {
        name: String,
        for_secs: Option<u64>,
    },
    /// Forget the policy chosen with `SetPolicy`: back to the schedule or the default.
    ClearPolicy,
    /// Recent samples, oldest first, at most `max_points` (evenly thinned).
    History {
        minutes: u32,
        max_points: usize,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Auto,
    Manual,
}

/// Why the active policy is active.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PolicySource {
    /// Chosen with `SetPolicy`.
    Manual,
    Schedule,
    Default,
}

/// Ordered from harmless to worst, so levels can be compared with `>`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Normal,
    /// Fan forced to 100 %, manual overrides ignored.
    Warm,
    Hot,
    Critical,
    /// Temperatures cannot be read; fan forced to 100 %.
    SensorFault,
    /// Writing the PWM failed, or the tach reports a stopped fan.
    FanFault,
}

impl Level {
    pub fn describe(self) -> &'static str {
        match self {
            Level::Normal => "normal",
            Level::Warm => "warm: fan forced to 100 %",
            Level::Hot => "HOT",
            Level::Critical => "CRITICAL",
            Level::SensorFault => "temperature sensors unreadable, fan forced to 100 %",
            Level::FanFault => "fan fault (PWM write failed or fan not spinning)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Status {
    pub mode: Mode,
    /// Unix time at which a manual override expires.
    pub manual_until: Option<u64>,
    /// Policy in charge when no override or safety level applies.
    pub policy: String,
    pub policy_source: PolicySource,
    /// Unix time at which the policy may change (end of a hand-chosen
    /// duration, or the next schedule change). None = until changed.
    pub policy_until: Option<u64>,
    /// The policy's target temperature (PI policies only).
    pub target: Option<f32>,
    pub duty_percent: f32,
    pub max_temp: Option<f32>,
    pub smoothed_temp: Option<f32>,
    pub zones: Vec<ZoneReading>,
    pub rpm: Option<f32>,
    pub level: Level,
    pub uptime_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sample {
    pub ts: u64,
    pub max_temp: f32,
    pub duty: f32,
    pub rpm: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Status(Status),
    History(Vec<Sample>),
    Error(String),
}

/// Blocking client: send one request and wait for the answer.
pub fn call(socket: &Path, req: &Request) -> Result<Response> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("connecting to {} (is fand running?)", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    let mut reader = BufReader::new(stream);
    let mut answer = String::new();
    reader.read_line(&mut answer)?;
    if answer.is_empty() {
        bail!("fand closed the connection without answering");
    }
    Ok(serde_json::from_str(&answer)?)
}

/// Unicode sparkline scaled to the data's own range.
pub fn sparkline(values: &[f32]) -> String {
    let (lo, hi) = values
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &v| {
            (lo.min(v), hi.max(v))
        });
    sparkline_range(values, lo, hi)
}

/// Unicode sparkline on a fixed scale (e.g. 0–100 % for fan power).
pub fn sparkline_range(values: &[f32], lo: f32, hi: f32) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    values
        .iter()
        .map(|&v| {
            if hi - lo < 1e-6 {
                BARS[3]
            } else {
                BARS[(((v - lo) / (hi - lo)).clamp(0.0, 1.0) * 7.0).round() as usize]
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape_is_stable() {
        let r = Request::SetManual {
            percent: 40.0,
            for_secs: Some(600),
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"cmd":"set_manual","percent":40.0,"for_secs":600}"#
        );
        let p = Request::SetPolicy {
            name: "cool".into(),
            for_secs: None,
        };
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"cmd":"set_policy","name":"cool","for_secs":null}"#
        );
        let back: Request = serde_json::from_str(r#"{"cmd":"status"}"#).unwrap();
        assert_eq!(back, Request::Status);
        let e = serde_json::to_string(&Response::Error("x".into())).unwrap();
        assert_eq!(e, r#"{"type":"error","data":"x"}"#);
    }

    #[test]
    fn levels_are_ordered() {
        assert!(Level::Critical > Level::Hot && Level::Hot > Level::Normal);
    }

    #[test]
    fn sparkline_works() {
        assert_eq!(sparkline(&[0.0, 7.0]), "▁█");
        assert_eq!(sparkline(&[5.0, 5.0]).chars().count(), 2);
        assert_eq!(sparkline(&[]), "");
    }
}
