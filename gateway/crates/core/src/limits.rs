//! Limits at the relay: how many connections it holds open and how many new ones a second it
//! accepts, each in all and from one address, and how many connections one role may hold open on
//! this proxy.
//!
//! A connection holds its place among the open ones from the moment it is accepted until it
//! closes, the TLS handshake and a connection that never sends anything included. One over a cap
//! is dropped as soon as it is accepted, so that a host cannot take every file descriptor the
//! proxy has. Behind a balancer the client's address is known only from the PROXY protocol header
//! or the handshake's `X-Forwarded-For`; until then the connection counts in all alone.
//!
//! The rates are token buckets that hold a second's worth of connections, so a burst of `n` is let
//! through at once and then `n` a second. A connection over a rate is dropped as soon as it is
//! accepted, before its TLS handshake, which is the work a flood would make the proxy do. Each proxy
//! counts on its own: behind a load balancer that hides the client's address every connection
//! comes from the balancer's, and the limit per address is then a second limit in all.
//!
//! A role over its limit is refused once its `StartupMessage` names it, before the proxy connects
//! anywhere, with the `53300` PostgreSQL sends when a role has too many connections. A connection
//! holds its place from then until it closes, a login still in progress included. A role is counted
//! on each server apart, as PostgreSQL counts it: `alice` on two servers is two roles.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The limits in effect. `None` is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    /// Connections the relay holds open, from every address together.
    pub connections: Option<u32>,
    /// Connections the relay holds open from one address.
    pub connections_per_address: Option<u32>,
    /// Connections one role of one server may hold open on this proxy.
    pub connections_per_role: Option<u32>,
    /// New connections a second, from every address together.
    pub handshakes_per_second: Option<u32>,
    /// New connections a second from one address.
    pub handshakes_per_second_per_address: Option<u32>,
}

/// Why [`Limiter::admit`] refused a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Its address went over `handshakes_per_second_per_address`.
    Address(u32),
    /// The proxy went over `handshakes_per_second`.
    All(u32),
    /// Its address holds `connections_per_address` open already.
    OpenAddress(u32),
    /// The relay holds `connections` open already.
    OpenAll(u32),
}

/// What [`Limiter::admit`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Admitted,
    /// Refused; `first` when the limit was not refusing the connection before it, which is when a
    /// log line is worth writing.
    Refused {
        why: Refusal,
        first: bool,
    },
}

/// Counts connections against [`Limits`] that can change while the relay runs.
#[derive(Debug, Default)]
pub struct Limiter {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    limits: Limits,
    all: Bucket,
    by_address: HashMap<IpAddr, Bucket>,
    /// By server, then role.
    roles: HashMap<(String, String), u32>,
    pruned: Option<Instant>,
    /// Connections open, and whether the cap in all refused the last one.
    open: u32,
    refusing_open: bool,
    /// Connections open by address, for the addresses with one open.
    open_by_address: HashMap<IpAddr, OpenFrom>,
}

#[derive(Debug, Default)]
struct OpenFrom {
    open: u32,
    refusing: bool,
}

impl State {
    /// Counts one more connection open from `address`: `Err` with whether this is the first
    /// refusal in a row when the address holds its cap already.
    fn open_from(&mut self, address: IpAddr) -> Result<(), (Refusal, bool)> {
        let limit = self.limits.connections_per_address;
        let from = self.open_by_address.entry(address).or_default();
        if let Some(limit) = limit
            && from.open >= limit
        {
            let first = !from.refusing;
            from.refusing = true;
            return Err((Refusal::OpenAddress(limit), first));
        }
        from.open += 1;
        from.refusing = false;
        Ok(())
    }
}

/// A token bucket of one second's worth.
#[derive(Debug, Default)]
struct Bucket {
    /// Tokens left at `at`; `None` before the first connection, when the bucket is full.
    tokens: Option<f64>,
    at: Option<Instant>,
    refusing: bool,
}

impl Bucket {
    /// Takes a token at `rate` a second: `Ok` when there was one, `Err(first)` when not.
    fn take(&mut self, rate: u32, now: Instant) -> Result<(), bool> {
        let rate = f64::from(rate);
        let elapsed = self.at.map_or(0.0, |at| now.duration_since(at).as_secs_f64());
        let tokens = self.tokens.map_or(rate, |t| (t + elapsed * rate).min(rate));
        self.at = Some(now);
        if tokens >= 1.0 {
            self.tokens = Some(tokens - 1.0);
            self.refusing = false;
            Ok(())
        } else {
            self.tokens = Some(tokens);
            let first = !self.refusing;
            self.refusing = true;
            Err(first)
        }
    }

