//! Secrets in the binaries' settings: passwords kept out of what is printed or logged, values
//! that may be given inline or in a file of their own, and files that other users can read.

use std::path::Path;

/// A connection string with its password, in either the URL or the key-value form, replaced by
/// `***`.
pub fn mask(url: &str) -> String {
    let mut out = url.to_string();
    if let Some(scheme_end) = out.find("://") {
        let start = scheme_end + 3;
        let authority_end = out[start..].find(['/', '?']).map_or(out.len(), |i| start + i);
        if let Some(at) = out[start..authority_end].rfind('@')
            && let Some(colon) = out[start..start + at].find(':')
        {
            out.replace_range(start + colon + 1..start + at, "***");
        }
    }
    let mut from = 0;
    while let Some(i) = out[from..].find("password=") {
        let value = from + i + "password=".len();
        let end = out[value..].find(['&', ' ']).map_or(out.len(), |j| value + j);
        out.replace_range(value..end, "***");
        from = value + 3;
    }
    out
}

/// Whether a connection string carries a password.
pub fn has_password(url: &str) -> bool {
    url.parse::<tokio_postgres::Config>()
        .is_ok_and(|c| c.get_password().is_some())
}

/// A secret given inline or in a file of its own, `key` and `key_file` in a configuration file.
/// The file's text is trimmed.
pub fn secret(inline: Option<&String>, file: Option<&Path>, key: &str, errors: &mut Vec<String>) -> Option<String> {
    match (inline, file) {
        (Some(_), Some(_)) => {
            errors.push(format!("{key}: give it or its _file, not both"));
            None
        }
        (Some(url), None) => Some(url.clone()),
        (None, Some(path)) => match std::fs::read_to_string(path) {
            Ok(text) => Some(text.trim().to_string()),
            Err(e) => {
                errors.push(format!("{key}_file: cannot read {}: {e}", path.display()));
                None
            }
        },
        (None, None) => None,
    }
}

/// Whether the group or everyone may read the file at `path`. Always `false` off Unix.
#[cfg(unix)]
pub fn readable_by_others(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o044 != 0)
}

/// Whether the group or everyone may read the file at `path`. Always `false` off Unix.
#[cfg(not(unix))]
pub fn readable_by_others(_: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_passwords_in_either_form() {
        assert_eq!(mask("postgres://u:s3cret@db:5432/app"), "postgres://u:***@db:5432/app");
        assert_eq!(mask("postgres://u@db/app"), "postgres://u@db/app");
        assert_eq!(
            mask("postgres://db/app?password=s3cret&x=1"),
            "postgres://db/app?password=***&x=1"
        );
        assert_eq!(mask("host=db password=s3cret user=u"), "host=db password=*** user=u");
        assert_eq!(mask("postgres://db/a@b"), "postgres://db/a@b");
    }
}
