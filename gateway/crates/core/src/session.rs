//! Sessions, kept in this proxy's memory: one per login, joined by every later connection that
//! presents its token, and ended by a logout or by running out of time. Ending a session closes
//! every connection still in it.
//!
//! Without a state database this is everything there is, so a second proxy would not see these
//! sessions, and a restart forgets them all (its new key no longer verifies the old tokens).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::token::{Claims, Signer, TokenError, random_hex, unix_now, verify};

/// How long tokens and sessions live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// How long a token is accepted after it is issued.
    pub token_lifetime: Duration,
    /// How long after a token was issued its connection gets a fresh one. Less than
    /// `token_lifetime`, so a client always holds a token that still works.
    pub token_renewal: Duration,
    /// How long a session outlives its last connection.
    pub idle_timeout: Duration,
    /// How long a session lives in all, counted from its login.
    pub max_lifetime: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            token_lifetime: Duration::from_secs(10 * 60),
            token_renewal: Duration::from_secs(6 * 60),
            idle_timeout: Duration::from_secs(30 * 60),
            max_lifetime: Duration::from_secs(12 * 60 * 60),
        }
    }
}

/// Why a presented token does not let its connection in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The token itself failed a check.
    Token(TokenError),
    /// The session it names has ended, or never existed here.
    Ended,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Token(e) => e.fmt(f),
            Refusal::Ended => f.write_str("session ended"),
        }
    }
}

struct Entry {
    role: String,
    database: String,
    /// Unix seconds when the session ends whatever happens.
    ends_at: u64,
    /// Open connections in the session.
    connections: usize,
    /// Bumped whenever the connection count changes, so an idle timer started earlier can tell
    /// that the session has been used since.
    generation: u64,
    /// Dropped when the session ends, which wakes every connection still in it.
    ended: watch::Sender<()>,
}

/// The sessions of one proxy, and the key it signs their tokens with.
pub struct Sessions {
    settings: Settings,
    signer: Signer,
    entries: Mutex<HashMap<String, Entry>>,
    this: Weak<Sessions>,
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sessions")
            .field("settings", &self.settings)
            .field("signer", &self.signer)
            .finish_non_exhaustive()
    }
}

/// One connection's place in a session. Dropping it leaves the session.
pub struct Membership {
    sessions: Arc<Sessions>,
    sid: String,
    /// Changes, or reports its sender gone, when the session ends.
    pub ended: watch::Receiver<()>,
}

impl Sessions {
    /// Sessions with a newly generated signing key.
    pub fn new(settings: Settings) -> Arc<Self> {
        Arc::new_cyclic(|this| Sessions {
            settings,
            signer: Signer::generate(),
            entries: Mutex::new(HashMap::new()),
            this: this.clone(),
        })
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Checks a token presented on a new connection: its signature and expiry, and that the
    /// session it names is still open.
    ///
    /// # Errors
    ///
    /// [`Refusal`] says which check failed.
    pub fn check(&self, token: &str) -> Result<Claims, Refusal> {
        let kid = self.signer.kid();
        let key = |k: &str| (k == kid).then(|| self.signer.public_key().to_vec());
        let claims = verify(token, key, unix_now()).map_err(Refusal::Token)?;
        let entries = self.entries.lock().expect("not poisoned");
        match entries.get(&claims.sid) {
            Some(e) if e.role == claims.sub && e.database == claims.aud => Ok(claims),
            _ => Err(Refusal::Ended),
        }
    }

    /// Puts a connection that has just logged in as `role` to `database` into a session: the one
    /// its token named, given as `sid`, or a new one. Returns its membership and a fresh token.
    /// `None` when the session `sid` has ended since the token was checked.
    pub fn join(&self, sid: Option<&str>, role: &str, database: &str) -> Option<(Membership, String)> {
        let now = unix_now();
        let mut entries = self.entries.lock().expect("not poisoned");
        let sid = match sid {
            Some(sid) => sid.to_string(),
            None => {
                let sid = new_sid();
                let ends_at = now + self.settings.max_lifetime.as_secs();
                entries.insert(
                    sid.clone(),
                    Entry {
                        role: role.to_string(),
                        database: database.to_string(),
                        ends_at,
                        connections: 0,
                        generation: 0,
                        ended: watch::channel(()).0,
                    },
                );
                self.end_at(sid.clone(), self.settings.max_lifetime);
                sid
            }
        };
        let entry = entries.get_mut(&sid)?;
        entry.connections += 1;
        entry.generation += 1;
        let ended = entry.ended.subscribe();
        let token = self.token_for(&sid, entry, now);
        drop(entries);
        let sessions = self.this.upgrade().expect("called through an Arc");
        Some((Membership { sessions, sid, ended }, token))
    }

    /// A fresh token for `membership`'s session, `None` once the session has ended.
    pub fn renew(&self, membership: &Membership) -> Option<String> {
        let entries = self.entries.lock().expect("not poisoned");
        let entry = entries.get(&membership.sid)?;
        Some(self.token_for(&membership.sid, entry, unix_now()))
    }

    /// Ends the session `sid`: every connection in it is woken to close. Returns whether there
    /// was such a session.
    pub fn end(&self, sid: &str) -> bool {
        self.entries.lock().expect("not poisoned").remove(sid).is_some()
    }

    /// How many sessions are open.
    pub fn len(&self) -> usize {
        self.entries.lock().expect("not poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn token_for(&self, sid: &str, entry: &Entry, now: u64) -> String {
        let exp = (now + self.settings.token_lifetime.as_secs()).min(entry.ends_at);
        self.signer.issue(&Claims {
            sid: sid.to_string(),
            sub: entry.role.clone(),
            aud: entry.database.clone(),
            iat: now,
            exp,
        })
    }

    fn leave(&self, sid: &str) {
        let mut entries = self.entries.lock().expect("not poisoned");
        let Some(entry) = entries.get_mut(sid) else {
            return;
        };
        entry.connections -= 1;
        entry.generation += 1;
        if entry.connections == 0 {
            let generation = entry.generation;
            let this = self.this.clone();
            let sid = sid.to_string();
            let idle = self.settings.idle_timeout;
            tokio::spawn(async move {
                tokio::time::sleep(idle).await;
                let Some(sessions) = this.upgrade() else {
                    return;
                };
                let mut entries = sessions.entries.lock().expect("not poisoned");
                if entries.get(&sid).is_some_and(|e| e.generation == generation) {
                    entries.remove(&sid);
                }
            });
        }
    }

    fn end_at(&self, sid: String, after: Duration) {
        let this = self.this.clone();
        let deadline = Instant::now() + after;
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(sessions) = this.upgrade() {
                sessions.end(&sid);
            }
        });
    }
}