    /// Whether a second has passed since the last connection, so the bucket is full again and
    /// need not be kept.
    fn is_full(&self, now: Instant) -> bool {
        self.at
            .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1))
    }
}

impl Limiter {
    /// A limiter with no limits.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The limits in effect.
    pub fn limits(&self) -> Limits {
        self.state.lock().expect("not poisoned").limits
    }

    /// Applies `limits` from the next connection on. Connections already open keep their place
    /// even when a role now holds more than its new limit.
    pub fn set_limits(&self, limits: Limits) {
        self.state.lock().expect("not poisoned").limits = limits;
    }

    /// Whether a connection just accepted from `address` may go on, against both rates.
    pub fn admit(&self, address: IpAddr) -> Admission {
        self.admit_at(Some(address), true, Instant::now())
    }

    /// [`Limiter::admit`] against the rate in all alone, for a connection whose client is known
    /// only later, from the handshake's `X-Forwarded-For`.
    pub fn admit_all(&self) -> Admission {
        self.admit_at(None, true, Instant::now())
    }

    /// [`Limiter::admit`] against the rate per address alone, once the client is known.
    pub fn admit_address(&self, address: IpAddr) -> Admission {
        self.admit_at(Some(address), false, Instant::now())
    }

    fn admit_at(&self, address: Option<IpAddr>, all_too: bool, now: Instant) -> Admission {
        let mut state = self.state.lock().expect("not poisoned");
        let State {
            limits,
            all,
            by_address,
            pruned,
            ..
        } = &mut *state;
        if pruned.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1)) {
            by_address.retain(|_, bucket| !bucket.is_full(now));
            *pruned = Some(now);
        }
        if let (Some(rate), Some(address)) = (limits.handshakes_per_second_per_address, address)
            && let Err(first) = by_address.entry(address).or_default().take(rate, now)
        {
            return Admission::Refused {
                why: Refusal::Address(rate),
                first,
            };
        }
        if let Some(rate) = limits.handshakes_per_second.filter(|_| all_too)
            && let Err(first) = all.take(rate, now)
        {
            return Admission::Refused {
                why: Refusal::All(rate),
                first,
            };
        }
        Admission::Admitted
    }

    /// A place among the open connections for one just accepted from `address`, or from a
    /// client not known yet when `None`, held until the returned slot is dropped. `Err` with why,
    /// and whether this is the first refusal in a row, when a cap is reached.
    pub fn enter(self: &Arc<Self>, address: Option<IpAddr>) -> Result<Arc<ConnectionSlot>, (Refusal, bool)> {
        let mut state = self.state.lock().expect("not poisoned");
        if let Some(limit) = state.limits.connections
            && state.open >= limit
        {
            let first = !state.refusing_open;
            state.refusing_open = true;
            return Err((Refusal::OpenAll(limit), first));
        }
        if let Some(address) = address {
            state.open_from(address)?;
        }
        state.open += 1;
        state.refusing_open = false;
        Ok(Arc::new(ConnectionSlot {
            limiter: self.clone(),
            address: Mutex::new(address),
        }))
    }

    /// How many connections are open: in all, and from `address`.
    pub fn open(&self, address: IpAddr) -> (u32, u32) {
        let state = self.state.lock().expect("not poisoned");
        (
            state.open,
            state.open_by_address.get(&address).map_or(0, |from| from.open),
        )
    }

    /// A place for one connection of `role` on `server`, held until the returned guard is
    /// dropped; `Err` with the limit when the role already holds that many there.
    pub fn enter_role(self: &Arc<Self>, server: &str, role: &str) -> Result<RoleSlot, u32> {
        let mut state = self.state.lock().expect("not poisoned");
        let limit = state.limits.connections_per_role;
        let key = (server.to_string(), role.to_string());
        let held = state.roles.entry(key.clone()).or_insert(0);
        if let Some(limit) = limit
            && *held >= limit
        {
            return Err(limit);
        }
        *held += 1;
        Ok(RoleSlot {
            limiter: self.clone(),
            key,
        })
    }

    /// How many connections `role` holds on `server`.
    pub fn held_by(&self, server: &str, role: &str) -> u32 {
        self.state
            .lock()
            .expect("not poisoned")
            .roles
            .get(&(server.to_string(), role.to_string()))
            .copied()
            .unwrap_or(0)
    }
}

/// One connection's place among the open connections. Dropping the last handle gives it back.
#[derive(Debug)]
pub struct ConnectionSlot {
    limiter: Arc<Limiter>,
    address: Mutex<Option<IpAddr>>,
}

