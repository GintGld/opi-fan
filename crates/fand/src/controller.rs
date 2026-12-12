//! Decision logic, kept free of I/O so it can be unit-tested.

use crate::config::{Config, SafetyConfig};
use crate::schedule::Schedule;
use anyhow::Result;
use fancore::proto::{
    Level, Mode, PolicySource, Request, Response, Sample, Status, MAX_MANUAL_SECS,
};
use fancore::thermal::max_celsius;
use fancore::{Policy, ZoneReading};
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

pub struct Controller {
    safety: SafetyConfig,
    ema_alpha: f32,
    /// Seconds between ticks.
    dt: f32,

    policies: BTreeMap<String, Policy>,
    default_policy: String,
    /// Only when configured and enabled.
    schedule: Option<Schedule>,
    /// Policy chosen by hand.
    chosen: Option<Chosen>,
    /// The policy that set the fan on the last tick; None if something else did.
    driving: Option<String>,
    /// Local time minus UTC, in seconds, as of the last tick.
    utc_offset: i32,

    manual: Option<Manual>,
    zones: Vec<ZoneReading>,
    max_temp: Option<f32>,
    smoothed: Option<f32>,
    temp_level: Level,
    sensor_failures: u32,
    fan_write_failed: bool,
    stall_ticks: u32,
    rpm: Option<f32>,
    duty: f32,

    history: VecDeque<Sample>,
    history_cap: usize,
    started: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Manual {
    percent: f32,
    until: u64,
}

#[derive(Debug, Clone)]
struct Chosen {
    name: String,
    until: Option<u64>,
}

/// Ticks the tach must report a stopped fan before it counts as a fault.
const STALL_TICKS: u32 = 3;

impl Controller {
    pub fn new(cfg: &Config, history_cap: usize) -> Self {
        Self {
            safety: cfg.safety.clone(),
            ema_alpha: cfg.ema_alpha,
            dt: cfg.interval_ms as f32 / 1000.0,
            policies: cfg
                .policy
                .iter()
                .map(|(name, p)| (name.clone(), p.build()))
                .collect(),
            default_policy: cfg.default_policy.clone(),
            schedule: cfg.schedule.clone().filter(|s| s.enabled),
            chosen: None,
            driving: None,
            utc_offset: 0,
            manual: None,
            zones: Vec::new(),
            max_temp: None,
            smoothed: None,
            temp_level: Level::Normal,
            sensor_failures: 0,
            fan_write_failed: false,
            stall_ticks: 0,
            rpm: None,
            duty: 100.0,
            history: VecDeque::new(),
            history_cap: history_cap.max(1),
            started: Instant::now(),
        }
    }