impl Membership {
    /// The session id.
    pub fn sid(&self) -> &str {
        &self.sid
    }

    /// Ends the whole session, this connection's included: a logout.
    pub fn end_session(&self) {
        self.sessions.end(&self.sid);
    }

    /// A fresh token for this session, `None` once it has ended.
    pub fn renew(&self) -> Option<String> {
        self.sessions.renew(self)
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.sessions.leave(&self.sid);
    }
}

/// A random version 4 UUID.
fn new_sid() -> String {
    let hex = random_hex(16);
    let variant = ["8", "9", "a", "b"][usize::from_str_radix(&hex[16..17], 16).expect("hex") % 4];
    format!(
        "{}-{}-4{}-{}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        variant,
        &hex[17..20],
        &hex[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short() -> Settings {
        Settings {
            token_lifetime: Duration::from_secs(600),
            token_renewal: Duration::from_secs(360),
            idle_timeout: Duration::from_millis(100),
            max_lifetime: Duration::from_secs(3600),
        }
    }

    #[test]
    fn makes_version_4_uuids() {
        let sid = new_sid();
        assert_eq!(sid.len(), 36);
        assert_eq!(&sid[14..15], "4");
        assert!("89ab".contains(&sid[19..20]));
    }

    #[tokio::test]
    async fn lets_a_token_rejoin_its_session() {
        let sessions = Sessions::new(short());
        let (first, token) = sessions.join(None, "alice", "shop").unwrap();
        let claims = sessions.check(&token).unwrap();
        assert_eq!(claims.sid, first.sid());
        assert_eq!((claims.sub.as_str(), claims.aud.as_str()), ("alice", "shop"));
        let (second, _) = sessions.join(Some(&claims.sid), "alice", "shop").unwrap();
        assert_eq!(second.sid(), first.sid());
        assert_eq!(sessions.len(), 1);
    }

    #[tokio::test]
    async fn wakes_every_connection_when_the_session_ends() {
        let sessions = Sessions::new(short());
        let (first, _) = sessions.join(None, "alice", "shop").unwrap();
        let (mut second, _) = sessions.join(Some(first.sid()), "alice", "shop").unwrap();
        first.end_session();
        assert!(second.ended.changed().await.is_err());
        assert!(sessions.join(Some(first.sid()), "alice", "shop").is_none());
        assert!(second.renew().is_none());
    }

    #[tokio::test]
    async fn refuses_a_token_of_an_ended_session() {
        let sessions = Sessions::new(short());
        let (member, token) = sessions.join(None, "alice", "shop").unwrap();
        member.end_session();
        assert_eq!(sessions.check(&token), Err(Refusal::Ended));
        // A token from another proxy, or from before a restart.
        let other = Sessions::new(short());
        let (_m, foreign) = other.join(None, "alice", "shop").unwrap();
        assert_eq!(sessions.check(&foreign), Err(Refusal::Token(TokenError::UnknownKey)));
    }

    #[tokio::test]
    async fn ends_a_session_idle_for_too_long() {
        let sessions = Sessions::new(short());
        let (member, token) = sessions.join(None, "alice", "shop").unwrap();
        let sid = member.sid().to_string();
        drop(member);
        // Rejoined before the idle timeout: the timer started at the first leave is void.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (member, _) = sessions.join(Some(&sid), "alice", "shop").unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(sessions.check(&token).is_ok());
        drop(member);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(sessions.check(&token), Err(Refusal::Ended));
    }

    #[tokio::test]
    async fn ends_a_session_at_its_lifetime_with_connections_in_it() {
        let sessions = Sessions::new(Settings {
            max_lifetime: Duration::from_millis(100),
            ..short()
        });
        let (mut member, _) = sessions.join(None, "alice", "shop").unwrap();
        tokio::time::timeout(Duration::from_secs(2), member.ended.changed())
            .await
            .unwrap()
            .unwrap_err();
        assert!(sessions.is_empty());
    }
}
