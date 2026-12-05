//! What the proxy writes to standard error, one line per event.
//!
//! In `text` format each line reads as a sentence, `connection 3 logged in as alice to shop,
//! session <id>`, and is the same line the proxy has always written. In `json` format each line is
//! an object with the event's name and its facts as fields, which is what a log collector indexes:
//! `{"ts":1733400000.123,"level":"info","event":"login","connection":3,"role":"alice",...}`. The
//! sentence goes in `msg` as well.
//!
//! The format and the level are process-wide and can change while the proxy runs, which is how a
//! reload applies a new `[log]` section.

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

#[doc(hidden)]
pub use serde_json::json as __json;

/// How much is written: a level and every level more severe than it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Something failed that needs an operator: the state database is unreachable, say.
    Error = 0,
    /// Something was refused or went wrong for one client.
    Warn = 1,
    /// A connection opened, logged in or closed. The default.
    Info = 2,
    /// Detail for finding a problem.
    Debug = 3,
}

impl Level {
    /// The level's name as the configuration spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }
}

impl std::str::FromStr for Level {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "error" => Ok(Level::Error),
            "warn" => Ok(Level::Warn),
            "info" => Ok(Level::Info),
            "debug" => Ok(Level::Debug),
            _ => Err(format!("{s} is not a log level: use error, warn, info or debug")),
        }
    }
}

/// How each line is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A sentence per line.
    Text = 0,
    /// A JSON object per line.
    Json = 1,
}

impl Format {
    /// The format's name as the configuration spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Text => "text",
            Format::Json => "json",
        }
    }
}

impl std::str::FromStr for Format {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "text" => Ok(Format::Text),
            "json" => Ok(Format::Json),
            _ => Err(format!("{s} is not a log format: use text or json")),
        }
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static FORMAT: AtomicU8 = AtomicU8::new(Format::Text as u8);

/// Sets the level from now on.
pub fn set_level(level: Level) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Sets the format from now on.
pub fn set_format(format: Format) {
    FORMAT.store(format as u8, Ordering::Relaxed);
}

/// Whether an event of `level` is written.
pub fn enabled(level: Level) -> bool {
    level as u8 <= LEVEL.load(Ordering::Relaxed)
}

/// Writes one event. Use [`event!`](crate::event) rather than calling this.
#[doc(hidden)]
pub fn emit(level: Level, event: &str, fields: &[(&str, Value)], text: fmt::Arguments<'_>) {
    let line = if FORMAT.load(Ordering::Relaxed) == Format::Json as u8 {
        json_line(level, event, fields, &text.to_string())
    } else {
        text.to_string()
    };
    // One write per line, so lines from different tasks do not interleave.
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{line}");
}

fn json_line(level: Level, event: &str, fields: &[(&str, Value)], msg: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_millis() as f64) / 1000.0);
    let mut obj = Map::new();
    obj.insert("ts".into(), ts.into());
    obj.insert("level".into(), level.as_str().into());
    obj.insert("event".into(), event.into());
    for (k, v) in fields {
        obj.insert((*k).into(), v.clone());
    }
    obj.insert("msg".into(), msg.into());
    Value::Object(obj).to_string()
}

/// Writes an event at a level, with its name, its facts and the sentence the text format shows:
///
/// ```ignore
/// event!(Info, "login", { connection: id, role: user }, "connection {id} logged in as {user}");
/// ```
///
/// Nothing is formatted when the level is not written.
#[macro_export]
macro_rules! event {
    ($level:ident, $event:literal, { $($key:ident : $value:expr),* $(,)? }, $($text:tt)+) => {
        if $crate::log::enabled($crate::log::Level::$level) {
            $crate::log::emit(
                $crate::log::Level::$level,
                $event,
                &[$((stringify!($key), $crate::log::__json!($value))),*],
                format_args!($($text)+),
            );
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_facts_and_the_sentence_as_json() {
        let line = json_line(
            Level::Info,
            "login",
            &[("connection", 3.into()), ("role", "alice".into())],
            "connection 3 logged in as alice",
        );
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["level"], "info");
        assert_eq!(v["event"], "login");
        assert_eq!(v["connection"], 3);
        assert_eq!(v["role"], "alice");
        assert_eq!(v["msg"], "connection 3 logged in as alice");
        assert!(v["ts"].as_f64().unwrap() > 1.0e9);
    }

    #[test]
    fn reads_levels_and_formats() {
        assert_eq!("warn".parse::<Level>(), Ok(Level::Warn));
        assert!("loud".parse::<Level>().is_err());
        assert_eq!("json".parse::<Format>(), Ok(Format::Json));
        assert!("xml".parse::<Format>().is_err());
        assert!(Level::Error < Level::Debug);
    }
}
