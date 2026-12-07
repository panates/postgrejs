//! Durations as the configuration files and flags write them: `90s`, `10m`, `12h`.

use std::time::Duration;

/// Reads a duration such as `90s`, `10m` or `12h`.
///
/// # Errors
///
/// When `text` is not a whole number followed by `s`, `m` or `h`, or is zero.
pub fn parse(text: &str) -> Result<Duration, String> {
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len()));
    let n: u64 = number
        .parse()
        .map_err(|_| format!("{text} is not a duration such as 10m"))?;
    let seconds = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(format!("{text} is not a duration such as 10m: use s, m or h")),
    };
    if seconds == 0 {
        return Err("a duration must be longer than zero".to_string());
    }
    Ok(Duration::from_secs(seconds))
}

/// A duration as the file writes it, in the largest unit that divides it.
pub fn print(d: Duration) -> String {
    let s = d.as_secs();
    if s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else if s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}
