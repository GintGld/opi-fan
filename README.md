# opi-fan

Fan and temperature control for an Orange Pi 5 Plus with a Noctua NF-A4x10 5V PWM fan, in Rust.

```
fancore   library: thermal zones, sysfs PWM, tachometer, fan curve, PI controller, socket protocol, simulator
fand      daemon (root): control loop, safety levels, CSV log, Unix socket
fanctl    CLI client
fanbot    Telegram bot (unprivileged), talks to fand through the socket
```

Only `fand` touches hardware. `fanctl` and `fanbot` can only send a handful of fixed
commands (status, set speed, auto, policy, history), so a bug in the bot cannot do anything worse
than change the fan speed.

## Hardware this assumes

| Fan wire | Header pin | Notes |
|---|---|---|
| yellow +5 V | 4 | |
| black GND | 6 | |
| blue PWM | 7 | PWM14_M2, controller `febf0020.pwm`; `overlays=pwm14-m2` in `/boot/armbianEnv.txt` |
| green tach | 13 (or 11) | needs a pull-up: `tach-pullup` user overlay or 10 kΩ to pin 1. Optional |

## Build

On the Pi itself (simplest; the first release build takes several minutes):

```sh
curl https://sh.rustup.rs -sSf | sh
cargo build --release
```

## Install

```sh
sudo sh deploy/install.sh
sudo usermod -aG fan $USER          # log out and back in afterwards
sudo systemctl enable --now fand
fanctl status
```

`fand` reads `/etc/fand/fand.toml` (commented example in `deploy/fand.toml`).
When it stops for any reason, systemd runs `fan-failsafe.sh`, which puts the fan at 100 %.

## Telegram bot

1. In Telegram, talk to **@BotFather**, send `/newbot`, and copy the token.
2. `echo 'TOKEN' | sudo tee /etc/fanbot/token >/dev/null && sudo chmod 600 /etc/fanbot/token`
3. `sudo systemctl enable --now fanbot`, then send `/status` to your bot. It replies with
   your user id.
4. Put that id in `allowed_users` in `/etc/fanbot/fanbot.toml`, then
   `sudo systemctl restart fanbot`.

Commands: `/status` (with buttons, including 🤫 Quiet / ❄️ Cool), `/fan 60`, `/fan 100 30m`, `/auto`,
`/policy`, `/policy cool 2h`, `/policy clear`, `/history 180`.
Alerts are sent when the level changes, repeated every 15 min while it is not normal,
and when fand stops answering.

## fanctl

```sh
fanctl                     # status
fanctl set 60 --for 30m    # manual override with expiry
fanctl auto
fanctl policy              # which policy is active and why
fanctl policy cool --for 2h
fanctl policy --clear      # back to the schedule / default_policy
fanctl history -m 120      # sparklines of temperature and fan power
fanctl --json status
```

## How control works

Every 2 s fand reads all thermal zones and takes the maximum.

* **Policies** (`[policy.<name>]`) turn the smoothed maximum into a fan power:
  * `kind = "pi"`: a PI controller holding `target` °C within `min`..`max` %. The built-in
    `quiet` holds 65 °C at 20–60 % (the cap is lifted above `escape_above`); `cool` holds
    58 °C at 30–100 %. Switching policy, or leaving a manual override or a forced 100 %,
    continues from the current fan power instead of jumping.
  * `kind = "curve"`: `points` with linear interpolation. The fan speeds up immediately, but
    only slows down once it is `hysteresis` °C cooler, by at most `max_step_down` points per
    tick. Requests below `min_running` become either `min_running` or 0 %.
* **Which policy**, highest priority first: a safety level, a manual fan override
  (`fanctl set`), a policy chosen by hand (`fanctl policy`, held until the next schedule change
  unless given `--for`), the optional `[schedule]` (local time), then `default_policy`.
* **Levels** use the raw maximum: `warm` (≥ `force_full_at`) forces 100 % and ignores
  manual overrides, then `hot`, `critical`. Each is left only `level_hysteresis` °C below
  its threshold.
* **Faults**: 3 failed sensor reads in a row → `sensor_fault` (100 %). A failed PWM write,
  or (with the tach enabled) under 200 RPM at ≥ 30 % duty for 3 ticks → `fan_fault`.

## Enabling the tach later

Once `gpiomon -c gpiochip1 -e falling 7` shows pulses, uncomment `[tach]` in
`/etc/fand/fand.toml` and `sudo systemctl restart fand`. RPM then appears in the status,
the history and the bot, and stall detection turns on.

## Development without the Pi

```sh
cargo test --workspace
cargo run -p fand -- --mock --socket /tmp/fand.sock
cargo run -p fanctl -- --socket /tmp/fand.sock history
```

`--mock` uses a thermal model built from load sweeps on the real board (10 min idle, 10 min
full load, repeating; fake fan and tach), so the policies and alerts can be tried on any Linux
machine.

## Not done yet

* CPU frequency capping and cgroup throttling at `critical`
* Dead man's switch (healthchecks.io-style ping), for when the whole board freezes
* PNG graphs in the bot (`plotters`)
* systemd watchdog (`WatchdogSec` + `sd_notify`)
