//! fanctl — talk to fand from the terminal.
//!
//!   fanctl status
//!   fanctl set 60 --for 30m
//!   fanctl auto
//!   fanctl policy cool --for 2h
//!   fanctl policy --clear
//!   fanctl history --minutes 120

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use fancore::proto::{
    call, sparkline_range, Mode, PolicySource, Request, Response, Status, DEFAULT_SOCKET,
};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Control the Orange Pi fan daemon")]
struct Args {
    #[arg(long, global = true, default_value = DEFAULT_SOCKET)]
    socket: PathBuf,
    /// Print raw JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Temperatures, fan power, mode and alert level (default).
    Status,
    /// Hold a fixed fan power (0-100 %).
    Set {
        percent: f32,
        /// How long, e.g. 30m, 2h. Default: fand (2h).
        #[arg(long = "for", value_parser = humantime::parse_duration)]
        duration: Option<std::time::Duration>,
    },
    /// Return to automatic control.
    Auto,
    /// Show the control policy, or choose one (quiet, cool, curve, ...).
    Policy {
        name: Option<String>,
        /// How long, e.g. 30m, 2h. Default: until the schedule next changes
        /// (without a schedule: until changed).
        #[arg(long = "for", value_parser = humantime::parse_duration, requires = "name")]
        duration: Option<std::time::Duration>,
        /// Forget the chosen policy: back to the schedule or the default.
        #[arg(long, conflicts_with = "name")]
        clear: bool,
    },
    /// Sparkline of temperature and fan power.
    History {
        #[arg(short, long, default_value_t = 60)]
        minutes: u32,
        #[arg(short, long, default_value_t = 60)]
        width: usize,
    },
}

fn main() {
    if let Err(e) = run(Args::parse()) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let cmd = args.cmd.unwrap_or(Cmd::Status);
    let policy_only = matches!(
        cmd,
        Cmd::Policy {
            name: None,
            clear: false,
            ..
        }
    );
    let req = match cmd {
        Cmd::Status => Request::Status,
        Cmd::Set { percent, duration } => Request::SetManual {
            percent,
            for_secs: duration.map(|d| d.as_secs().max(1)),
        },
        Cmd::Auto => Request::Auto,
        Cmd::Policy { clear: true, .. } => Request::ClearPolicy,
        Cmd::Policy {
            name: Some(name),
            duration,
            ..
        } => Request::SetPolicy {
            name,
            for_secs: duration.map(|d| d.as_secs().max(1)),
        },
        Cmd::Policy { .. } => Request::Status,
        Cmd::History { minutes, width } => Request::History {
            minutes,
            max_points: width,
        },
    };
    let resp = call(&args.socket, &req)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        return Ok(());
    }
    match resp {
        Response::Ok => println!("ok"),
        Response::Status(s) if policy_only => print_policy(&s),
        Response::Status(s) => print_status(&s),
        Response::History(h) if h.is_empty() => println!("no samples yet"),
        Response::History(h) => {
            let temps: Vec<f32> = h.iter().map(|s| s.max_temp).collect();
            let duty: Vec<f32> = h.iter().map(|s| s.duty).collect();
            let (lo, hi) = temps
                .iter()
                .fold((f32::MAX, f32::MIN), |(a, b), &t| (a.min(t), b.max(t)));
            // At least a 5 °C span, so sensor noise does not look like a heatwave.
            let mid = (lo + hi) / 2.0;
            let (slo, shi) = if hi - lo < 5.0 {
                (mid - 2.5, mid + 2.5)
            } else {
                (lo, hi)
            };
            println!(
                "temp {} {lo:.1}-{hi:.1} °C",
                sparkline_range(&temps, slo, shi)
            );
            let (dlo, dhi) = duty
                .iter()
                .fold((f32::MAX, f32::MIN), |(a, b), &d| (a.min(d), b.max(d)));
            println!(
                "fan  {} {dlo:.0}-{dhi:.0} % (scale 0-100)",
                sparkline_range(&duty, 0.0, 100.0)
            );
            if h.iter().any(|s| s.rpm.is_some()) {
                let rpm: Vec<f32> = h.iter().map(|s| s.rpm.unwrap_or(0.0)).collect();
                let top = rpm.iter().cloned().fold(0.0, f32::max).max(1.0);
                println!("rpm  {} max {top:.0}", sparkline_range(&rpm, 0.0, top));
            }
        }
        Response::Error(e) => bail!("fand: {e}"),
    }
    Ok(())
}

fn print_status(s: &Status) {
    let t = |v: Option<f32>| {
        v.map(|x| format!("{x:.1} °C"))
            .unwrap_or_else(|| "?".into())
    };
    println!("level   {}", s.level.describe());
    match (s.mode, s.manual_until) {
        (Mode::Auto, _) => println!("mode    auto"),
        (Mode::Manual, None) => unreachable!("fand has default value for timeout"),
        (Mode::Manual, Some(u)) => {
            let left = u.saturating_sub(fancore::unix_now());
            println!(
                "mode    manual ({} left)",
                humantime::format_duration(std::time::Duration::from_secs(left))
            );
        }
    }
    print_policy(s);
    print!("fan     {:.0} %", s.duty_percent);
    match s.rpm {
        Some(r) => println!(", {r:.0} RPM"),
        None => println!(),
    }
    println!(
        "max     {} (smoothed {})",
        t(s.max_temp),
        t(s.smoothed_temp)
    );
    for z in &s.zones {
        println!("  {:<22} {:.1} °C", z.name, z.celsius);
    }
}

fn print_policy(s: &Status) {
    let source = match s.policy_source {
        PolicySource::Manual => "chosen by hand",
        PolicySource::Schedule => "schedule",
        PolicySource::Default => "default",
    };
    let until = match s.policy_until {
        Some(u) => {
            let left = u.saturating_sub(fancore::unix_now());
            format!(
                ", {} left",
                humantime::format_duration(std::time::Duration::from_secs(left))
            )
        }
        None => String::new(),
    };
    let target = s
        .target
        .map(|t| format!(", target {t:.1} °C"))
        .unwrap_or_default();
    println!("policy  {}{target} ({source}{until})", s.policy);
}
