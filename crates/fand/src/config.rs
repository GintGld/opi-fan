use anyhow::{bail, Context, Result};
use fancore::{CurveConfig, PwmConfig};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Unix socket for fanctl and the Telegram bot.
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    /// Group allowed to use the socket (mode 0660). Unset = root only.
    #[serde(default)]
    pub socket_group: Option<String>,
    /// Append one CSV line every `csv_every_secs`. Unset = no file log.
    #[serde(default)]
    pub csv_log: Option<PathBuf>,
    #[serde(default = "default_csv_every")]
    pub csv_every_secs: u64,
    /// Control loop period.
    #[serde(default = "default_interval")]
    pub interval_ms: u64,
    /// Smoothing for the curve input (0 < alpha <= 1; 1 = no smoothing).
    #[serde(default = "default_alpha")]
    pub ema_alpha: f32,
    /// How much history `fanctl history` / the bot can see (kept in RAM).
    #[serde(default = "default_history_hours")]
    pub history_hours: u32,
    /// Thermal zone names to use. Empty = all zones.
    #[serde(default)]
    pub zones: Vec<String>,
    #[serde(default)]
    pub pwm: PwmConfig,
    /// Tachometer input. Leave out until the tach wire works.
    #[serde(default)]
    pub tach: Option<TachConfig>,
    #[serde(default)]
    pub curve: CurveConfig,
    #[serde(default)]
    pub safety: SafetyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TachConfig {
    pub chip: String,
    pub line: u32,
    #[serde(default = "default_ppr")]
    pub pulses_per_rev: u32,
    #[serde(default = "default_window")]
    pub window_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetyConfig {
    /// Expiry for overrides requested without a duration, so a forgotten
    /// override cannot hold the fan at a low speed forever.
    pub default_manual_sec: u64,
    /// At or above this, the fan runs at 100 % and manual overrides are ignored.
    pub force_full_at: f32,
    /// Alert levels (the bot notifies you when these are crossed).
    pub hot_at: f32,
    pub critical_at: f32,
    /// A level is left only after cooling this far below its threshold.
    pub level_hysteresis: f32,
    /// Consecutive failed sensor reads before declaring a sensor fault.
    pub max_sensor_failures: u32,
    /// With the tach enabled: below this RPM at `stall_min_duty` or more, the fan is considered stopped.
    pub stall_rpm: f32,
    pub stall_min_duty: f32,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            default_manual_sec: 2 * 3600,
            force_full_at: 70.0,
            hot_at: 75.0,
            critical_at: 85.0,
            level_hysteresis: 2.0,
            max_sensor_failures: 3,
            stall_rpm: 200.0,
            stall_min_duty: 30.0,
        }
    }
}

fn default_socket() -> PathBuf {
    PathBuf::from(fancore::proto::DEFAULT_SOCKET)
}
fn default_csv_every() -> u64 {
    60
}
fn default_interval() -> u64 {
    2000
}
fn default_alpha() -> f32 {
    0.3
}
fn default_history_hours() -> u32 {
    24
}
fn default_ppr() -> u32 {
    2
}
fn default_window() -> u64 {
    1000
}

impl Default for Config {
    fn default() -> Self {
        // An empty TOML document gives every field its default.
        toml::from_str("").expect("defaults deserialize")
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if let Err(e) = self.curve.validate() {
            bail!("[curve] {e}");
        }
        let s = &self.safety;
        if !(s.force_full_at <= s.hot_at && s.hot_at <= s.critical_at) {
            bail!("[safety] need force_full_at <= hot_at <= critical_at");
        }
        if !(self.ema_alpha > 0.0 && self.ema_alpha <= 1.0) {
            bail!("ema_alpha must be in (0, 1]");
        }
        if self.interval_ms < 200 {
            bail!("interval_ms must be at least 200");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        Config::default().validate().unwrap();
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../deploy/fand.toml");
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.pwm.chip, "febf0020.pwm");
    }
}
