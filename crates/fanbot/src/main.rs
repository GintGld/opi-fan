//! fanbot — Telegram front-end for fand.
//!
//! Runs as an unprivileged user in the `fan` group and only talks to fand
//! through its socket. Uses long polling, so no port needs to be opened.

use anyhow::{bail, Context, Result};
use clap::Parser;
use fancore::proto::{self, sparkline_range, Level, Mode, PolicySource, Request, Response, Status};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, ParseMode};
use teloxide::utils::command::BotCommands;

#[derive(Parser)]
#[command(version, about = "Telegram bot for the Orange Pi fan daemon")]
struct Args {
    #[arg(short, long, default_value = "/etc/fanbot/fanbot.toml")]
    config: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// Telegram user ids allowed to use the bot; alerts go to all of them.
    allowed_users: Vec<u64>,
    #[serde(default = "default_socket")]
    socket: PathBuf,
    /// File with the bot token. Alternatives: $FANBOT_TOKEN, or a systemd
    /// credential named `token` ($CREDENTIALS_DIRECTORY/token).
    #[serde(default)]
    token_file: Option<PathBuf>,
    #[serde(default = "default_poll")]
    poll_secs: u64,
    /// Repeat an active alert this often (0 = only on change).
    #[serde(default = "default_repeat")]
    repeat_alert_mins: u64,
}

fn default_socket() -> PathBuf {
    PathBuf::from(proto::DEFAULT_SOCKET)
}
fn default_poll() -> u64 {
    15
}
fn default_repeat() -> u64 {
    15
}

fn load_token(cfg: &Config) -> Result<String> {
    if let Ok(t) = std::env::var("FANBOT_TOKEN") {
        return Ok(t.trim().to_string());
    }
    let path = match (&cfg.token_file, std::env::var_os("CREDENTIALS_DIRECTORY")) {
        (Some(p), _) => p.clone(),
        (None, Some(dir)) => Path::new(&dir).join("token"),
        (None, None) => bail!("no token: set token_file, $FANBOT_TOKEN or a systemd credential"),
    };
    Ok(std::fs::read_to_string(&path)
        .with_context(|| format!("reading token from {}", path.display()))?
        .trim()
        .to_string())
}

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "Orange Pi fan control:")]
enum Cmd {
    #[command(description = "show this help")]
    Help,
    #[command(description = "temperatures and fan state")]
    Status,
    #[command(description = "fixed fan power, e.g. /fan 60 or /fan 100 30m", parse_with=raw_args)]
    Fan(String),
    #[command(description = "back to automatic control")]
    Auto,
    #[command(description = "show or choose the policy, e.g. /policy cool 2h or /policy clear", parse_with=raw_args)]
    Policy(String),
    #[command(description = "temperature history, e.g. /history or /history 180 (minutes)", parse_with=raw_args)]
    History(String),
}

/// Pass the command's arguments through unparsed; we validate them ourselves
/// to give friendly error messages. (The derive's default parser goes through
/// `String::from_str`, whose error type is `Infallible`, which makes newer
/// compilers flag its error branch as unreachable code.)
fn raw_args(s: String) -> Result<(String,), teloxide::utils::command::ParseError> {
    Ok((s,))
}

/// Call fand without blocking the async runtime.
async fn fand(cfg: &Config, req: Request) -> Result<Response> {
    let socket = cfg.socket.clone();
    tokio::task::spawn_blocking(move || proto::call(&socket, &req)).await?
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn level_icon(l: Level) -> &'static str {
    match l {
        Level::Normal => "🟢",
        Level::Warm => "🟡",
        Level::Hot => "🟠",
        Level::Critical | Level::SensorFault | Level::FanFault => "🔴",
    }
}

