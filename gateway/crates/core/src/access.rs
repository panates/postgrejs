//! Access tokens the proxy makes: a login that presents one gets in as the role it was made for,
//! with no password (docs/decisions/gateway.md, "Access tokens").
//!
//! The proxy never holds a token, only its SHA-256, each line of the access token file
//! (`[access] tokens_file`) reading
//!
//! ```text
//! # sha256 of the token, in hex                                    role   databases     expires
//! 5c1e7a...9d  kiosk  shop,accounting  2027-03-07
//! 0b9f3c...41  report  *
//! ```
//!
//! The databases are separated by commas, `*` for every database. The expiry is a date in UTC,
//! the last day the token works, and may be left out. Blank lines and lines starting with `#` are
//! skipped.

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};

/// What every access token starts with, so that one found in a log or a repository can be
/// recognised.
pub const TOKEN_PREFIX: &str = "pgat_";

/// What one access token admits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// The role the token logs in as.
    pub role: String,
    /// The databases it may log in to, `None` for every one.
    pub databases: Option<Vec<String>>,
    /// The last day it works, in days since 1970-01-01 (UTC); `None` when it does not expire.
    pub expires: Option<i64>,
}

/// Why an access token does not get a login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// It is not in the file.
    Unknown,
    /// Its last day has passed.
    Expired,
    /// It does not admit the database the login names.
    Database,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refusal::Unknown => "unknown access token",
            Refusal::Expired => "expired access token",
            Refusal::Database => "the access token does not admit this database",
        })
    }
}

/// The tokens of an access token file, by their hash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessTokens {
    grants: HashMap<[u8; 32], Grant>,
}

impl AccessTokens {
    /// Reads an access token file.
    ///
    /// # Errors
    ///
    /// Every line that is not a 64-digit hex hash, a role, databases and an optional date, and
    /// every hash given twice, each as `line <n>: <what is wrong>`.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let mut tokens = AccessTokens::default();
        let mut errors = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let n = i + 1;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            match parse_line(line) {
                Ok((hash, grant)) => {
                    if tokens.grants.insert(hash, grant).is_some() {
                        errors.push(format!("line {n}: the same token is on an earlier line"));
                    }
                }
                Err(e) => errors.push(format!("line {n}: {e}")),
            }
        }
        if errors.is_empty() { Ok(tokens) } else { Err(errors) }
    }

    /// What `token` admits, or `None` when it is not in the file.
    pub fn find(&self, token: &str) -> Option<&Grant> {
        self.grants.get(&hash(token))
    }

    /// The role `token` logs in to `database` as on day `today` (days since 1970-01-01, UTC).
    ///
    /// # Errors
    ///
    /// [`Refusal`] says why it does not.
    pub fn check(&self, token: &str, database: &str, today: i64) -> Result<&Grant, Refusal> {
        let grant = self.find(token).ok_or(Refusal::Unknown)?;
        if grant.expires.is_some_and(|last| today > last) {
            return Err(Refusal::Expired);
        }
        if !grant.admits(database) {
            return Err(Refusal::Database);
        }
        Ok(grant)
    }

    /// Whether the file holds the token with this hash.
    pub fn contains_hash(&self, hash: &[u8; 32]) -> bool {
        self.grants.contains_key(hash)
    }

    /// How many tokens the file holds.
    pub fn len(&self) -> usize {
        self.grants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }
}

impl Grant {
    /// Whether the token may log in to `database`.
    pub fn admits(&self, database: &str) -> bool {
        match &self.databases {
            None => true,
            Some(names) => names.iter().any(|n| n == database),
        }
    }
}

fn parse_line(line: &str) -> Result<([u8; 32], Grant), String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let hash = parse_hex(words[0]).ok_or_else(|| format!("{} is not the SHA-256 of a token in hex", words[0]))?;
    let (role, databases, expires) = match words[1..] {
        [role, databases] => (role, databases, None),
        [role, databases, expires] => (role, databases, Some(expires)),
        [] | [_] => return Err("a token needs a role and its databases; write * for every database".into()),
        _ => return Err("too many fields: a role, its databases separated by commas, and a date".into()),
    };
    let databases = match databases {
        "*" => None,
        list => {
            let names: Vec<String> = list.split(',').map(str::to_string).collect();
            if names.iter().any(|n| n.is_empty() || n == "*") {
                return Err(format!(
                    "{list} is not a list of databases: separate them with commas, or write * alone"
                ));
            }
            Some(names)
        }
    };
    let expires = match expires {
        Some(date) => Some(parse_date(date).ok_or_else(|| format!("{date} is not a date such as 2027-03-07"))?),
        None => None,
    };
    let grant = Grant {
        role: role.to_string(),
        databases,
        expires,
    };
    Ok((hash, grant))
}

/// A new random token: [`TOKEN_PREFIX`] and 32 random bytes in base64url.
pub fn generate() -> String {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system's random source works");
    format!("{TOKEN_PREFIX}{}", B64.encode(bytes))
}

/// The line of an access token file that lets `token` log in as `role` to `databases` (`["*"]`
/// for all) until the end of day `expires`.
pub fn file_line(token: &str, role: &str, databases: &[&str], expires: Option<i64>) -> String {
    let hex: String = hash(token).iter().map(|b| format!("{b:02x}")).collect();
    let mut line = format!("{hex}  {role}  {}", databases.join(","));
    if let Some(day) = expires {
        line.push_str("  ");
        line.push_str(&format_date(day));
    }
    line
}

/// The SHA-256 of a token, as the file holds it.
pub fn hash(token: &str) -> [u8; 32] {
    digest(&SHA256, token.as_bytes())
        .as_ref()
        .try_into()
        .expect("SHA-256 is 32 bytes")
}

