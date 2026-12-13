//! Logger setup shared by fand and fanbot.

use std::io::Write;

/// Log to stderr at `info` (override with `RUST_LOG`). Under systemd,
/// journald adds its own timestamp, and a `<N>` prefix tells it the priority
/// (`journalctl -p warning` works). Elsewhere, the usual format.
pub fn init() {
    let mut logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if stderr_is_journal() {
        logger.format(|buf, record| {
            let priority = match record.level() {
                log::Level::Error => 3,
                log::Level::Warn => 4,
                log::Level::Info => 6,
                log::Level::Debug | log::Level::Trace => 7,
            };
            // journald splits on newlines: prefix every line, or the rest
            // of a multi-line message (e.g. a TOML error) lands at info.
            for line in record.args().to_string().lines() {
                writeln!(buf, "<{priority}>{}: {line}", record.target())?;
            }
            Ok(())
        });
    }
    logger.init();
}

/// systemd sets `JOURNAL_STREAM=<dev>:<inode>` of the journal socket; it is
/// only ours if stderr really is that socket (not inherited by a child).
fn stderr_is_journal() -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(stream) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(m) = std::fs::metadata("/proc/self/fd/2") else {
        return false;
    };
    stream.to_str() == Some(format!("{}:{}", m.dev(), m.ino()).as_str())
}
