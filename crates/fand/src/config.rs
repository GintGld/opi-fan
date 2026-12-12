use crate::schedule::Schedule;
use anyhow::{bail, Context, Result};
use fancore::{CurveConfig, PiConfig, PolicyConfig, PwmConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    /// Smoothing for the policy input (0 < alpha <= 1; 1 = no smoothing).
    /// 0.1 at 2 s (~20 s time constant) keeps short load bursts from
    /// spinning the fan up; safety levels use the raw maximum.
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
    /// Policy used when no schedule entry applies and none was chosen by hand.
    #[serde(default = "default_policy")]
    pub default_policy: String,
    /// Named control policies (`[policy.quiet]`, ...).
    #[serde(default = "default_policies")]
    pub policy: BTreeMap<String, PolicyConfig>,
    /// Optional time-of-day schedule. Unset = policies change only by hand.
    #[serde(default)]
    pub schedule: Option<Schedule>,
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
            force_full_at: 75.0,
            hot_at: 80.0,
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
    0.1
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
fn default_policy() -> String {
    "quiet".into()
}
fn default_policies() -> BTreeMap<String, PolicyConfig> {
    let quiet = PiConfig {
        target: 65.0,
        min: 20.0,
        max: 60.0,
        escape_above: Some(72.0),
        escape_release: Some(70.0),
        kp: 1.5,
        ki: 0.011,
        deadband: 0.5,
        max_step_down: Some(3.0),
    };
    let cool = PiConfig {
        target: 58.0,
        min: 30.0,
        max: 100.0,
        escape_above: None,
        escape_release: None,
        kp: 4.0,
        ki: 0.03,
        deadband: 0.5,
        max_step_down: None,
    };
    let curve = CurveConfig {
        points: vec![(45.0, 20.0), (55.0, 35.0), (65.0, 60.0), (72.0, 100.0)],
        hysteresis: 3.0,
        min_running: 20.0,
        max_step_down: 5.0,
    };
    BTreeMap::from([
        ("quiet".into(), PolicyConfig::Pi(quiet)),
        ("cool".into(), PolicyConfig::Pi(cool)),
        ("curve".into(), PolicyConfig::Curve(curve)),
    ])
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
        for (name, p) in &self.policy {
            if let Err(e) = p.validate() {
                bail!("[policy.{name}] {e}");
            }
        }
        if !self.policy.contains_key(&self.default_policy) {
            bail!(
                "default_policy {:?} is not defined in [policy]",
                self.default_policy
            );
        }
        if let Some(Err(e)) = self.schedule.as_ref().map(|s| s.validate(&self.policy)) {
            bail!("[schedule] {e}");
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
        assert_eq!(cfg.default_policy, "quiet");
        assert!(cfg.schedule.is_some());
        // The example spells out the built-in policies.
        let defaults = Config::default().policy;
        assert_eq!(
            format!("{:?}", cfg.policy),
            format!("{defaults:?}"),
            "deploy/fand.toml and default_policies() differ"
        );
    }

    #[test]
    fn rejects_bad_policy_setups() {
        let bad = |toml: &str| toml::from_str::<Config>(toml).unwrap().validate().is_err();
        assert!(bad(r#"default_policy = "loud""#));
        assert!(bad(r#"
            [policy.p]
            kind = "pi"
            target = 65.0
            min = 70.0
            max = 60.0
            kp = 1.0
            ki = 0.01
            "#));
        assert!(bad(r#"
            [schedule]
            entries = [{ from = "23:00", to = "08:00", policy = "loud" }]
            "#));
        assert!(toml::from_str::<Config>("[policy.p]\nkind = \"pid\"").is_err());
        assert!(toml::from_str::<Config>("[curve]\npoints = [[40, 0]]").is_err());
    }
}
