//! What the proxy writes to standard error, one line per event.
//!
//! In `text` format each line reads as a sentence, `connection 3 logged in as alice to shop,
//! session <id>`, and is the same line the proxy has always written. In `json` format each line is
//! an object with the event's name and its facts as fields, which is what a log collector indexes:
//! `{"ts":1733400000.123,"level":"info","event":"login","connection":3,"role":"alice",...}`. The
//! sentence goes in `msg` as well.
//!
//! The format and the level are process-wide and can change while the proxy runs, which is how a
//! reload applies a new `[log]` section. A program that has a log of its own, as PostgreSQL has
//! for the agent's extension, sends the lines there with [`set_sink`].
//!
//! Every event is also counted by name, whatever the level, for the metrics (see [`counts`]).

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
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
static SINK: OnceLock<Sink> = OnceLock::new();

/// Takes each line in place of standard error: its level, the event's name and the line, in the
/// format [`set_format`] chose.
pub type Sink = fn(Level, &str, &str);

/// Sends every line to `sink` from now on, rather than to standard error. Only the first call
/// sets one, for as long as the process runs; the result says whether this call did.
pub fn set_sink(sink: Sink) -> bool {
    SINK.set(sink).is_ok()
}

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

/* Process-wide, as the level is: an event has no handle to a proxy or an agent. Where both run
in one process, as in the agent's tests, both counts are in it. */
static COUNTS: RwLock<BTreeMap<&'static str, AtomicU64>> = RwLock::new(BTreeMap::new());

/// Counts one event of the name `event`. [`event!`](crate::event) calls this.
#[doc(hidden)]
pub fn count(event: &'static str) {
    if let Some(n) = COUNTS.read().expect("not poisoned").get(event) {
        n.fetch_add(1, Ordering::Relaxed);
        return;
    }
    COUNTS
        .write()
        .expect("not poisoned")
        .entry(event)
        .or_default()
        .fetch_add(1, Ordering::Relaxed);
}

/// How many events of each name the process has had, whatever the level let through, by name.
pub fn counts() -> Vec<(&'static str, u64)> {
    COUNTS
        .read()
        .expect("not poisoned")
        .iter()
        .map(|(event, n)| (*event, n.load(Ordering::Relaxed)))
        .collect()
}

/// Writes one event. Use [`event!`](crate::event) rather than calling this.
#[doc(hidden)]
pub fn emit(level: Level, event: &str, fields: &[(&str, Value)], text: fmt::Arguments<'_>) {
    let line = if FORMAT.load(Ordering::Relaxed) == Format::Json as u8 {
        json_line(level, event, fields, &text.to_string())
    } else {
        text.to_string()
    };
    if let Some(sink) = SINK.get() {
        sink(level, event, &line);
        return;
    }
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
/// The event is counted whatever the level (see [`counts`]); nothing is formatted when the level
/// is not written.
#[macro_export]
macro_rules! event {
    ($level:ident, $event:literal, { $($key:ident : $value:expr),* $(,)? }, $($text:tt)+) => {{
        $crate::log::count($event);
        if $crate::log::enabled($crate::log::Level::$level) {
            $crate::log::emit(
                $crate::log::Level::$level,
                $event,
                &[$((stringify!($key), $crate::log::__json!($value))),*],
                format_args!($($text)+),
            );
        }
    }};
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

    static SUNK: std::sync::Mutex<Vec<(Level, String, String)>> = std::sync::Mutex::new(Vec::new());

    fn sink(level: Level, event: &str, line: &str) {
        SUNK.lock().unwrap().push((level, event.into(), line.into()));
    }

    #[test]
    fn sends_the_lines_to_a_sink_once_one_is_set() {
        assert!(set_sink(sink));
        assert!(!set_sink(|_, _, _| {}), "a second sink is refused");
        crate::event!(Warn, "sink_test", { n: 1 }, "the line for the sink");
        let sunk = SUNK.lock().unwrap();
        assert!(sunk.contains(&(Level::Warn, "sink_test".into(), "the line for the sink".into())));
    }

    #[test]
    fn counts_events_the_level_leaves_out() {
        let before = |name| counts().into_iter().find(|(e, _)| *e == name).map_or(0, |(_, n)| n);
        let n = before("count_test");
        crate::event!(Debug, "count_test", {}, "not written at the default level");
        crate::event!(Debug, "count_test", {}, "nor this");
        assert_eq!(before("count_test"), n + 2);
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