/// Today, in days since 1970-01-01 (UTC).
pub fn today() -> i64 {
    (crate::token::unix_now() / 86_400) as i64
}

/// Reads when a new token expires: a number of days from `today`, such as `90d`, or a date such
/// as `2027-03-07`.
///
/// # Errors
///
/// When `text` is neither, or names a day before `today`.
pub fn parse_expiry(text: &str, today: i64) -> Result<i64, String> {
    let day = match text.strip_suffix('d').and_then(|n| n.parse::<i64>().ok()) {
        Some(n) if n > 0 => today + n,
        Some(_) => return Err("a token must work for at least a day".into()),
        None => parse_date(text)
            .ok_or_else(|| format!("{text} is neither a number of days such as 90d nor a date such as 2027-03-07"))?,
    };
    if day < today {
        return Err(format!("{text} has already passed"));
    }
    Ok(day)
}

/// A date such as `2027-03-07` in days since 1970-01-01.
pub fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    let (y, m, d): (i64, u32, u32) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// Day `day` since 1970-01-01 as a date such as `2027-03-07`.
pub fn format_date(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/* Howard Hinnant's algorithms for the proleptic Gregorian calendar
(https://howardhinnant.github.io/date_algorithms.html): exact for every date a token can carry,
and no date crate for two functions. */
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn parse_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_a_token_as_its_role_to_its_databases_until_its_last_day() {
        let kiosk = generate();
        let report = generate();
        let last = parse_date("2027-03-07").unwrap();
        let text = format!(
            "# tokens\n\n{}\n  {}  \n",
            file_line(&kiosk, "kiosk", &["shop", "accounting"], Some(last)),
            file_line(&report, "report", &["*"], None)
        );
        let tokens = AccessTokens::parse(&text).unwrap();
        assert_eq!(tokens.len(), 2);
        let grant = tokens.check(&kiosk, "accounting", last).unwrap();
        assert_eq!(grant.role, "kiosk");
        assert_eq!(tokens.check(&kiosk, "hr", last), Err(Refusal::Database));
        assert_eq!(tokens.check(&kiosk, "shop", last + 1), Err(Refusal::Expired));
        assert_eq!(tokens.check(&report, "hr", last + 10_000).unwrap().role, "report");
        assert_eq!(tokens.check(&generate(), "shop", last), Err(Refusal::Unknown));
        assert_eq!(
            tokens.check(&kiosk[..kiosk.len() - 1], "shop", last),
            Err(Refusal::Unknown)
        );
        assert!(tokens.contains_hash(&hash(&kiosk)));
    }

    #[test]
    fn makes_tokens_that_differ_and_say_what_they_are() {
        let (a, b) = (generate(), generate());
        assert_ne!(a, b);
        assert!(a.starts_with(TOKEN_PREFIX));
        assert_eq!(a.len(), TOKEN_PREFIX.len() + 43);
        let line = file_line(&a, "kiosk", &["shop"], None);
        assert!(!line.contains(&a[TOKEN_PREFIX.len()..]));
        assert_eq!(line.split_whitespace().collect::<Vec<_>>()[1..], ["kiosk", "shop"]);
    }

    #[test]
    fn reports_every_bad_line() {
        let token = generate();
        let good = file_line(&token, "kiosk", &["shop"], None);
        let hex = &good[..64];
        let text = format!(
            "{good}\nnot-a-hash kiosk shop\n{hex}\n{hex} kiosk\n{hex} kiosk shop,,hr\n{hex} kiosk *,shop\n\
             {hex} kiosk shop 2027-02-30\n{hex} kiosk shop 2027-03-07 extra\n{good}\n"
        );
        let errors = AccessTokens::parse(&text).unwrap_err();
        assert_eq!(
            errors,
            [
                "line 2: not-a-hash is not the SHA-256 of a token in hex",
                "line 3: a token needs a role and its databases; write * for every database",
                "line 4: a token needs a role and its databases; write * for every database",
                "line 5: shop,,hr is not a list of databases: separate them with commas, or write * alone",
                "line 6: *,shop is not a list of databases: separate them with commas, or write * alone",
                "line 7: 2027-02-30 is not a date such as 2027-03-07",
                "line 8: too many fields: a role, its databases separated by commas, and a date",
                "line 9: the same token is on an earlier line",
            ]
        );
        assert!(AccessTokens::parse("").unwrap().is_empty());
    }

    #[test]
    fn counts_days_as_the_calendar_does() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2000-03-01"), Some(11_017));
        assert_eq!(parse_date("2024-02-29"), Some(19_782));
        assert_eq!(parse_date("2023-02-29"), None);
        assert_eq!(parse_date("2027-3-07"), None);
        assert_eq!(parse_date("2027-13-01"), None);
        for day in [-1, 0, 59, 60, 11_016, 19_782, 20_884, 50_000] {
            assert_eq!(parse_date(&format_date(day)), Some(day), "{day}");
        }
    }

    #[test]
    fn reads_an_expiry_as_days_or_a_date() {
        let today = parse_date("2026-12-07").unwrap();
        assert_eq!(parse_expiry("90d", today).map(format_date), Ok("2027-03-07".into()));
        assert_eq!(
            parse_expiry("2027-03-07", today).map(format_date),
            Ok("2027-03-07".into())
        );
        assert_eq!(parse_expiry("2026-12-07", today), Ok(today));
        assert!(parse_expiry("0d", today).is_err());
        assert!(
            parse_expiry("2026-12-06", today)
                .unwrap_err()
                .contains("already passed")
        );
        assert!(parse_expiry("soon", today).is_err());
    }
}
