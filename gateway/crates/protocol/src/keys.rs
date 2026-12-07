//! Registration keys: what an agent presents to a proxy, and the file the proxy checks it against.
//!
//! The proxy never holds a key, only its SHA-256, each line of `registration_keys_file` reading
//!
//! ```text
//! # sha256 of the key, in hex                                      databases
//! 3f0c9a...e1  shop accounting
//! 9b2d41...07  *
//! ```
//!
//! A key admits only the databases on its line, `*` every database, so that a key given to one
//! team cannot register another team's database and receive its logins. Blank lines and lines
//! starting with `#` are skipped.

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};

/// What every key starts with, so that one found in a log or a repository can be recognised.
pub const KEY_PREFIX: &str = "pgak_";

/// The databases one key may register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// Every database.
    All,
    /// These, compared exactly.
    Only(Vec<String>),
}

impl Grant {
    /// Whether the key may register `database`.
    pub fn admits(&self, database: &str) -> bool {
        match self {
            Grant::All => true,
            Grant::Only(names) => names.iter().any(|n| n == database),
        }
    }
}

/// The keys of a registration key file, by their hash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keys {
    grants: HashMap<[u8; 32], Grant>,
}

impl Keys {
    /// Reads a registration key file.
    ///
    /// # Errors
    ///
    /// Every line that is not a 64-digit hex hash followed by databases, or `*` alone, and every
    /// hash given twice, each as `line <n>: <what is wrong>`.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let mut keys = Keys::default();
        let mut errors = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let n = i + 1;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut words = line.split_whitespace();
            let hash = words.next().expect("a line that is not empty has a word");
            let Some(hash) = parse_hex(hash) else {
                errors.push(format!("line {n}: {hash} is not the SHA-256 of a key in hex"));
                continue;
            };
            let databases: Vec<String> = words.map(str::to_string).collect();
            let grant = match databases.as_slice() {
                [] => {
                    errors.push(format!("line {n}: no databases; write * for every database"));
                    continue;
                }
                [all] if all == "*" => Grant::All,
                names if names.iter().any(|d| d == "*") => {
                    errors.push(format!("line {n}: * stands alone, without other databases"));
                    continue;
                }
                _ => Grant::Only(databases),
            };
            if keys.grants.insert(hash, grant).is_some() {
                errors.push(format!("line {n}: the same key is on an earlier line"));
            }
        }
        if errors.is_empty() { Ok(keys) } else { Err(errors) }
    }

    /// The databases `key` may register, or `None` when it is not in the file.
    pub fn find(&self, key: &str) -> Option<&Grant> {
        self.find_hash(&hash(key))
    }

    /// [`Self::find`] by the key's [`hash`], which is what a proxy keeps of a connected agent's
    /// key, to check it again when the file is reloaded.
    pub fn find_hash(&self, hash: &[u8; 32]) -> Option<&Grant> {
        self.grants.get(hash)
    }

    /// How many keys the file holds.
    pub fn len(&self) -> usize {
        self.grants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }
}

/// A new random key: [`KEY_PREFIX`] and 32 random bytes in base64url.
pub fn generate() -> String {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system's random source works");
    format!("{KEY_PREFIX}{}", B64.encode(bytes))
}

/// The line of a registration key file that admits `key` to `databases` (`["*"]` for all).
pub fn file_line(key: &str, databases: &[&str]) -> String {
    let hex: String = hash(key).iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}  {}", databases.join(" "))
}

/// The SHA-256 of a key, as the file holds it.
pub fn hash(key: &str) -> [u8; 32] {
    digest(&SHA256, key.as_bytes())
        .as_ref()
        .try_into()
        .expect("SHA-256 is 32 bytes")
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
    fn admits_a_key_to_the_databases_on_its_line() {
        let shop = generate();
        let all = generate();
        let text = format!(
            "# keys\n\n{}\n  {}  \n",
            file_line(&shop, &["shop", "accounting"]),
            file_line(&all, &["*"])
        );
        let keys = Keys::parse(&text).unwrap();
        assert_eq!(keys.len(), 2);
        let grant = keys.find(&shop).unwrap();
        assert!(grant.admits("shop") && grant.admits("accounting"));
        assert!(!grant.admits("hr") && !grant.admits("Shop"));
        assert!(keys.find(&all).unwrap().admits("hr"));
        assert_eq!(keys.find(&generate()), None);
        assert_eq!(keys.find(&shop[..shop.len() - 1]), None);
        assert_eq!(keys.find_hash(&hash(&shop)), Some(grant));
    }

    #[test]
    fn makes_keys_that_differ_and_say_what_they_are() {
        let (a, b) = (generate(), generate());
        assert_ne!(a, b);
        assert!(a.starts_with(KEY_PREFIX));
        assert_eq!(a.len(), KEY_PREFIX.len() + 43);
        let line = file_line(&a, &["shop"]);
        assert!(!line.contains(&a[KEY_PREFIX.len()..]));
        assert_eq!(line.split_whitespace().next().unwrap().len(), 64);
    }

    #[test]
    fn reports_every_bad_line() {
        let key = generate();
        let good = file_line(&key, &["shop"]);
        let text = format!(
            "{good}\nnot-a-hash shop\n{}\n{} * shop\n{good}\n{}  shop\n",
            &good[..64],
            &good[..64],
            "zz".repeat(32)
        );
        let errors = Keys::parse(&text).unwrap_err();
        assert_eq!(
            errors,
            [
                "line 2: not-a-hash is not the SHA-256 of a key in hex",
                "line 3: no databases; write * for every database",
                "line 4: * stands alone, without other databases",
                "line 5: the same key is on an earlier line",
                &format!("line 6: {} is not the SHA-256 of a key in hex", "zz".repeat(32)),
            ]
        );
        assert!(Keys::parse("").unwrap().is_empty());
    }
}
