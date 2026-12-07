//! Telling when files change, so that a certificate renewed in place takes effect without a
//! signal. The files are read whole and hashed: a tool such as certbot, or Kubernetes swapping a
//! secret's symbolic link, may keep the size and the time, and reading the contents works the same
//! everywhere, Windows included. A certificate and its key are a few kilobytes.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

/// The files of one certificate (or of a CA), and what they held when last looked at.
#[derive(Debug, Clone, Default)]
pub struct Watched {
    paths: Vec<PathBuf>,
    seen: Option<u64>,
}

impl Watched {
    /// Watches `paths`, taking what they hold now as seen.
    pub fn new(paths: &[&Path]) -> Self {
        Self {
            paths: paths.iter().map(|p| p.to_path_buf()).collect(),
            seen: fingerprint(paths),
        }
    }

    /// Whether the files hold something else than when last seen, and takes it as seen. A file
    /// that cannot be read counts as unchanged, as it may be halfway through being replaced; the
    /// next look tells.
    pub fn changed(&mut self) -> bool {
        let paths: Vec<&Path> = self.paths.iter().map(PathBuf::as_path).collect();
        match fingerprint(&paths) {
            Some(now) if Some(now) != self.seen => {
                self.seen = Some(now);
                true
            }
            _ => false,
        }
    }

    /// Whether these are the files watched.
    pub fn watches(&self, paths: &[&Path]) -> bool {
        self.paths.len() == paths.len() && self.paths.iter().zip(paths).all(|(a, b)| a == b)
    }
}

/// A hash of what `paths` hold together, or `None` when one cannot be read.
fn fingerprint(paths: &[&Path]) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    for path in paths {
        std::fs::read(path).ok()?.hash(&mut hasher);
    }
    Some(hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_change_once() {
        let dir = std::env::temp_dir().join(format!("postgrejs-gateway-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, "one").unwrap();
        std::fs::write(&key, "key").unwrap();
        let mut watched = Watched::new(&[&cert, &key]);
        assert!(watched.watches(&[&cert, &key]));
        assert!(!watched.watches(&[&cert]));
        assert!(!watched.changed());

        std::fs::write(&cert, "two").unwrap();
        assert!(watched.changed());
        assert!(!watched.changed());

        // Halfway through a renewal the key is gone: nothing to tell until it is back.
        std::fs::remove_file(&key).unwrap();
        assert!(!watched.changed());
        std::fs::write(&key, "new key").unwrap();
        assert!(watched.changed());

        // The same bytes written again are no change.
        std::fs::write(&key, "new key").unwrap();
        assert!(!watched.changed());
    }

    #[test]
    fn sees_a_file_that_was_missing_at_first() {
        let path = std::env::temp_dir().join(format!("postgrejs-gateway-files-late-{}.pem", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut watched = Watched::new(&[&path]);
        assert!(!watched.changed());
        std::fs::write(&path, "now").unwrap();
        assert!(watched.changed());
    }
}
