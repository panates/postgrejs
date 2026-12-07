//! Which version of the tunnel protocol a proxy and an agent speak.
//!
//! Each side speaks every version from the oldest it still supports to its own newest. The agent
//! names both in its `hello`, and the proxy picks the highest version the two ranges share, so a
//! proxy upgraded before its agents keeps them working, and the other way round.

/// The newest version this build speaks.
pub const NEWEST: u16 = 1;

/// The oldest version this build still speaks.
pub const OLDEST: u16 = 1;

/// The highest version in both `oldest..=newest` and this build's range, or `None` when the two
/// do not meet.
pub fn negotiate(oldest: u16, newest: u16) -> Option<u16> {
    let high = newest.min(NEWEST);
    let low = oldest.max(OLDEST);
    (low <= high).then_some(high)
}

/// Why two ranges do not meet, for the `refused` message and the log.
pub fn mismatch(oldest: u16, newest: u16) -> String {
    if newest < OLDEST {
        format!(
            "the agent speaks tunnel versions up to {newest}, and this proxy {OLDEST} at the oldest: upgrade the agent"
        )
    } else {
        format!(
            "the agent speaks tunnel versions from {oldest}, and this proxy {NEWEST} at the newest: upgrade the proxy"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_highest_version_both_speak() {
        assert_eq!(negotiate(1, 1), Some(1));
        assert_eq!(negotiate(1, 5), Some(NEWEST));
        assert_eq!(negotiate(0, 1), Some(1));
        assert_eq!(negotiate(2, 5), None);
        assert_eq!(negotiate(0, 0), None);
        assert_eq!(negotiate(3, 2), None);
    }

    #[test]
    fn says_which_side_to_upgrade() {
        assert!(mismatch(0, 0).contains("upgrade the agent"));
        assert!(mismatch(2, 5).contains("upgrade the proxy"));
    }
}
