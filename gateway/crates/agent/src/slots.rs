//! Tickets in a table of fixed size, the way the extension keeps them in shared memory: every
//! entry has the same shape and lives in memory the caller hands over, so the table needs no
//! allocation and no pointers. The caller holds the lock around each call and supplies the
//! clock. The rules are those of [`crate::token::Tickets`]: a ticket is taken once, for its role
//! and database, within [`TICKET_LIFETIME`].

use crate::token::TICKET_LIFETIME;

/// The longest ticket the table holds, in bytes. The proxy's are 43.
pub const MAX_TICKET: usize = 63;

/// The longest role or database name the table holds: PostgreSQL's own limit, `NAMEDATALEN - 1`.
pub const MAX_NAME: usize = 63;

/// The longest session id the table holds. The proxy's are UUIDs, 36 bytes.
pub const MAX_SESSION: usize = 39;

/// One entry of the table. An entry whose `expires` has passed is free, and zeroed memory is a
/// table of free entries.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Slot {
    /// When the ticket expires, in the caller's clock, in microseconds.
    expires: i64,
    ticket: [u8; MAX_TICKET + 1],
    role: [u8; MAX_NAME + 1],
    database: [u8; MAX_NAME + 1],
    session: [u8; MAX_SESSION + 1],
}

impl Slot {
    /// A free entry.
    pub const EMPTY: Slot = Slot {
        expires: 0,
        ticket: [0; MAX_TICKET + 1],
        role: [0; MAX_NAME + 1],
        database: [0; MAX_NAME + 1],
        session: [0; MAX_SESSION + 1],
    };
}

/// The lifetime of a ticket in microseconds.
const LIFETIME_US: i64 = TICKET_LIFETIME.as_micros() as i64;

/// Copies `value` into `field`, zero-padded. `false` when it does not fit, or holds a zero byte.
fn put(field: &mut [u8], value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() >= field.len() || bytes.contains(&0) {
        return false;
    }
    field.fill(0);
    field[..bytes.len()].copy_from_slice(bytes);
    true
}

/// The text in `field`, up to its first zero byte.
fn get(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

/// Keeps `ticket` for a login as `role` to `database` in `session`, in the first free entry,
/// `now` being the time in microseconds.
///
/// # Errors
///
/// When every entry holds a ticket that has not expired, or a value is too long for its field.
pub fn insert(
    slots: &mut [Slot],
    now: i64,
    ticket: &str,
    role: &str,
    database: &str,
    session: &str,
) -> Result<(), &'static str> {
    let slot = slots
        .iter_mut()
        .find(|slot| slot.expires <= now)
        .ok_or("the ticket table is full")?;
    let mut entry = Slot::EMPTY;
    if !(put(&mut entry.ticket, ticket)
        && put(&mut entry.role, role)
        && put(&mut entry.database, database)
        && put(&mut entry.session, session))
    {
        return Err("a ticket, name or session id is too long for the ticket table");
    }
    entry.expires = now + LIFETIME_US;
    *slot = entry;
    Ok(())
}

/// Uses `ticket` up, `now` being the time in microseconds, and returns the `authn_id` of its
/// session when it was issued for `role` and `database` and has not expired.
///
/// # Errors
///
/// Why the ticket does not let the login in, in the words [`crate::token::Tickets`] uses.
pub fn take(slots: &mut [Slot], now: i64, ticket: &str, role: &str, database: &str) -> Result<String, &'static str> {
    let slot = slots
        .iter_mut()
        .find(|slot| slot.expires != 0 && get(&slot.ticket) == ticket.as_bytes())
        .ok_or("the agent knows no such ticket")?;
    let entry = std::mem::replace(slot, Slot::EMPTY);
    if entry.expires <= now {
        return Err("the ticket has expired");
    }
    if get(&entry.role) != role.as_bytes() || get(&entry.database) != database.as_bytes() {
        return Err("the ticket is for another role or database");
    }
    Ok(format!(
        "postgrejs-gateway:{}",
        String::from_utf8_lossy(get(&entry.session))
    ))
}

/// How many tickets are waiting at `now`, in microseconds.
pub fn count(slots: &[Slot], now: i64) -> usize {
    slots.iter().filter(|slot| slot.expires > now).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000_000;

    #[test]
    fn lets_a_ticket_in_once_for_its_role_and_database() {
        let mut slots = [Slot::EMPTY; 4];
        insert(&mut slots, NOW, "t1", "alice", "shop", "8f0c").unwrap();
        insert(&mut slots, NOW, "t2", "alice", "shop", "8f0c").unwrap();
        assert_eq!(count(&slots, NOW), 2);
        assert_eq!(
            take(&mut slots, NOW + 1, "t1", "alice", "shop"),
            Ok("postgrejs-gateway:8f0c".into())
        );
        assert_eq!(
            take(&mut slots, NOW + 1, "t1", "alice", "shop"),
            Err("the agent knows no such ticket")
        );
        assert_eq!(
            take(&mut slots, NOW + 1, "t2", "bob", "shop"),
            Err("the ticket is for another role or database")
        );
        // Taken even when refused.
        assert_eq!(count(&slots, NOW + 1), 0);
        assert_eq!(
            take(&mut slots, NOW, "", "alice", "shop"),
            Err("the agent knows no such ticket")
        );
    }

    #[test]
    fn lets_no_ticket_in_after_its_lifetime() {
        let mut slots = [Slot::EMPTY; 1];
        insert(&mut slots, NOW, "t1", "alice", "shop", "8f0c").unwrap();
        assert_eq!(
            take(&mut slots, NOW + LIFETIME_US, "t1", "alice", "shop"),
            Err("the ticket has expired")
        );
    }

    #[test]
    fn refuses_a_ticket_when_full_until_one_expires() {
        let mut slots = [Slot::EMPTY; 2];
        insert(&mut slots, NOW, "t1", "alice", "shop", "s").unwrap();
        insert(&mut slots, NOW + 10, "t2", "alice", "shop", "s").unwrap();
        assert_eq!(
            insert(&mut slots, NOW + 20, "t3", "alice", "shop", "s"),
            Err("the ticket table is full")
        );
        // The first one's lifetime is over: its entry takes the new ticket.
        insert(&mut slots, NOW + LIFETIME_US, "t3", "alice", "shop", "s").unwrap();
        assert_eq!(count(&slots, NOW + LIFETIME_US), 2);
        assert!(take(&mut slots, NOW + LIFETIME_US, "t3", "alice", "shop").is_ok());
    }

    #[test]
    fn refuses_what_does_not_fit_its_field() {
        let mut slots = [Slot::EMPTY; 1];
        let long = "x".repeat(MAX_NAME + 1);
        let fits = "x".repeat(MAX_NAME);
        let too_long = Err("a ticket, name or session id is too long for the ticket table");
        assert_eq!(insert(&mut slots, NOW, "t1", &long, "shop", "s"), too_long);
        assert_eq!(insert(&mut slots, NOW, "t1", "alice", "sh\0p", "s"), too_long);
        assert_eq!(count(&slots, NOW), 0);
        insert(&mut slots, NOW, "t1", &fits, &fits, "s").unwrap();
        assert!(take(&mut slots, NOW, "t1", &fits, &fits).is_ok());
    }
}
