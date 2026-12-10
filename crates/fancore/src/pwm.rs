//! Fan speed through the kernel's sysfs PWM interface (`/sys/class/pwm`).
//!
//! On the Orange Pi 5 Plus the fan's blue wire sits on header pin 7
//! (PWM14_M2, controller `febf0020.pwm`). The pwmchip *number* can change
//! between boots, so the chip is selected by its device name by default.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub trait FanActuator: Send {
    /// Set fan power, 0–100 %. Values outside the range are clamped.
    fn set_percent(&mut self, percent: f32) -> Result<()>;
    /// Last value successfully written.
    fn percent(&self) -> f32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Polarity {
    Normal,
    Inversed,
}

impl Polarity {
    fn as_sysfs(self) -> &'static str {
        match self {
            Polarity::Normal => "normal",
            Polarity::Inversed => "inversed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PwmConfig {
    /// Normally `/sys/class/pwm`.
    #[serde(default = "default_sysfs_root")]
    pub sysfs_root: PathBuf,
    /// Either a chip directory name (`pwmchip1`) or a substring of the device
    /// it links to (`febf0020.pwm`). The device name is stable across boots.
    #[serde(default = "default_chip")]
    pub chip: String,
    #[serde(default)]
    pub channel: u32,
    /// 40 000 ns = 25 kHz, the standard for 4-pin PWM fans.
    #[serde(default = "default_period")]
    pub period_ns: u64,
    /// Polarity that makes a higher duty cycle spin the fan faster.
    #[serde(default = "default_polarity")]
    pub polarity: Polarity,
}

fn default_sysfs_root() -> PathBuf {
    PathBuf::from("/sys/class/pwm")
}
fn default_chip() -> String {
    "febf0020.pwm".into()
}
fn default_period() -> u64 {
    40_000
}
fn default_polarity() -> Polarity {
    Polarity::Normal
}

impl Default for PwmConfig {
    fn default() -> Self {
        Self {
            sysfs_root: default_sysfs_root(),
            chip: default_chip(),
            channel: 0,
            period_ns: default_period(),
            polarity: default_polarity(),
        }
    }
}

pub struct SysfsPwmFan {
    channel_dir: PathBuf,
    period_ns: u64,
    /// The kernel refused the requested polarity, so it is emulated by
    /// writing `period - duty` instead.
    software_invert: bool,
    percent: f32,
}

/// Locate the pwmchip directory for `selector`.
pub fn resolve_chip(root: &Path, selector: &str) -> Result<PathBuf> {
    if selector.starts_with("pwmchip") {
        let p = root.join(selector);
        if p.exists() {
            return Ok(p);
        }
        bail!("{} does not exist", p.display());
    }
    for entry in fs::read_dir(root).with_context(|| format!("reading {}", root.display()))? {
        let entry = entry?;
        let path = entry.path();
        // Each pwmchipN is a symlink like ../../devices/platform/febf0020.pwm/pwm/pwmchip1
        let target = fs::read_link(&path).unwrap_or_else(|_| path.clone());
        if target.to_string_lossy().contains(selector) {
            return Ok(path);
        }
    }
    bail!(
        "no pwmchip under {} matches {selector:?}; is the PWM overlay enabled?",
        root.display()
    )
}

fn write(path: &Path, value: impl AsRef<str>) -> Result<()> {
    fs::write(path, value.as_ref())
        .with_context(|| format!("writing {:?} to {}", value.as_ref(), path.display()))
}

impl SysfsPwmFan {
    /// Export and configure the channel. The fan is left running at
    /// `initial_percent` so that it is never stopped by a restart.
    pub fn open(cfg: &PwmConfig, initial_percent: f32) -> Result<Self> {
        let chip_dir = resolve_chip(&cfg.sysfs_root, &cfg.chip)?;
        let channel_dir = chip_dir.join(format!("pwm{}", cfg.channel));

        if !channel_dir.exists() {
            write(&chip_dir.join("export"), cfg.channel.to_string())?;
            // udev may need a moment to create the directory and its files.
            let deadline = Instant::now() + Duration::from_secs(2);
            while !channel_dir.join("duty_cycle").exists() {
                if Instant::now() > deadline {
                    bail!("{} did not appear after export", channel_dir.display());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        // Order matters: polarity can only change while disabled, and the
        // period cannot be set below the current duty cycle.
        write(&channel_dir.join("enable"), "0")?;
        let _ = fs::write(channel_dir.join("duty_cycle"), "0");
        write(&channel_dir.join("period"), cfg.period_ns.to_string())?;

        let pol_path = channel_dir.join("polarity");
        let _ = fs::write(&pol_path, cfg.polarity.as_sysfs());
        let actual = fs::read_to_string(&pol_path).unwrap_or_default();
        let software_invert = actual.trim() != cfg.polarity.as_sysfs();
        if software_invert {
            log::warn!(
                "kernel kept polarity {:?} instead of {:?}; inverting duty in software",
                actual.trim(),
                cfg.polarity.as_sysfs()
            );
        }

        let mut fan = Self {
            channel_dir,
            period_ns: cfg.period_ns,
            software_invert,
            percent: 0.0,
        };
        fan.write_duty(initial_percent)?;
        write(&fan.channel_dir.join("enable"), "1")?;
        log::info!(
            "PWM fan ready at {} (period {} ns{})",
            fan.channel_dir.display(),
            cfg.period_ns,
            if software_invert {
                ", software-inverted"
            } else {
                ""
            }
        );
        Ok(fan)
    }

    fn write_duty(&mut self, percent: f32) -> Result<()> {
        let percent = if percent.is_finite() {
            percent.clamp(0.0, 100.0)
        } else {
            100.0
        };
        let mut duty = (self.period_ns as f64 * percent as f64 / 100.0).round() as u64;
        if self.software_invert {
            duty = self.period_ns - duty;
        }
        write(&self.channel_dir.join("duty_cycle"), duty.to_string())?;
        self.percent = percent;
        Ok(())
    }
}

impl FanActuator for SysfsPwmFan {
    fn set_percent(&mut self, percent: f32) -> Result<()> {
        self.write_duty(percent)
    }
    fn percent(&self) -> f32 {
        self.percent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake /sys/class/pwm with one chip that links to febf0020.pwm.
    fn fake_sysfs(polarity_sticks: bool) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let dev = dir
            .path()
            .join("devices/platform/febf0020.pwm/pwm/pwmchip1");
        let ch = dev.join("pwm0");
        fs::create_dir_all(&ch).unwrap();
        for f in ["enable", "duty_cycle", "period"] {
            fs::write(ch.join(f), "0").unwrap();
        }
        fs::write(ch.join("polarity"), "inversed").unwrap();
        if !polarity_sticks {
            // Simulate a kernel that rejects polarity changes.
            let mut perms = fs::metadata(ch.join("polarity")).unwrap().permissions();
            perms.set_readonly(true);
            fs::set_permissions(ch.join("polarity"), perms).unwrap();
        }
        let root = dir.path().join("class/pwm");
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&dev, root.join("pwmchip1")).unwrap();
        (dir, root)
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap().trim().to_string()
    }

    #[test]
    fn configures_and_sets_duty() {
        let (_d, root) = fake_sysfs(true);
        let cfg = PwmConfig {
            sysfs_root: root.clone(),
            ..Default::default()
        };
        let mut fan = SysfsPwmFan::open(&cfg, 100.0).unwrap();
        let ch = root.join("pwmchip1/pwm0");
        assert_eq!(read(&ch.join("polarity")), "normal");
        assert_eq!(read(&ch.join("period")), "40000");
        assert_eq!(read(&ch.join("duty_cycle")), "40000");
        assert_eq!(read(&ch.join("enable")), "1");

        fan.set_percent(25.0).unwrap();
        assert_eq!(read(&ch.join("duty_cycle")), "10000");
        fan.set_percent(250.0).unwrap();
        assert_eq!(fan.percent(), 100.0);
        fan.set_percent(f32::NAN).unwrap();
        assert_eq!(fan.percent(), 100.0, "NaN fails safe to full speed");
    }

    #[test]
    fn falls_back_to_software_inversion() {
        // Running as root ignores read-only permissions, so skip there.
        if is_root() {
            return;
        }
        let (_d, root) = fake_sysfs(false);
        let cfg = PwmConfig {
            sysfs_root: root.clone(),
            ..Default::default()
        };
        let mut fan = SysfsPwmFan::open(&cfg, 0.0).unwrap();
        fan.set_percent(25.0).unwrap();
        assert_eq!(read(&root.join("pwmchip1/pwm0/duty_cycle")), "30000");
    }

    fn is_root() -> bool {
        fs::read_to_string("/proc/self/status")
            .map(|s| {
                s.lines()
                    .any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(1) == Some("0"))
            })
            .unwrap_or(false)
    }

    #[test]
    fn resolves_by_name_or_number() {
        let (_d, root) = fake_sysfs(true);
        assert!(resolve_chip(&root, "febf0020.pwm").is_ok());
        assert!(resolve_chip(&root, "pwmchip1").is_ok());
        assert!(resolve_chip(&root, "fd8b0030.pwm").is_err());
    }
}