fn format_status(s: &Status) -> String {
    let mut out = format!(
        "{} <b>{}</b>\n",
        level_icon(s.level),
        esc(s.level.describe())
    );
    out += &match (s.max_temp, s.smoothed_temp) {
        (Some(t), Some(sm)) => format!("🌡 {t:.1} °C (smoothed {sm:.1})\n"),
        _ => "🌡 no reading\n".into(),
    };
    out += &format!("🌀 {:.0} %", s.duty_percent);
    if let Some(r) = s.rpm {
        out += &format!(", {r:.0} RPM");
    }
    out += &match (s.mode, s.manual_until) {
        (Mode::Auto, _) => " · auto\n".to_string(),
        (Mode::Manual, None) => unreachable!("fand has a default timeout"),
        (Mode::Manual, Some(u)) => format!(
            " · manual, {} left\n",
            humantime::format_duration(Duration::from_secs(u.saturating_sub(fancore::unix_now())))
        ),
    };
    let source = match s.policy_source {
        PolicySource::Manual => "chosen",
        PolicySource::Schedule => "schedule",
        PolicySource::Default => "default",
    };
    out += &format!("🎛 {}", esc(&s.policy));
    if let Some(t) = s.target {
        out += &format!(" → {t:.0} °C");
    }
    out += &format!(" · {source}");
    if let Some(u) = s.policy_until {
        out += &format!(
            ", {} left",
            humantime::format_duration(Duration::from_secs(u.saturating_sub(fancore::unix_now())))
        );
    }
    out += "\n<pre>";
    for z in &s.zones {
        out += &format!(
            "{:<20} {:>5.1}\n",
            esc(z.name.trim_end_matches("-thermal")),
            z.celsius
        );
    }
    out += "</pre>";
    out
}

fn keyboard() -> InlineKeyboardMarkup {
    let b = |label: &str, data: &str| {
        InlineKeyboardButton::callback(label.to_string(), data.to_string())
    };
    InlineKeyboardMarkup::new(vec![
        vec![
            b("Auto", "auto"),
            b("30 %", "fan:30"),
            b("60 %", "fan:60"),
            b("100 %", "fan:100"),
        ],
        vec![b("🤫 Quiet", "policy:quiet"), b("❄️ Cool", "policy:cool")],
        vec![
            b("🔄 Refresh", "refresh"),
            b("📈 1 h", "hist:60"),
            b("📈 6 h", "hist:360"),
        ],
    ])
}

async fn history_text(cfg: &Config, minutes: u32) -> Result<String> {
    match fand(
        cfg,
        Request::History {
            minutes,
            max_points: 30,
        },
    )
    .await?
    {
        Response::History(h) if h.is_empty() => Ok("No samples yet.".into()),
        Response::History(h) => {
            let temps: Vec<f32> = h.iter().map(|s| s.max_temp).collect();
            let duty: Vec<f32> = h.iter().map(|s| s.duty).collect();
            let (lo, hi) = temps
                .iter()
                .fold((f32::MAX, f32::MIN), |(a, b), &t| (a.min(t), b.max(t)));
            let mid = (lo + hi) / 2.0;
            let (slo, shi) = if hi - lo < 5.0 {
                (mid - 2.5, mid + 2.5)
            } else {
                (lo, hi)
            };
            Ok(format!(
                "Last {minutes} min\n<pre>temp {}\n     {lo:.1}-{hi:.1} °C\nfan  {}\n     0-100 %</pre>",
                sparkline_range(&temps, slo, shi),
                sparkline_range(&duty, 0.0, 100.0),
            ))
        }
        Response::Error(e) => bail!(e),
        other => bail!("unexpected answer {other:?}"),
    }
}

/// Parse "/fan 60" or "/fan 100 30m".
fn parse_fan_args(args: &str) -> Result<Request> {
    let mut it = args.split_whitespace();
    let percent: f32 = it
        .next()
        .context("usage: /fan <0-100> [duration, e.g. 30m]")?
        .trim_end_matches('%')
        .parse()
        .context("percent must be a number")?;
    let for_secs = it
        .next()
        .map(|d| humantime::parse_duration(d).map(|d| d.as_secs().max(1)))
        .transpose()
        .context("duration like 30m, 2h")?;
    Ok(Request::SetManual { percent, for_secs })
}

/// Parse "/policy", "/policy clear", "/policy quiet" or "/policy cool 2h".
fn parse_policy_args(args: &str) -> Result<Request> {
    let mut it = args.split_whitespace();
    let Some(name) = it.next() else {
        return Ok(Request::Status);
    };
    if name == "clear" {
        return Ok(Request::ClearPolicy);
    }
    let for_secs = it
        .next()
        .map(|d| humantime::parse_duration(d).map(|d| d.as_secs().max(1)))
        .transpose()
        .context("duration like 30m, 2h")?;
    Ok(Request::SetPolicy {
        name: name.to_string(),
        for_secs,
    })
}

