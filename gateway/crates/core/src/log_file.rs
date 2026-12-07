//! A log file for a process with nowhere else to write, as a Windows service has no standard
//! error: [`start`] sends every line to the file from then on, each with the time and the level
//! in front, and starts a new file once the current one is over a size.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::log::{self, Level};

/// How large a file grows before the next one is started.
pub const LIMIT: u64 = 10 * 1024 * 1024;

/// How many full files are kept beside the current one: `<name>.1.log` is the newest of them.
pub const KEEP: u32 = 4;

static FILE: OnceLock<Mutex<Rotating>> = OnceLock::new();

/// Sends every log line to `path` from now on, starting a new file past [`LIMIT`] bytes and
/// keeping [`KEEP`] full ones. The directory is created if it is missing.
///
/// # Errors
///
/// When the file cannot be opened, or when the lines already go to a file or a sink.
pub fn start(path: &Path) -> Result<(), String> {
    let file =
        Rotating::open(path, LIMIT, KEEP).map_err(|e| format!("cannot write the log to {}: {e}", path.display()))?;
    if FILE.set(Mutex::new(file)).is_err() || !log::set_sink(write) {
        return Err("the log already goes somewhere else".into());
    }
    Ok(())
}

fn write(level: Level, _event: &str, line: &str) {
    if let Some(file) = FILE.get() {
        file.lock()
            .expect("not poisoned")
            .write_line(level, line, SystemTime::now());
    }
}

/// A log file that is renamed aside once it is over its limit, the older ones moving up a number.
struct Rotating {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    limit: u64,
    keep: u32,
}

impl Rotating {
    fn open(path: &Path, limit: u64, keep: u32) -> io::Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let written = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            written,
            limit,
            keep,
        })
    }

    /// Writes `line`, the time `now` and the level in front of it unless it is a JSON object,
    /// which has both.
    fn write_line(&mut self, level: Level, line: &str, now: SystemTime) {
        let text = if line.starts_with('{') {
            format!("{line}\n")
        } else {
            format!("{} {:<5} {line}\n", timestamp(now), level.as_str())
        };
        if self.written > 0 && self.written + text.len() as u64 > self.limit {
            self.rotate();
        }
        if let Some(file) = &mut self.file
            && file.write_all(text.as_bytes()).is_ok()
        {
            self.written += text.len() as u64;
        }
    }

    /* Closed before the renames, which Windows refuses for an open file. A rename that fails all
    the same, because a reader holds the file without letting it be moved, leaves the lines going
    to the same file, and the next try comes after another limit's worth of them. */
    fn rotate(&mut self) {
        self.file = None;
        for n in (1..self.keep).rev() {
            let from = self.numbered(n);
            if from.exists() {
                let _ = fs::rename(&from, self.numbered(n + 1));
            }
        }
        let renamed = self.keep > 0 && fs::rename(&self.path, self.numbered(1)).is_ok();
        let reopened = if renamed || self.keep == 0 {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.path)
        } else {
            OpenOptions::new().create(true).append(true).open(&self.path)
        };
        self.file = reopened.ok();
        self.written = 0;
    }

    /// `<dir>/<stem>.<n>.<extension>`, as `postgrejs-gateway.1.log`.
    fn numbered(&self, n: u32) -> PathBuf {
        let stem = self.path.file_stem().unwrap_or_default().to_string_lossy();
        let name = match self.path.extension() {
            Some(ext) => format!("{stem}.{n}.{}", ext.to_string_lossy()),
            None => format!("{stem}.{n}"),
        };
        self.path.with_file_name(name)
    }
}

/// `now` in UTC as `2026-12-07T15:04:05.123Z`.
fn timestamp(now: SystemTime) -> String {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Howard Hinnant's days_from_civil, backwards: the proleptic Gregorian date of a day number.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        since.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("postgrejs-log-file-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn writes_the_time_and_the_level_in_front_of_a_text_line() {
        let at = UNIX_EPOCH + Duration::from_millis(1_796_656_245_123);
        assert_eq!(timestamp(at), "2026-12-07T15:10:45.123Z");
        assert_eq!(timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            timestamp(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00.000Z"
        );

        let dir = dir("prefix");
        let path = dir.join("logs").join("p.log");
        let mut file = Rotating::open(&path, LIMIT, KEEP).unwrap();
        file.write_line(Level::Warn, "a sentence", at);
        file.write_line(Level::Info, r#"{"level":"info"}"#, at);
        drop(file);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "2026-12-07T15:10:45.123Z warn  a sentence\n{\"level\":\"info\"}\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn starts_a_new_file_past_the_limit_and_keeps_that_many_old_ones() {
        let dir = dir("rotate");
        let path = dir.join("p.log");
        let line = format!("{{{}}}", "x".repeat(48)); // 50 bytes with its newline
        let mut file = Rotating::open(&path, 120, 2).unwrap();
        for _ in 0..9 {
            file.write_line(Level::Info, &line, UNIX_EPOCH);
        }
        drop(file);
        let lines = |p: &Path| fs::read_to_string(p).map_or(0, |s| s.lines().count());
        // Two lines a file: 9 lines make p.log with one, and four full files, two of them kept.
        assert_eq!(lines(&path), 1);
        assert_eq!(lines(&dir.join("p.1.log")), 2);
        assert_eq!(lines(&dir.join("p.2.log")), 2);
        assert!(!dir.join("p.3.log").exists());

        // Opened again, it counts what the file holds already.
        let mut file = Rotating::open(&path, 120, 2).unwrap();
        file.write_line(Level::Info, &line, UNIX_EPOCH);
        file.write_line(Level::Info, &line, UNIX_EPOCH);
        drop(file);
        assert_eq!(lines(&path), 1);
        assert_eq!(lines(&dir.join("p.1.log")), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
