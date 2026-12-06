//! Limits at the relay: how many new connections a second it accepts, in all and from one
//! address, and how many connections one role may hold open on this proxy.
//!
//! The rates are token buckets that hold a second's worth of connections, so a burst of `n` is let
//! through at once and then `n` a second. A connection over a rate is dropped as soon as it is
//! accepted, before its TLS handshake, which is the work a flood would make the proxy do. Each proxy
//! counts on its own: behind a load balancer that hides the client's address every connection
//! comes from the balancer's, and the limit per address is then a second limit in all.
//!
//! A role over its limit is refused once its `StartupMessage` names it, before the proxy connects
//! anywhere, with the `53300` PostgreSQL sends when a role has too many connections. A connection
//! holds its place from then until it closes, a login still in progress included. The role is
//! counted by name, across every database and server this proxy relays to.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The limits in effect. `None` is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    /// Connections one role may hold open on this proxy.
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
    roles: HashMap<String, u32>,
    pruned: Option<Instant>,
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

    /// Whether a connection just accepted from `address` may go on.
    pub fn admit(&self, address: IpAddr) -> Admission {
        self.admit_at(address, Instant::now())
    }

    fn admit_at(&self, address: IpAddr, now: Instant) -> Admission {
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
        if let Some(rate) = limits.handshakes_per_second_per_address
            && let Err(first) = by_address.entry(address).or_default().take(rate, now)
        {
            return Admission::Refused {
                why: Refusal::Address(rate),
                first,
            };
        }
        if let Some(rate) = limits.handshakes_per_second
            && let Err(first) = all.take(rate, now)
        {
            return Admission::Refused {
                why: Refusal::All(rate),
                first,
            };
        }
        Admission::Admitted
    }

    /// A place for one connection of `role`, held until the returned guard is dropped; `Err` with
    /// the limit when the role already holds that many.
    pub fn enter_role(self: &Arc<Self>, role: &str) -> Result<RoleSlot, u32> {
        let mut state = self.state.lock().expect("not poisoned");
        let limit = state.limits.connections_per_role;
        let held = state.roles.entry(role.to_string()).or_insert(0);
        if let Some(limit) = limit
            && *held >= limit
        {
            return Err(limit);
        }
        *held += 1;
        Ok(RoleSlot {
            limiter: self.clone(),
            role: role.to_string(),
        })
    }

    /// How many connections `role` holds.
    pub fn held_by(&self, role: &str) -> u32 {
        self.state
            .lock()
            .expect("not poisoned")
            .roles
            .get(role)
            .copied()
            .unwrap_or(0)
    }
}

/// One connection's place under its role's limit. Dropping it gives the place back.
#[derive(Debug)]
pub struct RoleSlot {
    limiter: Arc<Limiter>,
    role: String,
}

impl Drop for RoleSlot {
    fn drop(&mut self) {
        let mut state = self.limiter.state.lock().expect("not poisoned");
        if let Some(held) = state.roles.get_mut(&self.role) {
            *held -= 1;
            if *held == 0 {
                state.roles.remove(&self.role);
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
            assert_eq!(limiter.admit_at(A, now), Admission::Admitted);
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
            assert_eq!(limiter.admit_at(A, now), Admission::Admitted);
        }
        let refused = |first| Admission::Refused {
            why: Refusal::Address(3),
            first,
        };
        assert_eq!(limiter.admit_at(A, now), refused(true));
        assert_eq!(limiter.admit_at(A, now), refused(false));
        // Another address has a bucket of its own.
        assert_eq!(limiter.admit_at(B, now), Admission::Admitted);
        // A third of a second brings one token back at 3 a second.
        let later = now + Duration::from_millis(334);
        assert_eq!(limiter.admit_at(A, later), Admission::Admitted);
        assert_eq!(limiter.admit_at(A, later), refused(true));
    }

    #[test]
    fn caps_every_address_together() {
        let limiter = limiter(Limits {
            handshakes_per_second: Some(2),
            handshakes_per_second_per_address: Some(10),
            ..Limits::default()
        });
        let now = Instant::now();
        assert_eq!(limiter.admit_at(A, now), Admission::Admitted);
        assert_eq!(limiter.admit_at(B, now), Admission::Admitted);
        assert_eq!(
            limiter.admit_at(A, now),
            Admission::Refused {
                why: Refusal::All(2),
                first: true
            }
        );
    }

    #[test]
    fn forgets_an_address_a_second_after_its_last_connection() {
        let limiter = limiter(Limits {
            handshakes_per_second_per_address: Some(1),
            ..Limits::default()
        });
        let now = Instant::now();
        limiter.admit_at(A, now);
        limiter.admit_at(B, now + Duration::from_millis(500));
        assert_eq!(limiter.state.lock().unwrap().by_address.len(), 2);
        limiter.admit_at(B, now + Duration::from_millis(1100));
        let kept: Vec<IpAddr> = limiter.state.lock().unwrap().by_address.keys().copied().collect();
        assert_eq!(kept, [B]);
    }

    #[test]
    fn holds_a_roles_place_until_its_connection_ends() {
        let limiter = limiter(Limits {
            connections_per_role: Some(2),
            ..Limits::default()
        });
        let first = limiter.enter_role("alice").unwrap();
        let second = limiter.enter_role("alice").unwrap();
        assert_eq!(limiter.enter_role("alice").unwrap_err(), 2);
        assert!(limiter.enter_role("bob").is_ok());
        drop(first);
        let third = limiter.enter_role("alice").unwrap();
        assert_eq!(limiter.held_by("alice"), 2);
        drop((second, third));
        assert_eq!(limiter.held_by("alice"), 0);
        assert!(limiter.state.lock().unwrap().roles.is_empty());
    }

    #[test]
    fn counts_roles_without_a_limit_so_that_a_new_one_applies_at_once() {
        let limiter = Limiter::new();
        let held: Vec<_> = (0..3).map(|_| limiter.enter_role("alice").unwrap()).collect();
        limiter.set_limits(Limits {
            connections_per_role: Some(3),
            ..Limits::default()
        });
        assert_eq!(limiter.enter_role("alice").unwrap_err(), 3);
        drop(held);
        assert!(limiter.enter_role("alice").is_ok());
    }
}