async fn apply(cfg: &Config, req: Request) -> String {
    match fand(cfg, req).await {
        Ok(Response::Ok) => match fand(cfg, Request::Status).await {
            Ok(Response::Status(s)) => format!("✅ Done\n\n{}", format_status(&s)),
            _ => "✅ Done".into(),
        },
        Ok(Response::Error(e)) => format!("⚠️ {}", esc(&e)),
        Ok(other) => format!("⚠️ unexpected answer {other:?}"),
        Err(e) => format!("❌ {}", esc(&format!("{e:#}"))),
    }
}

fn authorized(cfg: &Config, user: Option<&teloxide::types::User>) -> bool {
    user.is_some_and(|u| cfg.allowed_users.contains(&u.id.0))
}

async fn on_command(bot: Bot, msg: Message, cmd: Cmd, cfg: Arc<Config>) -> ResponseResult<()> {
    if !authorized(&cfg, msg.from.as_ref()) {
        let id = msg.from.as_ref().map(|u| u.id.0).unwrap_or_default();
        log::warn!("unauthorized command from user {id}");
        bot.send_message(
            msg.chat.id,
            format!("Not authorized. Your user id is {id}."),
        )
        .await?;
        return Ok(());
    }
    let (text, kb) = match cmd {
        Cmd::Help => (Cmd::descriptions().to_string(), false),
        Cmd::Status => match fand(&cfg, Request::Status).await {
            Ok(Response::Status(s)) => (format_status(&s), true),
            Ok(other) => (format!("⚠️ unexpected answer {other:?}"), false),
            Err(e) => (format!("❌ {}", esc(&format!("{e:#}"))), false),
        },
        Cmd::Fan(args) => match parse_fan_args(&args) {
            Ok(req) => (apply(&cfg, req).await, true),
            Err(e) => (format!("⚠️ {}", esc(&format!("{e:#}"))), false),
        },
        Cmd::Auto => (apply(&cfg, Request::Auto).await, true),
        Cmd::Policy(args) => match parse_policy_args(&args) {
            Ok(Request::Status) => match fand(&cfg, Request::Status).await {
                Ok(Response::Status(s)) => (format_status(&s), true),
                Ok(other) => (format!("⚠️ unexpected answer {other:?}"), false),
                Err(e) => (format!("❌ {}", esc(&format!("{e:#}"))), false),
            },
            Ok(req) => (apply(&cfg, req).await, true),
            Err(e) => (format!("⚠️ {}", esc(&format!("{e:#}"))), false),
        },
        Cmd::History(args) => {
            let minutes = args.trim().parse().unwrap_or(60u32).clamp(1, 24 * 60);
            match history_text(&cfg, minutes).await {
                Ok(t) => (t, false),
                Err(e) => (format!("❌ {}", esc(&format!("{e:#}"))), false),
            }
        }
    };
    let req = bot
        .send_message(msg.chat.id, text)
        .parse_mode(ParseMode::Html);
    if kb {
        req.reply_markup(keyboard()).await?;
    } else {
        req.await?;
    }
    Ok(())
}

async fn on_button(bot: Bot, q: CallbackQuery, cfg: Arc<Config>) -> ResponseResult<()> {
    if !authorized(&cfg, Some(&q.from)) {
        bot.answer_callback_query(q.id.clone())
            .text("Not authorized")
            .await?;
        return Ok(());
    }
    let data = q.data.clone().unwrap_or_default();
    let text = if data == "auto" {
        apply(&cfg, Request::Auto).await
    } else if let Some(p) = data.strip_prefix("fan:") {
        apply(
            &cfg,
            Request::SetManual {
                percent: p.parse().unwrap_or(100.0),
                for_secs: None,
            },
        )
        .await
    } else if let Some(name) = data.strip_prefix("policy:") {
        apply(
            &cfg,
            Request::SetPolicy {
                name: name.to_string(),
                for_secs: None,
            },
        )
        .await
    } else if let Some(m) = data.strip_prefix("hist:") {
        history_text(&cfg, m.parse().unwrap_or(60))
            .await
            .unwrap_or_else(|e| format!("❌ {}", esc(&format!("{e:#}"))))
    } else {
        match fand(&cfg, Request::Status).await {
            Ok(Response::Status(s)) => format_status(&s),
            _ => "❌ fand not reachable".into(),
        }
    };
    bot.answer_callback_query(q.id.clone()).await?;
    if let Some(m) = q.regular_message() {
        // Editing fails harmlessly when the text did not change.
        let _ = bot
            .edit_message_text(m.chat.id, m.id, text)
            .parse_mode(ParseMode::Html)
            .reply_markup(keyboard())
            .await;
    }
    Ok(())
}

