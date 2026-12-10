//! Temperature readings from `/sys/class/thermal/thermal_zone*`.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// One thermal zone reading, e.g. `bigcore0-thermal` at 48.3 °C.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneReading {
    pub name: String,
    pub celsius: f32,
}

pub trait TempSource: Send {
    /// Read all zones. Returns an error only if *no* zone could be read;
    /// individual zone failures are logged and skipped.
    fn read(&mut self) -> Result<Vec<ZoneReading>>;
}

/// Highest temperature among the readings.
pub fn max_celsius(readings: &[ZoneReading]) -> Option<f32> {
    readings.iter().map(|r| r.celsius).reduce(f32::max)
}

/// Plausible range for a SoC sensor. Values outside it are treated as a
/// broken reading rather than a real temperature.
const PLAUSIBLE: std::ops::RangeInclusive<f32> = -40.0..=150.0;

pub struct SysfsThermal {
    zones: Vec<(String, PathBuf)>,
}

impl SysfsThermal {
    /// Find every `thermal_zoneN` under `root` (normally `/sys/class/thermal`).
    pub fn discover(root: &Path) -> Result<Self> {
        let mut zones = Vec::new();
        for entry in fs::read_dir(root).with_context(|| format!("reading {}", root.display()))? {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(idx) = file_name
                .to_str()
                .and_then(|n| n.strip_prefix("thermal_zone"))
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let dir = entry.path();
            let name = fs::read_to_string(dir.join("type"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| format!("zone{idx}"));
            zones.push((idx, name, dir.join("temp")));
        }
        if zones.is_empty() {
            bail!("no thermal zones found under {}", root.display());
        }
        zones.sort_by_key(|(idx, _, _)| *idx);
        Ok(Self {
            zones: zones.into_iter().map(|(_, n, p)| (n, p)).collect(),
        })
    }

    /// Keep only zones whose name is in `names` (empty = keep all).
    pub fn filter(mut self, names: &[String]) -> Self {
        if !names.is_empty() {
            self.zones.retain(|(n, _)| names.contains(n));
        }
        self
    }

    pub fn zone_names(&self) -> Vec<&str> {
        self.zones.iter().map(|(n, _)| n.as_str()).collect()
    }
}

fn read_millideg(path: &Path) -> Result<f32> {
    let raw = fs::read_to_string(path)?;
    let milli: i64 = raw
        .trim()
        .parse()
        .with_context(|| format!("bad value {raw:?}"))?;
    let c = milli as f32 / 1000.0;
    if !PLAUSIBLE.contains(&c) {
        bail!("implausible temperature {c} °C");
    }
    Ok(c)
}

impl TempSource for SysfsThermal {
    fn read(&mut self) -> Result<Vec<ZoneReading>> {
        let mut out = Vec::with_capacity(self.zones.len());
        for (name, path) in &self.zones {
            match read_millideg(path) {
                Ok(celsius) => out.push(ZoneReading {
                    name: name.clone(),
                    celsius,
                }),
                Err(e) => log::warn!("thermal zone {name}: {e:#}"),
            }
        }
        if out.is_empty() {
            bail!("no thermal zone could be read");
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(root: &Path, idx: u32, name: &str, temp: &str) {
        let d = root.join(format!("thermal_zone{idx}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("type"), format!("{name}\n")).unwrap();
        fs::write(d.join("temp"), format!("{temp}\n")).unwrap();
    }

    #[test]
    fn reads_and_sorts_zones() {
        let dir = tempfile::tempdir().unwrap();
        zone(dir.path(), 10, "npu-thermal", "41000");
        zone(dir.path(), 0, "soc-thermal", "45500");
        zone(dir.path(), 1, "bigcore0-thermal", "garbage");
        fs::create_dir_all(dir.path().join("cooling_device0")).unwrap();

        let mut t = SysfsThermal::discover(dir.path()).unwrap();
        assert_eq!(
            t.zone_names(),
            ["soc-thermal", "bigcore0-thermal", "npu-thermal"]
        );
        let r = t.read().unwrap();
        assert_eq!(r.len(), 2, "broken zone is skipped");
        assert_eq!(max_celsius(&r), Some(45.5));
    }

    #[test]
    fn all_broken_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        zone(dir.path(), 0, "soc-thermal", "999999");
        assert!(SysfsThermal::discover(dir.path()).unwrap().read().is_err());
    }
}