    /// One control step. Returns the fan power to write.
    /// `utc_offset`: local time minus UTC in seconds, for the schedule.
    pub fn tick(
        &mut self,
        readings: Result<Vec<ZoneReading>>,
        rpm: Option<f32>,
        now: u64,
        utc_offset: i32,
    ) -> f32 {
        self.utc_offset = utc_offset;
        match readings {
            Ok(z) => {
                if self.sensor_failures > 0 {
                    log::info!(
                        "sensor reads work again after {} failure(s)",
                        self.sensor_failures
                    );
                }
                self.sensor_failures = 0;
                self.max_temp = max_celsius(&z);
                if let Some(t) = self.max_temp {
                    self.smoothed = Some(match self.smoothed {
                        Some(s) => s + self.ema_alpha * (t - s),
                        None => t,
                    });
                }
                self.zones = z;
            }
            Err(e) => {
                self.sensor_failures += 1;
                log::warn!("sensor read failed ({}x): {e:#}", self.sensor_failures);
                if self.sensor_failures == self.safety.max_sensor_failures {
                    log::warn!("sensor fault: fan forced to 100 %");
                }
            }
        }
        if self.manual.is_some_and(|m| now >= m.until) {
            log::info!("manual override expired, back to auto");
            self.manual = None;
        }
        if self
            .chosen
            .as_ref()
            .is_some_and(|c| c.until.is_some_and(|u| now >= u))
        {
            log::info!(
                "chosen policy {} expired",
                self.chosen.as_ref().map_or("", |c| &c.name)
            );
            self.chosen = None;
        }
        self.rpm = rpm;
        self.update_temp_level();
        self.update_stall();

        let level = self.level();
        let duty = if level != Level::Normal {
            100.0
        } else if self.sensor_failures > 0 {
            // A single failed read: hold the current speed.
            self.duty
        } else if let Some(m) = self.manual {
            m.percent
        } else {
            match self.smoothed {
                Some(t) => {
                    let (name, source, _) = self.active_policy(now);
                    let name = name.to_string();
                    let policy = self.policies.get_mut(&name).expect("validated");
                    if self.driving.as_ref() != Some(&name) {
                        // Bumpless transfer: continue from the current speed.
                        log::info!(
                            "policy {name} ({}) takes over at {:.0} %",
                            source_name(source),
                            self.duty
                        );
                        policy.bump(self.duty, t);
                    }
                    let d = policy.update(t, self.dt);
                    self.driving = Some(name);
                    return self.commit(d, now);
                }
                None => 100.0,
            }
        };
        self.driving = None;
        self.commit(duty, now)
    }

    fn local_minute(&self, now: u64) -> u16 {
        ((now as i64 + self.utc_offset as i64).rem_euclid(86_400) / 60) as u16
    }

    /// Unix time `minutes` from now, rounded down to the start of that minute.
    fn in_minutes(now: u64, minutes: u16) -> u64 {
        now - now % 60 + minutes as u64 * 60
    }

    /// Which policy applies now, why, and until when (if known).
    fn active_policy(&self, now: u64) -> (&str, PolicySource, Option<u64>) {
        if let Some(c) = &self.chosen {
            return (&c.name, PolicySource::Manual, c.until);
        }
        let Some(s) = &self.schedule else {
            return (&self.default_policy, PolicySource::Default, None);
        };
        let minute = self.local_minute(now);
        let until = s
            .minutes_to_change(minute, &self.default_policy)
            .map(|m| Self::in_minutes(now, m));
        match s.at(minute) {
            Some(name) => (name, PolicySource::Schedule, until),
            None => (&self.default_policy, PolicySource::Default, until),
        }
    }

    fn commit(&mut self, duty: f32, now: u64) -> f32 {
        self.duty = duty;
        if let Some(t) = self.max_temp {
            if self.history.len() == self.history_cap {
                self.history.pop_front();
            }
            self.history.push_back(Sample {
                ts: now,
                max_temp: t,
                duty,
                rpm: self.rpm,
            });
        }
        duty
    }

    fn update_temp_level(&mut self) {
        let Some(t) = self.max_temp else { return };
        let s = &self.safety;
        let thresholds = [
            (Level::Critical, s.critical_at),
            (Level::Hot, s.hot_at),
            (Level::Warm, s.force_full_at),
        ];
        // Enter a level at its threshold; leave it only `level_hysteresis` below.
        let mut level = Level::Normal;
        for (lvl, at) in thresholds {
            let enter = if self.temp_level >= lvl {
                at - s.level_hysteresis
            } else {
                at
            };
            if t >= enter {
                level = lvl;
                break;
            }
        }
        if level != self.temp_level {
            log::info!(
                "temperature level {:?} -> {:?} at {t:.1} °C",
                self.temp_level,
                level
            );
            self.temp_level = level;
        }
    }