/// Poll fand and notify on level changes, repeats and lost contact.
async fn alert_loop(bot: Bot, cfg: Arc<Config>) {
    let mut last_level = Level::Normal;
    let mut last_sent = std::time::Instant::now();
    let mut failures = 0u32;
    let mut unreachable_reported = false;
    let repeat = Duration::from_secs(cfg.repeat_alert_mins * 60);

    loop {
        tokio::time::sleep(Duration::from_secs(cfg.poll_secs)).await;
        let msg = match fand(&cfg, Request::Status).await {
            Ok(Response::Status(s)) => {
                failures = 0;
                let recovered = std::mem::take(&mut unreachable_reported);
                if s.level != last_level {
                    let m = if s.level == Level::Normal {
                        format!("✅ Back to normal\n\n{}", format_status(&s))
                    } else {
                        format!("🚨 Alert\n\n{}", format_status(&s))
                    };
                    last_level = s.level;
                    Some(m)
                } else if s.level != Level::Normal
                    && !repeat.is_zero()
                    && last_sent.elapsed() >= repeat
                {
                    Some(format!("🚨 Still not normal\n\n{}", format_status(&s)))
                } else if recovered {
                    Some("✅ fand is reachable again".to_string())
                } else {
                    None
                }
            }
            Ok(_) => None,
            Err(e) => {
                failures += 1;
                if failures == 2 && !unreachable_reported {
                    unreachable_reported = true;
                    Some(format!(
                        "❌ fand is not responding: {}",
                        esc(&format!("{e:#}"))
                    ))
                } else {
                    None
                }
            }
        };
        if let Some(text) = msg {
            last_sent = std::time::Instant::now();
            for &user in &cfg.allowed_users {
                if let Err(e) = bot
                    .send_message(ChatId(user as i64), &text)
                    .parse_mode(ParseMode::Html)
                    .await
                {
                    log::warn!("sending alert to {user}: {e}");
                }
            }
        }
    }
}

#[tokio::main]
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
    let text = std::fs::read_to_string(&args.config)
        .with_context(|| format!("reading {}", args.config.display()))?;
    let cfg: Config =
        toml::from_str(&text).with_context(|| format!("parsing {}", args.config.display()))?;
    if cfg.allowed_users.is_empty() {
        log::warn!("allowed_users is empty: the bot will only tell people their user id");
    }
    let bot = Bot::new(load_token(&cfg)?);
    bot.set_my_commands(Cmd::bot_commands())
        .await
        .context("registering commands with Telegram")?;
    let cfg = Arc::new(cfg);

    let alerts = tokio::spawn(alert_loop(bot.clone(), cfg.clone()));

    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .filter_command::<Cmd>()
                .endpoint(on_command),
        )
        .branch(Update::filter_callback_query().endpoint(on_button));
    log::info!("bot started");
    let mut dispatcher = Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![cfg])
        .enable_ctrlc_handler()
        .build();

    // The alert loop never returns on its own. If it does (a panic), exit with
    // an error so systemd restarts the whole bot instead of it silently
    // answering commands while no alerts are sent anymore.
    tokio::select! {
        _ = dispatcher.dispatch() => Ok(()),
        res = alerts => match res {
            Err(e) if e.is_panic() => bail!("alert loop panicked: {e}"),
            _ => bail!("alert loop stopped unexpectedly"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fan_args() {
        assert_eq!(
            parse_fan_args("60").unwrap(),
            Request::SetManual {
                percent: 60.0,
                for_secs: None
            }
        );
        assert_eq!(
            parse_fan_args("100% 30m").unwrap(),
            Request::SetManual {
                percent: 100.0,
                for_secs: Some(1800)
            }
        );
        assert!(parse_fan_args("").is_err());
        assert!(parse_fan_args("fast").is_err());
        assert!(parse_fan_args("50 soon").is_err());
    }

    #[test]
    fn policy_args() {
        assert_eq!(parse_policy_args(" ").unwrap(), Request::Status);
        assert_eq!(parse_policy_args("clear").unwrap(), Request::ClearPolicy);
        assert_eq!(
            parse_policy_args("cool 2h").unwrap(),
            Request::SetPolicy {
                name: "cool".into(),
                for_secs: Some(7200)
            }
        );
        assert!(parse_policy_args("cool soon").is_err());
    }
}
