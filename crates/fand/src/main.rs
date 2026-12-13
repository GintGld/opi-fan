//! fand — owns the fan and the temperature sensors, runs the control loop,
//! logs samples, and serves fanctl / the Telegram bot over a Unix socket.

mod config;
mod controller;
mod schedule;

use anyhow::{Context, Result};
use clap::Parser;
use config::Config;
use controller::Controller;
use fancore::proto::{Request, Response};
use fancore::{unix_now, FanActuator, SysfsPwmFan, SysfsThermal, Tach, TempSource};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, SignalKind};

#[derive(Parser)]
#[command(version, about = "Fan control daemon for the Orange Pi 5 Plus")]
struct Args {
    /// Configuration file.
    #[arg(short, long, default_value = "/etc/fand/fand.toml")]
    config: PathBuf,
    /// Use simulated hardware (for development on a laptop).
    #[arg(long)]
    mock: bool,
    /// Override the socket path from the config.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Print the default configuration and exit.
    #[arg(long)]
    print_default_config: bool,
}

type Shared<T> = Arc<Mutex<T>>;
type Hardware = (
    Box<dyn TempSource>,
    Box<dyn FanActuator>,
    Option<Box<dyn Tach>>,
);

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    fancore::logging::init();
    // Through the logger, so the journal stores it at error priority.
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            log::error!("{e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let args = Args::parse();

    if args.print_default_config {
        print!("{}", include_str!("../../../deploy/fand.toml"));
        return Ok(());
    }

    let mut cfg = if args.config.exists() {
        Config::load(&args.config)?
    } else if args.mock {
        Config::default()
    } else {
        anyhow::bail!(
            "{} not found (use --print-default-config to create one)",
            args.config.display()
        );
    };
    if let Some(s) = args.socket {
        cfg.socket = s;
    }

    // Hardware. The fan starts at 100 % until the first reading arrives.
    let (mut sensor, mut fan, tach): Hardware = if args.mock {
        log::warn!("running with SIMULATED hardware");
        let sim = fancore::mock::Sim::default();
        (
            Box::new(sim.sensor()),
            Box::new(sim.fan()),
            Some(Box::new(sim.tach())),
        )
    } else {
        let thermal = SysfsThermal::discover(Path::new("/sys/class/thermal"))?.filter(&cfg.zones);
        log::info!("thermal zones: {}", thermal.zone_names().join(", "));
        let fan = SysfsPwmFan::open(&cfg.pwm, 100.0)?;
        (Box::new(thermal), Box::new(fan), open_tach(&cfg)?)
    };

    let schedule = match &cfg.schedule {
        Some(s) if s.enabled => format!("{} entries", s.entries.len()),
        Some(_) => "disabled".into(),
        None => "none".into(),
    };
    log::info!(
        "policies: {}; default {}; schedule: {schedule}",
        cfg.policy.keys().cloned().collect::<Vec<_>>().join(", "),
        cfg.default_policy
    );

    let history_cap = (cfg.history_hours as u64 * 3_600_000 / cfg.interval_ms) as usize;
    let ctl: Shared<Controller> = Arc::new(Mutex::new(Controller::new(&cfg, history_cap)));

    // The tach measurement blocks for its window, so it gets its own thread.
    let rpm: Shared<Option<f32>> = Arc::new(Mutex::new(None));
    if let Some(mut tach) = tach {
        let rpm = rpm.clone();
        std::thread::spawn(move || loop {
            match tach.rpm() {
                Ok(v) => *rpm.lock().unwrap() = v,
                Err(e) => {
                    log::warn!("tach: {e:#}");
                    *rpm.lock().unwrap() = None;
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
    }

    let listener = bind_socket(&cfg.socket, cfg.socket_group.as_deref())?;
    log::info!("listening on {}", cfg.socket.display());

    let mut csv = cfg.csv_log.as_deref().map(CsvLog::open).transpose()?;
    let csv_every = (cfg.csv_every_secs * 1000 / cfg.interval_ms).max(1);

    let mut ticker = tokio::time::interval(Duration::from_millis(cfg.interval_ms));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut n: u64 = 0;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let readings = sensor.read();
                let current_rpm = *rpm.lock().unwrap();
                let mut c = ctl.lock().unwrap();
                let utc_offset = chrono::Local::now().offset().local_minus_utc();
                let duty = c.tick(readings, current_rpm, unix_now(), utc_offset);
                let res = fan.set_percent(duty);
                if let Err(e) = &res {
                    log::error!("setting fan to {duty:.0} %: {e:#}");
                }
                c.fan_write_result(res.is_ok());
                if n.is_multiple_of(csv_every) {
                    if let Some(log) = csv.as_mut() {
                        log.append(&c.status(unix_now()));
                    }
                }
                n += 1;
            }
            conn = listener.accept() => match conn {
                Ok((stream, _)) => {
                    let ctl = ctl.clone();
                    tokio::spawn(async move {
                        if let Err(e) = serve(stream, ctl).await {
                            log::debug!("client: {e:#}");
                        }
                    });
                }
                Err(e) => log::warn!("accept: {e}"),
            },
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
        }
    }

    // Fail safe: leave the fan running at full speed when we stop.
    log::info!("shutting down; fan to 100 %");
    if let Err(e) = fan.set_percent(100.0) {
        log::error!("could not set fan to 100 % on exit: {e:#}");
    }
    let _ = fs::remove_file(&cfg.socket);
    Ok(())
}

fn open_tach(cfg: &Config) -> Result<Option<Box<dyn Tach>>> {
    let Some(t) = &cfg.tach else { return Ok(None) };
    #[cfg(feature = "tach")]
    {
        let tach = fancore::tach::GpioTach::open(
            &t.chip,
            t.line,
            t.pulses_per_rev,
            Duration::from_millis(t.window_ms),
        )?;
        log::info!("tach on {} line {}", t.chip, t.line);
        Ok(Some(Box::new(tach)))
    }
    #[cfg(not(feature = "tach"))]
    {
        let _ = t;
        anyhow::bail!("[tach] is configured but fand was built without the `tach` feature")
    }
}

async fn serve(stream: UnixStream, ctl: Shared<Controller>) -> Result<()> {
    let (read, mut write) = stream.into_split();
    // Requests are tiny; refuse to buffer more than 4 KiB.
    let mut reader = BufReader::new(read.take(4096));
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .context("client too slow")??;
    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(req) => {
            log::debug!("request: {req:?}");
            ctl.lock().unwrap().handle(req, unix_now())
        }
        Err(e) => Response::Error(format!("bad request: {e}")),
    };
    let mut out = serde_json::to_string(&resp)?;
    out.push('\n');
    write.write_all(out.as_bytes()).await?;
    Ok(())
}

