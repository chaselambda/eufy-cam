//! Console logger in the same format the Node services printed through winston,
//! so existing `journalctl | grep` habits (event names, JSON meta) keep working:
//!
//!   LEVEL [event] message {"meta":"json"}
//!
//! Timestamps are added only when LOG_TIMESTAMPS is set (journald stamps lines).

use serde_json::Value;
use std::io::Write;
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

fn show_timestamps() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var_os("LOG_TIMESTAMPS").is_some_and(|v| !v.is_empty()))
}

fn debug_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("LOG_LEVEL").is_ok_and(|v| v.eq_ignore_ascii_case("debug")))
}

pub fn write(level: Level, event: Option<&str>, message: &str, meta: Option<&Value>) {
    if level == Level::Debug && !debug_enabled() {
        return;
    }
    const GRAY: &str = "\x1b[90m";
    const CYAN: &str = "\x1b[36m";
    const RESET: &str = "\x1b[0m";
    let (color, name) = match level {
        Level::Debug => (RESET, "DEBUG"),
        Level::Info => ("\x1b[32m", "INFO"),
        Level::Warn => ("\x1b[33m", "WARN"),
        Level::Error => ("\x1b[31m", "ERROR"),
    };
    let mut line = String::with_capacity(128);
    if show_timestamps() {
        line.push_str(GRAY);
        line.push_str(&chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        line.push_str(RESET);
        line.push(' ');
    }
    line.push_str(color);
    line.push_str(name);
    line.push_str(RESET);
    line.push(' ');
    if let Some(ev) = event {
        line.push_str(CYAN);
        line.push('[');
        line.push_str(ev);
        line.push(']');
        line.push_str(RESET);
        line.push(' ');
    }
    line.push_str(message);
    if let Some(m) = meta {
        if m.as_object().is_some_and(|o| !o.is_empty()) {
            line.push(' ');
            line.push_str(&m.to_string());
        }
    }
    line.push('\n');
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(line.as_bytes());
    let _ = lock.flush();
}

#[macro_export]
macro_rules! info {
    ($msg:expr) => { $crate::log::write($crate::log::Level::Info, None, &$msg, None) };
    ($msg:expr, $meta:expr) => { $crate::log::write($crate::log::Level::Info, None, &$msg, Some(&$meta)) };
}
#[macro_export]
macro_rules! warn {
    ($msg:expr) => { $crate::log::write($crate::log::Level::Warn, None, &$msg, None) };
    ($msg:expr, $meta:expr) => { $crate::log::write($crate::log::Level::Warn, None, &$msg, Some(&$meta)) };
}
#[macro_export]
macro_rules! error {
    ($msg:expr) => { $crate::log::write($crate::log::Level::Error, None, &$msg, None) };
    ($msg:expr, $meta:expr) => { $crate::log::write($crate::log::Level::Error, None, &$msg, Some(&$meta)) };
}
#[macro_export]
macro_rules! debug {
    ($msg:expr) => { $crate::log::write($crate::log::Level::Debug, None, &$msg, None) };
    ($msg:expr, $meta:expr) => { $crate::log::write($crate::log::Level::Debug, None, &$msg, Some(&$meta)) };
}
/// Named event at info level, e.g. `event!("capture_start", "Starting capture process")`.
#[macro_export]
macro_rules! event {
    ($ev:expr, $msg:expr) => { $crate::log::write($crate::log::Level::Info, Some($ev), &$msg, None) };
    ($ev:expr, $msg:expr, $meta:expr) => { $crate::log::write($crate::log::Level::Info, Some($ev), &$msg, Some(&$meta)) };
}