    fn update_stall(&mut self) {
        match self.rpm {
            Some(r) if self.duty >= self.safety.stall_min_duty && r < self.safety.stall_rpm => {
                self.stall_ticks += 1
            }
            _ => {
                if self.stall_ticks >= STALL_TICKS {
                    log::info!("fan spinning again");
                }
                self.stall_ticks = 0
            }
        }
        if self.stall_ticks == STALL_TICKS {
            log::warn!(
                "fan stalled: {:.0} RPM at {:.0} %",
                self.rpm.unwrap_or_default(),
                self.duty
            );
        }
    }

    /// Report whether writing the PWM worked.
    pub fn fan_write_result(&mut self, ok: bool) {
        if self.fan_write_failed != !ok {
            log::warn!("fan PWM write {}", if ok { "recovered" } else { "FAILED" });
        }
        self.fan_write_failed = !ok;
    }

    pub fn level(&self) -> Level {
        let mut level = self.temp_level;
        if self.sensor_failures >= self.safety.max_sensor_failures {
            level = level.max(Level::SensorFault);
        }
        if self.fan_write_failed || self.stall_ticks >= STALL_TICKS {
            level = level.max(Level::FanFault);
        }
        level
    }

    pub fn status(&self, now: u64) -> Status {
        let (policy, policy_source, policy_until) = self.active_policy(now);
        Status {
            policy: policy.to_string(),
            policy_source,
            policy_until,
            target: self.policies[policy].target(),
            mode: if self.manual.is_some() {
                Mode::Manual
            } else {
                Mode::Auto
            },
            manual_until: self.manual.map(|m| m.until),
            duty_percent: self.duty,
            max_temp: self.max_temp,
            smoothed_temp: self.smoothed,
            zones: self.zones.clone(),
            rpm: self.rpm,
            level: self.level(),
            uptime_secs: self.started.elapsed().as_secs(),
        }
    }

    pub fn handle(&mut self, req: Request, now: u64) -> Response {
        match req {
            Request::Status => Response::Status(self.status(now)),
            Request::Auto => {
                if self.manual.take().is_some() {
                    log::info!("manual override cleared, back to auto");
                }
                Response::Ok
            }
            Request::SetManual { percent, for_secs } => {
                if !(0.0..=100.0).contains(&percent) {
                    return Response::Error("percent must be within 0..=100".into());
                }
                if for_secs.is_some_and(|s| s == 0 || s > MAX_MANUAL_SECS) {
                    return Response::Error(format!(
                        "duration must be 1..={MAX_MANUAL_SECS} seconds"
                    ));
                }
                let secs = for_secs.unwrap_or(self.safety.default_manual_sec);
                log::info!("manual override: {percent:.0} % for {}", duration(secs));
                self.manual = Some(Manual {
                    percent,
                    until: now + secs,
                });
                if self.level() != Level::Normal {
                    return Response::Error(format!(
                        "override stored, but ignored while the board is {}",
                        self.level().describe()
                    ));
                }
                Response::Ok
            }
            Request::SetPolicy { name, for_secs } => {
                if !self.policies.contains_key(&name) {
                    let known: Vec<&str> = self.policies.keys().map(String::as_str).collect();
                    return Response::Error(format!(
                        "unknown policy {name:?} (known: {})",
                        known.join(", ")
                    ));
                }
                if for_secs.is_some_and(|s| s == 0 || s > MAX_MANUAL_SECS) {
                    return Response::Error(format!(
                        "duration must be 1..={MAX_MANUAL_SECS} seconds"
                    ));
                }
                // Without a duration: until the schedule next changes, or for good.
                let until = match (for_secs, &self.schedule) {
                    (Some(secs), _) => Some(now + secs),
                    (None, Some(s)) => s
                        .minutes_to_change(self.local_minute(now), &self.default_policy)
                        .map(|m| Self::in_minutes(now, m)),
                    (None, None) => None,
                };
                match until {
                    Some(u) => log::info!(
                        "policy {name} chosen by hand for {}",
                        duration(u.saturating_sub(now))
                    ),
                    None => log::info!("policy {name} chosen by hand, until changed"),
                }
                self.chosen = Some(Chosen { name, until });
                Response::Ok
            }
            Request::ClearPolicy => {
                if let Some(c) = self.chosen.take() {
                    log::info!("chosen policy {} cleared", c.name);
                }
                Response::Ok
            }
            Request::History {
                minutes,
                max_points,
            } => {
                let since = now.saturating_sub(minutes as u64 * 60);
                let recent: Vec<&Sample> = self.history.iter().filter(|s| s.ts >= since).collect();
                let max_points = max_points.clamp(1, 2000);
                let stride = recent.len().div_ceil(max_points).max(1);
                Response::History(recent.into_iter().step_by(stride).cloned().collect())
            }
        }
    }
}

fn source_name(s: PolicySource) -> &'static str {
    match s {
        PolicySource::Manual => "chosen by hand",
        PolicySource::Schedule => "schedule",
        PolicySource::Default => "default",
    }
}