fn bind_socket(path: &Path, group: Option<&str>) -> Result<UnixListener> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // A stale socket from a previous run would make bind() fail.
    let _ = fs::remove_file(path);
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    let mode = match group {
        Some(name) => match lookup_gid(name) {
            Some(gid) => {
                std::os::unix::fs::chown(path, None, Some(gid))
                    .with_context(|| format!("chown {} to group {name}", path.display()))?;
                0o660
            }
            None => {
                log::warn!("group {name:?} not found; socket is root-only");
                0o600
            }
        },
        None => 0o600,
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

fn lookup_gid(name: &str) -> Option<u32> {
    fs::read_to_string("/etc/group")
        .ok()?
        .lines()
        .find_map(|l| {
            let mut f = l.split(':');
            (f.next()? == name).then(|| f.nth(1)?.parse().ok())?
        })
}

/// Append-only CSV: `unix_ts,max_temp,smoothed_temp,duty,rpm,level,policy`.
struct CsvLog {
    file: fs::File,
}

impl CsvLog {
    fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let new = !path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        if new {
            writeln!(file, "unix_ts,max_temp,smoothed_temp,duty,rpm,level,policy")?;
        }
        Ok(Self { file })
    }

    fn append(&mut self, s: &fancore::proto::Status) {
        let f = |v: Option<f32>| v.map(|x| format!("{x:.1}")).unwrap_or_default();
        let line = format!(
            "{},{},{},{:.0},{},{},{}\n",
            unix_now(),
            f(s.max_temp),
            f(s.smoothed_temp),
            s.duty_percent,
            s.rpm.map(|r| format!("{r:.0}")).unwrap_or_default(),
            serde_json::to_value(s.level)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            s.policy,
        );
        if let Err(e) = self.file.write_all(line.as_bytes()) {
            log::warn!("csv log: {e}");
        }
    }
}
