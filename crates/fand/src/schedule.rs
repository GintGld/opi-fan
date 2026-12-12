//! Time-of-day schedule: which policy applies at which local time.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const DAY: u16 = 24 * 60;

/// Minute of the day, written as "HH:MM" in the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TimeOfDay(pub u16);

impl TryFrom<String> for TimeOfDay {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        let bad = || format!("{s:?} is not a time like \"23:00\"");
        let (h, m) = s.split_once(':').ok_or_else(bad)?;
        let (h, m): (u16, u16) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
        if h >= 24 || m >= 60 {
            return Err(bad());
        }
        Ok(TimeOfDay(h * 60 + m))
    }
}

impl From<TimeOfDay> for String {
    fn from(t: TimeOfDay) -> String {
        format!("{:02}:{:02}", t.0 / 60, t.0 % 60)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub from: TimeOfDay,
    /// Exclusive. May be earlier than `from` to wrap past midnight.
    pub to: TimeOfDay,
    pub policy: String,
}

impl Entry {
    fn covers(&self, minute: u16) -> bool {
        let (from, to) = (self.from.0, self.to.0);
        if from < to {
            (from..to).contains(&minute)
        } else {
            minute >= from || minute < to
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub entries: Vec<Entry>,
}

fn default_enabled() -> bool {
    true
}

impl Schedule {
    pub fn validate<T>(&self, policies: &BTreeMap<String, T>) -> Result<(), String> {
        let mut owner: Vec<Option<usize>> = vec![None; DAY as usize];
        for (i, e) in self.entries.iter().enumerate() {
            if !policies.contains_key(&e.policy) {
                return Err(format!("unknown policy {:?}", e.policy));
            }
            if e.from == e.to {
                return Err(format!("entry {} is empty (from = to)", i + 1));
            }
            for m in (0..DAY).filter(|&m| e.covers(m)) {
                if let Some(j) = owner[m as usize].replace(i) {
                    return Err(format!(
                        "entries {} and {} overlap at {}",
                        j + 1,
                        i + 1,
                        String::from(TimeOfDay(m))
                    ));
                }
            }
        }
        Ok(())
    }

    /// The scheduled policy at `minute`, if an entry covers it.
    pub fn at(&self, minute: u16) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.covers(minute % DAY))
            .map(|e| e.policy.as_str())
    }

    /// Minutes from `minute` until the schedule selects a different policy
    /// (`fallback` where no entry applies). None if it never changes.
    pub fn minutes_to_change(&self, minute: u16, fallback: &str) -> Option<u16> {
        let pick = |m: u16| self.at(m).unwrap_or(fallback);
        let now = pick(minute);
        (1..DAY).find(|&k| pick((minute + k) % DAY) != now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sched(entries: &[(&str, &str, &str)]) -> Schedule {
        Schedule {
            enabled: true,
            entries: entries
                .iter()
                .map(|&(f, t, p)| Entry {
                    from: TimeOfDay::try_from(f.to_string()).unwrap(),
                    to: TimeOfDay::try_from(t.to_string()).unwrap(),
                    policy: p.into(),
                })
                .collect(),
        }
    }

    fn policies() -> BTreeMap<String, ()> {
        ["quiet", "cool"].map(|p| (p.to_string(), ())).into()
    }

    #[test]
    fn parses_times() {
        assert_eq!(TimeOfDay::try_from("08:30".to_string()), Ok(TimeOfDay(510)));
        assert_eq!(String::from(TimeOfDay(510)), "08:30");
        for bad in ["24:00", "8", "08:60", "aa:bb", ""] {
            assert!(TimeOfDay::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }

    #[test]
    fn wraps_past_midnight() {
        let s = sched(&[("23:00", "08:00", "quiet"), ("08:00", "23:00", "cool")]);
        s.validate(&policies()).unwrap();
        assert_eq!(s.at(23 * 60), Some("quiet"));
        assert_eq!(s.at(0), Some("quiet"));
        assert_eq!(s.at(7 * 60 + 59), Some("quiet"));
        assert_eq!(s.at(8 * 60), Some("cool"));
        assert_eq!(s.at(22 * 60 + 59), Some("cool"));
        // 23:30 → next change at 08:00.
        assert_eq!(
            s.minutes_to_change(23 * 60 + 30, "quiet"),
            Some(8 * 60 + 30)
        );
    }

    #[test]
    fn gaps_use_the_fallback() {
        let s = sched(&[("23:00", "08:00", "quiet")]);
        assert_eq!(s.at(12 * 60), None);
        assert_eq!(s.minutes_to_change(12 * 60, "cool"), Some(11 * 60));
        // Fallback equal to the entry: nothing ever changes.
        assert_eq!(s.minutes_to_change(12 * 60, "quiet"), None);
    }

    #[test]
    fn rejects_overlaps_unknown_policies_and_empty_entries() {
        let overlap = sched(&[("22:00", "08:00", "quiet"), ("07:00", "22:00", "cool")]);
        assert!(overlap
            .validate(&policies())
            .unwrap_err()
            .contains("overlap at 07:00"));
        let unknown = sched(&[("22:00", "08:00", "loud")]);
        assert!(unknown.validate(&policies()).is_err());
        let empty = sched(&[("08:00", "08:00", "quiet")]);
        assert!(empty.validate(&policies()).is_err());
    }
}