fn duration(secs: u64) -> humantime::FormattedDuration {
    humantime::format_duration(std::time::Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use fancore::mock::ThermalModel;
    use fancore::{CurveConfig, PolicyConfig};

    /// The classic curve without smoothing, so tests can follow it by hand.
    fn ctl() -> Controller {
        let cfg = Config {
            ema_alpha: 1.0,
            default_policy: "curve".into(),
            policy: [("curve".into(), PolicyConfig::Curve(CurveConfig::default()))].into(),
            ..Config::default()
        };
        Controller::new(&cfg, 100)
    }

    fn at(t: f32) -> Result<Vec<ZoneReading>> {
        Ok(vec![ZoneReading {
            name: "soc".into(),
            celsius: t,
        }])
    }

    #[test]
    fn follows_curve_and_forces_full_when_warm() {
        let mut c = ctl();
        // Starts at 100 % and ramps down, settling in the hysteresis band
        // (curve value at 55 + 3 °C).
        assert_eq!(c.tick(at(55.0), None, 0, 0), 95.0);
        for _ in 0..20 {
            c.tick(at(55.0), None, 0, 0);
        }
        assert!((c.tick(at(55.0), None, 0, 0) - 54.0).abs() < 1e-4);
        assert_eq!(c.tick(at(76.0), None, 1, 0), 100.0);
        assert_eq!(c.level(), Level::Warm);
        // 74 °C is inside the level hysteresis: still Warm.
        c.tick(at(74.0), None, 2, 0);
        assert_eq!(c.level(), Level::Warm);
        c.tick(at(72.0), None, 3, 0);
        assert_eq!(c.level(), Level::Normal);
    }

    #[test]
    fn manual_override_and_expiry() {
        let mut c = ctl();
        assert_eq!(
            c.handle(
                Request::SetManual {
                    percent: 80.0,
                    for_secs: Some(10)
                },
                100
            ),
            Response::Ok
        );
        assert_eq!(c.tick(at(45.0), None, 105, 0), 80.0);
        // Expired: back on the curve (ramping down from 80).
        assert_eq!(c.tick(at(45.0), None, 111, 0), 75.0);
        assert!(
            matches!(c.handle(Request::Status, 111), Response::Status(s) if s.mode == Mode::Auto)
        );
    }

    #[test]
    fn manual_ignored_when_hot() {
        let mut c = ctl();
        c.handle(
            Request::SetManual {
                percent: 0.0,
                for_secs: None,
            },
            0,
        );
        assert_eq!(c.tick(at(80.0), None, 1, 0), 100.0);
        assert_eq!(c.level(), Level::Hot);
        assert!(matches!(
            c.handle(
                Request::SetManual {
                    percent: 0.0,
                    for_secs: None
                },
                2
            ),
            Response::Error(_)
        ));
    }

    #[test]
    fn sensor_failures_hold_then_force_full() {
        let mut c = ctl();
        let before = c.tick(at(55.0), None, 0, 0);
        assert_eq!(
            c.tick(Err(anyhow!("x")), None, 1, 0),
            before,
            "one failure holds speed"
        );
        c.tick(Err(anyhow!("x")), None, 2, 0);
        assert_eq!(c.tick(Err(anyhow!("x")), None, 3, 0), 100.0);
        assert_eq!(c.level(), Level::SensorFault);
        c.tick(at(55.0), None, 4, 0);
        assert_eq!(c.level(), Level::Normal);
    }

    #[test]
    fn stall_and_write_failures_are_faults() {
        let mut c = ctl();
        for i in 0..4 {
            c.tick(at(65.0), Some(0.0), i, 0);
        }
        assert_eq!(c.level(), Level::FanFault);
        c.tick(at(65.0), Some(3000.0), 5, 0);
        assert_eq!(c.level(), Level::Normal);
        c.fan_write_result(false);
        assert_eq!(c.level(), Level::FanFault);
    }

    #[test]
    fn rejects_bad_requests_and_thins_history() {
        let mut c = ctl();
        assert!(matches!(
            c.handle(
                Request::SetManual {
                    percent: 150.0,
                    for_secs: None
                },
                0
            ),
            Response::Error(_)
        ));
        for i in 0..50 {
            c.tick(at(50.0), None, i, 0);
        }
        match c.handle(
            Request::History {
                minutes: 60,
                max_points: 10,
            },
            50,
        ) {
            Response::History(h) => assert!(h.len() <= 10 && h.len() >= 9),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn override_without_duration_expires() {
        let mut c = ctl();
        c.handle(Request::SetManual { percent: 30.0, for_secs: None }, 0);
        assert_eq!(c.tick(at(45.0), None, c.safety.default_manual_sec - 1, 0), 30.0);
        c.tick(at(45.0), None, c.safety.default_manual_sec, 0);
        assert!(matches!(c.handle(Request::Status, 0), Response::Status(s) if s.mode == Mode::Auto));
    }

    /// Controller plus the simulated board, ticking every 2 s.
    struct Bench {
        c: Controller,
        board: ThermalModel,
        now: u64,
        duty: f32,
    }

    impl Bench {
        fn new(policy: &str) -> Self {
            let cfg = Config {
                default_policy: policy.into(),
                ..Config::default()
            };
            Bench {
                c: Controller::new(&cfg, 100),
                board: ThermalModel::settled(20.0, 0.0),
                now: 0,
                duty: 100.0,
            }
        }

        /// Run at `load` (0..=1) for `secs`; returns (true °C, fan %) per tick.
        fn run(&mut self, load: f32, secs: u64) -> Vec<(f32, f32)> {
            (0..secs / 2)
                .map(|_| {
                    self.board.step(self.duty, load, 2.0);
                    let reading = self.board.reading();
                    self.duty = self.c.tick(at(reading), None, self.now, 0);
                    self.now += 2;
                    (self.board.temp(), self.duty)
                })
                .collect()
        }

        fn request(&mut self, req: Request) {
            assert_eq!(self.c.handle(req, self.now), Response::Ok);
        }
    }

    fn max_of(v: impl Iterator<Item = f32>) -> f32 {
        v.fold(f32::MIN, f32::max)
    }

    /// Largest change of fan power within any one minute (30 ticks).
    fn max_change_per_minute(trace: &[(f32, f32)]) -> f32 {
        trace
            .windows(30)
            .map(|w| {
                let d = w.iter().map(|x| x.1);
                max_of(d.clone()) + max_of(d.map(|x| -x))
            })
            .fold(0.0, f32::max)
    }

    #[test]
    fn quiet_idles_at_the_floor_and_holds_target_at_full_load() {
        let mut b = Bench::new("quiet");
        let idle = b.run(0.0, 3600);
        assert_eq!(idle.last().unwrap().1, 20.0, "idle at the floor");
        assert!(idle.last().unwrap().0 < 44.0, "~42.5 °C at idle");
        // Full load after an hour at the floor: no wound-up integral, so
        // no big overshoot.
        let load = b.run(1.0, 3600);
        let peak = max_of(load.iter().map(|x| x.0));
        assert!(peak <= 68.0, "overshoot to {peak:.1} °C");
        let settled = &load[load.len() / 2..];
        for &(t, d) in settled {
            assert!((t - 65.0).abs() <= 1.5, "{t:.1} °C");
            assert!(d <= 60.0);
        }
        let wobble = max_change_per_minute(settled);
        assert!(wobble < 3.0, "fan hunts by {wobble:.1} % per minute");
    }

    #[test]
    fn quiet_absorbs_a_short_burst() {
        let mut b = Bench::new("quiet");
        b.run(0.0, 3600);
        let mut trace = b.run(1.0, 30);
        trace.extend(b.run(0.0, 600));
        let peak = max_of(trace.iter().map(|x| x.1));
        // The die jumps ~11 °C at once; smoothing (ema_alpha = 0.1) keeps the
        // proportional term from turning that into fan speed.
        assert!(peak <= 31.0, "fan peaked at {peak:.1} %");
        assert_eq!(trace.last().unwrap().1, 20.0, "back at the floor");
    }

    #[test]
    fn cool_holds_its_target_at_full_load() {
        let mut b = Bench::new("cool");
        let idle = b.run(0.0, 3600);
        assert_eq!(idle.last().unwrap().1, 30.0);
        let load = b.run(1.0, 3600);
        let settled = &load[load.len() / 2..];
        let hottest = max_of(settled.iter().map(|x| x.0));
        assert!(hottest <= 59.0, "{hottest:.1} °C");
        let wobble = max_change_per_minute(settled);
        assert!(wobble < 3.0, "fan hunts by {wobble:.1} % per minute");
    }

    #[test]
    fn switching_policies_and_leaving_manual_is_bumpless() {
        let mut b = Bench::new("quiet");
        b.run(1.0, 3600);
        let before = b.duty;
        b.request(Request::SetPolicy {
            name: "cool".into(),
            for_secs: None,
        });
        let after = b.run(1.0, 2)[0].1;
        assert!((after - before).abs() < 1.0, "{before:.1} -> {after:.1}");
        let cool = b.run(1.0, 1800);
        // Back to quiet: its cap is 60 %, but the fan ramps down 3 % per tick.
        b.request(Request::ClearPolicy);
        let back = b.run(1.0, 60);
        let mut prev = cool.last().unwrap().1;
        assert!(prev > 80.0);
        for &(_, d) in &back {
            assert!(prev - d <= 3.0 + 1e-4, "{prev:.1} -> {d:.1}");
            prev = d;
        }
        // Manual 80 % for a minute, then auto continues from 80 %.
        b.request(Request::SetManual {
            percent: 80.0,
            for_secs: Some(60),
        });
        let manual = b.run(1.0, 60);
        assert!(manual.iter().all(|x| x.1 == 80.0));
        let resumed = b.run(1.0, 2)[0].1;
        assert!((77.0..=80.0).contains(&resumed), "{resumed:.1}");
    }

    fn scheduled() -> Controller {
        let mut cfg: Config = toml::from_str(
            r#"
            [schedule]
            entries = [
              { from = "23:00", to = "08:00", policy = "quiet" },
              { from = "08:00", to = "12:00", policy = "cool" },
            ]
            "#,
        )
        .unwrap();
        cfg.default_policy = "curve".into();
        cfg.validate().unwrap();
        Controller::new(&cfg, 100)
    }

    const H: u64 = 3600;

    fn policy_at(c: &mut Controller, now: u64, offset: i32) -> (String, PolicySource, Option<u64>) {
        c.tick(at(50.0), None, now, offset);
        let s = c.status(now);
        (s.policy, s.policy_source, s.policy_until)
    }

    #[test]
    fn schedule_wraps_past_midnight_and_falls_back_to_default() {
        let mut c = scheduled();
        let day = 20_000 * 24 * H; // a UTC midnight
        let src = PolicySource::Schedule;
        assert_eq!(
            policy_at(&mut c, day - H / 2, 0),
            ("quiet".into(), src, Some(day + 8 * H))
        );
        assert_eq!(policy_at(&mut c, day + 3 * H, 0).0, "quiet");
        assert_eq!(
            policy_at(&mut c, day + 8 * H, 0),
            ("cool".into(), src, Some(day + 12 * H))
        );
        assert_eq!(
            policy_at(&mut c, day + 15 * H, 0),
            ("curve".into(), PolicySource::Default, Some(day + 23 * H))
        );
        // Local time: at 06:00 UTC it is already 08:00 in UTC+2.
        assert_eq!(policy_at(&mut c, day + 6 * H, 2 * 3600).0, "cool");
    }

    #[test]
    fn chosen_policy_holds_until_the_next_schedule_change() {
        let mut c = scheduled();
        let day = 20_000 * 24 * H;
        let t = day - H / 2; // 23:30
        c.tick(at(50.0), None, t, 0);
        let set = |name: &str, for_secs| Request::SetPolicy {
            name: name.into(),
            for_secs,
        };
        assert_eq!(c.handle(set("cool", None), t), Response::Ok);
        assert_eq!(
            policy_at(&mut c, t + H, 0),
            ("cool".into(), PolicySource::Manual, Some(day + 8 * H))
        );
        // 08:00: the schedule takes over again (and happens to say cool).
        assert_eq!(policy_at(&mut c, day + 8 * H, 0).1, PolicySource::Schedule);
        // An explicit duration wins over the schedule boundary.
        let t = day + 11 * H;
        c.handle(set("quiet", Some(2 * H)), t);
        assert_eq!(policy_at(&mut c, day + 12 * H, 0).0, "quiet");
        assert_eq!(policy_at(&mut c, day + 13 * H, 0).0, "curve");
        // ClearPolicy returns to the schedule at once.
        c.handle(set("cool", None), day + 14 * H);
        assert_eq!(c.handle(Request::ClearPolicy, day + 14 * H), Response::Ok);
        assert_eq!(policy_at(&mut c, day + 14 * H, 0).0, "curve");
        assert!(matches!(c.handle(set("loud", None), t), Response::Error(_)));
        assert!(matches!(
            c.handle(set("cool", Some(0)), t),
            Response::Error(_)
        ));
    }

    #[test]
    fn without_schedule_a_chosen_policy_holds_until_changed() {
        let mut c = Controller::new(&Config::default(), 100);
        c.handle(
            Request::SetPolicy {
                name: "cool".into(),
                for_secs: None,
            },
            0,
        );
        assert_eq!(
            policy_at(&mut c, 100 * H, 0),
            ("cool".into(), PolicySource::Manual, None)
        );
        c.handle(Request::ClearPolicy, 100 * H);
        assert_eq!(
            policy_at(&mut c, 100 * H, 0),
            ("quiet".into(), PolicySource::Default, None)
        );
    }

    #[test]
    fn safety_beats_manual_beats_policy() {
        let mut c = Controller::new(&Config::default(), 100);
        c.handle(
            Request::SetManual {
                percent: 40.0,
                for_secs: Some(600),
            },
            0,
        );
        c.handle(
            Request::SetPolicy {
                name: "cool".into(),
                for_secs: None,
            },
            0,
        );
        assert_eq!(c.tick(at(50.0), None, 2, 0), 40.0, "manual over the policy");
        assert_eq!(c.tick(at(76.0), None, 4, 0), 100.0, "safety over manual");
        assert_eq!(c.tick(at(50.0), None, 6, 0), 40.0);
    }
}