impl ConnectionSlot {
    /// Counts the connection against `address` too, once the client behind a balancer is known.
    /// A connection counted against an address already stays with it.
    pub fn place(&self, address: IpAddr) -> Result<(), (Refusal, bool)> {
        let mut placed = self.address.lock().expect("not poisoned");
        if placed.is_some() {
            return Ok(());
        }
        self.limiter.state.lock().expect("not poisoned").open_from(address)?;
        *placed = Some(address);
        Ok(())
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let address = *self.address.get_mut().expect("not poisoned");
        let mut state = self.limiter.state.lock().expect("not poisoned");
        state.open -= 1;
        if let Some(address) = address
            && let Some(from) = state.open_by_address.get_mut(&address)
        {
            from.open -= 1;
            if from.open == 0 {
                state.open_by_address.remove(&address);
            }
        }
    }
}

/// One connection's place under its role's limit. Dropping it gives the place back.
#[derive(Debug)]
pub struct RoleSlot {
    limiter: Arc<Limiter>,
    key: (String, String),
}

impl Drop for RoleSlot {
    fn drop(&mut self) {
        let mut state = self.limiter.state.lock().expect("not poisoned");
        if let Some(held) = state.roles.get_mut(&self.key) {
            *held -= 1;
            if *held == 0 {
                state.roles.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));

    fn limiter(limits: Limits) -> Arc<Limiter> {
        let limiter = Limiter::new();
        limiter.set_limits(limits);
        limiter
    }

    #[test]
    fn admits_everything_without_limits() {
        let limiter = Limiter::new();
        let now = Instant::now();
        for _ in 0..1000 {
            assert_eq!(limiter.admit_at(Some(A), true, now), Admission::Admitted);
        }
        // Nothing is kept for an address while there is no limit on it.
        assert!(limiter.state.lock().unwrap().by_address.is_empty());
    }

    #[test]
    fn lets_a_seconds_worth_through_from_one_address_and_then_refills() {
        let limiter = limiter(Limits {
            handshakes_per_second_per_address: Some(3),
            ..Limits::default()
        });
        let now = Instant::now();
        for _ in 0..3 {
            assert_eq!(limiter.admit_at(Some(A), true, now), Admission::Admitted);
        }
        let refused = |first| Admission::Refused {
            why: Refusal::Address(3),
            first,
        };
        assert_eq!(limiter.admit_at(Some(A), true, now), refused(true));
        assert_eq!(limiter.admit_at(Some(A), true, now), refused(false));
        // Another address has a bucket of its own.
        assert_eq!(limiter.admit_at(Some(B), true, now), Admission::Admitted);
        // A third of a second brings one token back at 3 a second.
        let later = now + Duration::from_millis(334);
        assert_eq!(limiter.admit_at(Some(A), true, later), Admission::Admitted);
        assert_eq!(limiter.admit_at(Some(A), true, later), refused(true));
    }

    #[test]
    fn caps_every_address_together() {
        let limiter = limiter(Limits {
            handshakes_per_second: Some(2),
            handshakes_per_second_per_address: Some(10),
            ..Limits::default()
        });
        let now = Instant::now();
        assert_eq!(limiter.admit_at(Some(A), true, now), Admission::Admitted);
        assert_eq!(limiter.admit_at(Some(B), true, now), Admission::Admitted);
        assert_eq!(
            limiter.admit_at(Some(A), true, now),
            Admission::Refused {
                why: Refusal::All(2),
                first: true
            }
        );
    }

    #[test]
    fn checks_one_rate_at_a_time_for_a_client_known_later() {
        let limiter = limiter(Limits {
            handshakes_per_second: Some(1),
            handshakes_per_second_per_address: Some(1),
            ..Limits::default()
        });
        let now = Instant::now();
        // The balancer's connection counts against the rate in all only...
        assert_eq!(limiter.admit_at(None, true, now), Admission::Admitted);
        assert!(matches!(
            limiter.admit_at(None, true, now),
            Admission::Refused {
                why: Refusal::All(1),
                ..
            }
        ));
        // ...and the client, once known, against its own alone.
        assert_eq!(limiter.admit_at(Some(A), false, now), Admission::Admitted);
        assert!(matches!(
            limiter.admit_at(Some(A), false, now),
            Admission::Refused {
                why: Refusal::Address(1),
                ..
            }
        ));
        assert_eq!(limiter.admit_at(Some(B), false, now), Admission::Admitted);
    }

    #[test]
    fn forgets_an_address_a_second_after_its_last_connection() {
        let limiter = limiter(Limits {
            handshakes_per_second_per_address: Some(1),
            ..Limits::default()
        });
        let now = Instant::now();
        limiter.admit_at(Some(A), true, now);
        limiter.admit_at(Some(B), true, now + Duration::from_millis(500));
        assert_eq!(limiter.state.lock().unwrap().by_address.len(), 2);
        limiter.admit_at(Some(B), true, now + Duration::from_millis(1100));
        let kept: Vec<IpAddr> = limiter.state.lock().unwrap().by_address.keys().copied().collect();
        assert_eq!(kept, [B]);
    }

    #[test]
    fn holds_an_open_connections_place_until_it_closes() {
        let limiter = limiter(Limits {
            connections: Some(3),
            connections_per_address: Some(2),
            ..Limits::default()
        });
        let a1 = limiter.enter(Some(A)).unwrap();
        let a2 = limiter.enter(Some(A)).unwrap();
        assert_eq!(limiter.enter(Some(A)).unwrap_err(), (Refusal::OpenAddress(2), true));
        assert_eq!(limiter.enter(Some(A)).unwrap_err(), (Refusal::OpenAddress(2), false));
        let b = limiter.enter(Some(B)).unwrap();
        assert_eq!(limiter.enter(Some(B)).unwrap_err(), (Refusal::OpenAll(3), true));
        assert_eq!(limiter.open(A), (3, 2));
        drop(a1);
        // A refusal does not hold a place, and a closed connection gives one back.
        assert_eq!(limiter.open(A), (2, 1));
        let a3 = limiter.enter(Some(A)).unwrap();
        drop((a2, a3, b));
        assert_eq!(limiter.open(A), (0, 0));
        assert!(limiter.state.lock().unwrap().open_by_address.is_empty());
    }

    #[test]
    fn counts_a_client_known_later_against_its_address_from_then_on() {
        let limiter = limiter(Limits {
            connections_per_address: Some(1),
            ..Limits::default()
        });
        // A balancer's connections count in all only, however many there are...
        let first = limiter.enter(None).unwrap();
        let second = limiter.enter(None).unwrap();
        // ...until each names its client.
        first.place(A).unwrap();
        first.place(B).unwrap();
        assert_eq!(second.place(A).unwrap_err(), (Refusal::OpenAddress(1), true));
        assert!(second.place(B).is_ok());
        assert_eq!(limiter.open(A), (2, 1));
        // A handle kept by the relay keeps the place after the accepting task lets go of its own.
        let kept = second.clone();
        drop((first, second));
        assert_eq!(limiter.open(B), (1, 1));
        drop(kept);
        assert_eq!(limiter.open(B), (0, 0));
    }

    #[test]
    fn counts_open_connections_without_a_limit_so_that_a_new_one_applies_at_once() {
        let limiter = Limiter::new();
        let held: Vec<_> = (0..3).map(|_| limiter.enter(Some(A)).unwrap()).collect();
        limiter.set_limits(Limits {
            connections_per_address: Some(3),
            ..Limits::default()
        });
        assert_eq!(limiter.enter(Some(A)).unwrap_err().0, Refusal::OpenAddress(3));
        drop(held);
        assert!(limiter.enter(Some(A)).is_ok());
    }

    #[test]
    fn holds_a_roles_place_until_its_connection_ends() {
        let limiter = limiter(Limits {
            connections_per_role: Some(2),
            ..Limits::default()
        });
        let first = limiter.enter_role("db:5432", "alice").unwrap();
        let second = limiter.enter_role("db:5432", "alice").unwrap();
        assert_eq!(limiter.enter_role("db:5432", "alice").unwrap_err(), 2);
        assert!(limiter.enter_role("db:5432", "bob").is_ok());
        // The same name on another server is another role.
        let elsewhere = limiter.enter_role("agent db2/7", "alice").unwrap();
        drop(first);
        let third = limiter.enter_role("db:5432", "alice").unwrap();
        assert_eq!(limiter.held_by("db:5432", "alice"), 2);
        assert_eq!(limiter.held_by("agent db2/7", "alice"), 1);
        drop((second, third, elsewhere));
        assert_eq!(limiter.held_by("db:5432", "alice"), 0);
        assert!(limiter.state.lock().unwrap().roles.is_empty());
    }

    #[test]
    fn counts_roles_without_a_limit_so_that_a_new_one_applies_at_once() {
        let limiter = Limiter::new();
        let held: Vec<_> = (0..3)
            .map(|_| limiter.enter_role("db:5432", "alice").unwrap())
            .collect();
        limiter.set_limits(Limits {
            connections_per_role: Some(3),
            ..Limits::default()
        });
        assert_eq!(limiter.enter_role("db:5432", "alice").unwrap_err(), 3);
        drop(held);
        assert!(limiter.enter_role("db:5432", "alice").is_ok());
    }
}
