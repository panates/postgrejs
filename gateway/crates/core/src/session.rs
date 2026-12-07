//! Sessions: one per login, joined by every later connection that presents its token, and ended
//! by a logout, a revocation or running out of time. Ending a session closes every connection
//! still in it.
//!
//! Without a state database, this proxy's memory is all there is: a second proxy would not see
//! these sessions, and a restart forgets them all (its new key no longer verifies the old tokens).
//! With one (see [`crate::state`]), the database holds every session and every proxy's public key,
//! and each proxy keeps in memory only the sessions it has connections in.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::state::StateDb;
use crate::token::{Claims, Signer, TokenError, random_hex, unix_now, verify};
use crate::upstream::Scope;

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

/// Why a presented token, or a login, does not get into a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The token itself failed a check.
    Token(TokenError),
    /// The session it names has ended, or never existed.
    Ended,
    /// The state database could not be asked.
    Unavailable,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Token(e) => e.fmt(f),
            Refusal::Ended => f.write_str("session ended"),
            Refusal::Unavailable => f.write_str("state database unavailable"),
        }
    }
}

/// A session this proxy knows in memory.
struct Entry {
    role: String,
    database: String,
    /// Unix seconds when the session ends whatever happens.
    ends_at: u64,
    /// Open connections in the session, on this proxy.
    connections: usize,
    /// Bumped whenever the connection count changes, so an idle timer started earlier can tell
    /// that the session has been used since.
    generation: u64,
    /// Dropped when the session ends, which wakes every connection still in it.
    ended: watch::Sender<()>,
}

impl Entry {
    fn new(role: &str, database: &str, ends_at: u64) -> Self {
        Entry {
            role: role.to_string(),
            database: database.to_string(),
            ends_at,
            connections: 0,
            generation: 0,
            ended: watch::channel(()).0,
        }
    }
}

/// The sessions of one proxy, and the key it signs their tokens with.
pub struct Sessions {
    settings: Settings,
    signer: Signer,
    store: Option<Arc<StateDb>>,
    entries: Mutex<HashMap<String, Entry>>,
    /// Other proxies' public keys, by key id, as read from the state database.
    keys: Mutex<HashMap<String, Vec<u8>>>,
    /// The sessions this proxy opened with an access token, and the SHA-256 of that token, so a
    /// token taken out of the file ends them (see [`Sessions::end_opened_by`]).
    opened_by: Mutex<HashMap<String, [u8; 32]>>,
    this: Weak<Sessions>,
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sessions")
            .field("settings", &self.settings)
            .field("signer", &self.signer)
            .field("store", &self.store.is_some())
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
    /// Sessions in this proxy's memory only, with a newly generated signing key.
    pub fn new(settings: Settings) -> Arc<Self> {
        Self::build(settings, None)
    }

    /// Sessions kept in the state database `store`. Publishes this proxy's public key there,
    /// listens for revocations, and from then on, every so often, marks the sessions in use here
    /// as used, deletes the ones that have ended everywhere, and keeps the key from retiring.
    ///
    /// # Errors
    ///
    /// When the key cannot be published or the listening connection cannot be made.
    pub async fn with_store(settings: Settings, store: Arc<StateDb>, proxy: &str) -> Result<Arc<Self>, crate::Error> {
        let sessions = Self::build(settings, Some(store.clone()));
        let tick = maintenance_interval(&settings);
        store
            .put_key(
                sessions.signer.kid(),
                proxy,
                sessions.signer.public_key(),
                key_validity(&settings, tick),
            )
            .await?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        store.listen(tx).await?;

        let weak = Arc::downgrade(&sessions);
        tokio::spawn(async move {
            while let Some(revoked) = rx.recv().await {
                let Some(sessions) = weak.upgrade() else {
                    return;
                };
                match revoked {
                    Some(sid) => sessions.end_here(&sid),
                    None => sessions.recheck().await,
                }
            }
        });

        let weak = Arc::downgrade(&sessions);
        let proxy = proxy.to_string();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tick).await;
                let Some(sessions) = weak.upgrade() else {
                    return;
                };
                if let Err(e) = sessions.maintain(&proxy, tick).await {
                    crate::event!(Error, "state_error", { error: e.to_string() }, "state database: {e}");
                }
            }
        });
        Ok(sessions)
    }

    fn build(settings: Settings, store: Option<Arc<StateDb>>) -> Arc<Self> {
        Arc::new_cyclic(|this| Sessions {
            settings,
            signer: Signer::generate(),
            store,
            entries: Mutex::new(HashMap::new()),
            keys: Mutex::new(HashMap::new()),
            opened_by: Mutex::new(HashMap::new()),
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
    pub async fn check(&self, token: &str) -> Result<Claims, Refusal> {
        let kid = token_kid(token).ok_or(Refusal::Token(TokenError::Malformed))?;
        let key = self.key(&kid).await?;
        let claims =
            verify(token, |k| (k == kid).then(|| key.clone()).flatten(), unix_now()).map_err(Refusal::Token)?;
        let (role, database, _) = self.find(&claims.sid).await?.ok_or(Refusal::Ended)?;
        if role == claims.sub && database == claims.aud {
            Ok(claims)
        } else {
            Err(Refusal::Ended)
        }
    }

    /// Puts a connection that has just logged in as `role` to `database` into a session: the one
    /// its token named, given as `sid`, or a new one. Returns its membership and a fresh token.
    ///
    /// # Errors
    ///
    /// [`Refusal::Ended`] when the session `sid` has ended since the token was checked, and
    /// [`Refusal::Unavailable`] when the state database cannot be asked.
    pub async fn join(&self, sid: Option<&str>, role: &str, database: &str) -> Result<(Membership, String), Refusal> {
        match sid {
            Some(sid) => {
                let (_, _, ends_at) = self.find(sid).await?.ok_or(Refusal::Ended)?;
                self.remember(sid, role, database, ends_at);
                self.enter(sid.to_string())
            }
            None => self.open(&new_sid(), role, database, None).await,
        }
    }

    /// Opens the session `sid`, which a token login has already named to the server, for a
    /// connection that has just logged in as `role` to `database`, and puts the connection in it.
    /// `opened_by` is the SHA-256 of the access token the login presented, if it presented one.
    /// Returns its membership and a fresh token.
    ///
    /// # Errors
    ///
    /// [`Refusal::Unavailable`] when the state database cannot be asked.
    pub async fn open(
        &self,
        sid: &str,
        role: &str,
        database: &str,
        opened_by: Option<[u8; 32]>,
    ) -> Result<(Membership, String), Refusal> {
        if let Some(store) = &self.store {
            store
                .insert_session(sid, role, database, self.settings.max_lifetime)
                .await
                .map_err(|e| unavailable(&e))?;
        }
        let ends_at = unix_now() + self.settings.max_lifetime.as_secs();
        self.remember(sid, role, database, ends_at);
        if let Some(hash) = opened_by {
            self.opened_by
                .lock()
                .expect("not poisoned")
                .insert(sid.to_string(), hash);
        }
        self.enter(sid.to_string())
    }

    /// Ends, on every proxy, each session this proxy opened with an access token that `keep` no
    /// longer admits, given the token's SHA-256. Returns how many.
    pub async fn end_opened_by(&self, keep: impl Fn(&[u8; 32]) -> bool) -> usize {
        let sids: Vec<String> = self
            .opened_by
            .lock()
            .expect("not poisoned")
            .iter()
            .filter(|(_, hash)| !keep(hash))
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in &sids {
            self.end(sid).await;
        }
        sids.len()
    }

    /// Adds a connection to the session `sid`, which this proxy remembers.
    fn enter(&self, sid: String) -> Result<(Membership, String), Refusal> {
        let mut entries = self.entries.lock().expect("not poisoned");
        let entry = entries.get_mut(&sid).ok_or(Refusal::Ended)?;
        entry.connections += 1;
        entry.generation += 1;
        let ended = entry.ended.subscribe();
        let token = self.token_for(&sid, entry, unix_now());
        drop(entries);
        let sessions = self.this.upgrade().expect("called through an Arc");
        Ok((Membership { sessions, sid, ended }, token))
    }

    /// A fresh token for `membership`'s session, `None` once the session has ended.
    pub fn renew(&self, membership: &Membership) -> Option<String> {
        let entries = self.entries.lock().expect("not poisoned");
        let entry = entries.get(&membership.sid)?;
        Some(self.token_for(&membership.sid, entry, unix_now()))
    }

    /// Ends the session `sid` on every proxy: every connection in it is woken to close.
    pub async fn end(&self, sid: &str) {
        self.end_here(sid);
        if let Some(store) = &self.store
            && let Err(e) = store.delete_session(sid).await
        {
            crate::event!(
                Error, "state_error", { session: sid, error: e.to_string() },
                "state database: cannot end session {sid}: {e}"
            );
        }
    }

    /// The roles of the sessions this proxy has in memory for a database in `scope`, each once.
    pub fn roles(&self, scope: &Scope) -> Vec<String> {
        let mut roles: Vec<String> = self
            .entries
            .lock()
            .expect("not poisoned")
            .values()
            .filter(|e| scope.contains(&e.database))
            .map(|e| e.role.clone())
            .collect();
        roles.sort();
        roles.dedup();
        roles
    }

    /// Ends, on every proxy, each session of `role` for a database in `scope` that this proxy has
    /// in memory. Returns how many.
    pub async fn end_role(&self, role: &str, scope: &Scope) -> usize {
        let sids: Vec<String> = self
            .entries
            .lock()
            .expect("not poisoned")
            .iter()
            .filter(|(_, e)| e.role == role && scope.contains(&e.database))
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in &sids {
            self.end(sid).await;
        }
        sids.len()
    }

    /// How many sessions this proxy knows in memory.
    pub fn len(&self) -> usize {
        self.entries.lock().expect("not poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Ends the session `sid` in this proxy's memory only.
    fn end_here(&self, sid: &str) {
        self.entries.lock().expect("not poisoned").remove(sid);
        self.opened_by.lock().expect("not poisoned").remove(sid);
    }

    /// The role, database and end of the session `sid`, from memory or else the state database.
    async fn find(&self, sid: &str) -> Result<Option<(String, String, u64)>, Refusal> {
        if let Some(e) = self.entries.lock().expect("not poisoned").get(sid) {
            return Ok(Some((e.role.clone(), e.database.clone(), e.ends_at)));
        }
        let Some(store) = &self.store else {
            return Ok(None);
        };
        let stored = store
            .session(sid, self.settings.idle_timeout)
            .await
            .map_err(|e| unavailable(&e))?;
        Ok(stored.map(|s| (s.role, s.database, s.ends_at)))
    }

    /// The public key `kid`: this proxy's own, or another's from the state database.
    async fn key(&self, kid: &str) -> Result<Option<Vec<u8>>, Refusal> {
        if kid == self.signer.kid() {
            return Ok(Some(self.signer.public_key().to_vec()));
        }
        if let Some(key) = self.keys.lock().expect("not poisoned").get(kid) {
            return Ok(Some(key.clone()));
        }
        let Some(store) = &self.store else {
            return Ok(None);
        };
        let key = store.key(kid).await.map_err(|e| unavailable(&e))?;
        if let Some(key) = &key {
            self.keys
                .lock()
                .expect("not poisoned")
                .insert(kid.to_string(), key.clone());
        }
        Ok(key)
    }

    /// Makes sure this proxy knows the session `sid` in memory, and ends it there when its time
    /// is up.
    fn remember(&self, sid: &str, role: &str, database: &str, ends_at: u64) {
        let mut entries = self.entries.lock().expect("not poisoned");
        if entries.contains_key(sid) {
            return;
        }
        entries.insert(sid.to_string(), Entry::new(role, database, ends_at));
        let this = self.this.clone();
        let sid = sid.to_string();
        let left = Duration::from_secs(ends_at.saturating_sub(unix_now()));
        tokio::spawn(async move {
            tokio::time::sleep_until(Instant::now() + left).await;
            if let Some(sessions) = this.upgrade() {
                sessions.end(&sid).await;
            }
        });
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
        if entry.connections > 0 {
            return;
        }
        if let Some(store) = &self.store {
            // The state database keeps the session for any proxy: its idle time counts from now.
            entries.remove(sid);
            let store = store.clone();
            let sids = vec![sid.to_string()];
            tokio::spawn(async move {
                if let Err(e) = store.touch(&sids).await {
                    crate::event!(Error, "state_error", { error: e.to_string() }, "state database: {e}");
                }
            });
            return;
        }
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
                sessions.opened_by.lock().expect("not poisoned").remove(&sid);
            }
        });
    }

    /// One round of upkeep with a state database: marks the sessions in use here as used, ends here
    /// any of them the database no longer has, keeps this proxy's key from retiring, and deletes
    /// what has ended.
    /* Ending what `touch` did not find covers every revocation this proxy missed within one round:
    one sent while the listening connection was dead and not yet known to be, and one that
    came between `join` reading a session and remembering it. A session opened after `sids`
    was read is not in it, and one opened before is in the database already. */
    async fn maintain(&self, proxy: &str, tick: Duration) -> Result<(), crate::Error> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let sids: Vec<String> = self.entries.lock().expect("not poisoned").keys().cloned().collect();
        let alive: HashSet<String> = store.touch(&sids).await?.into_iter().collect();
        for sid in sids.iter().filter(|s| !alive.contains(*s)) {
            self.end_here(sid);
        }
        store
            .put_key(
                self.signer.kid(),
                proxy,
                self.signer.public_key(),
                key_validity(&self.settings, tick),
            )
            .await?;
        store.sweep(self.settings.idle_timeout).await
    }

    /// After the listening connection was lost: ends here every session the state database no
    /// longer has, since its revocation may have been missed.
    async fn recheck(&self) {
        let Some(store) = &self.store else {
            return;
        };
        let sids: Vec<String> = self.entries.lock().expect("not poisoned").keys().cloned().collect();
        match store.existing(&sids).await {
            Ok(alive) => {
                for sid in sids.iter().filter(|s| !alive.contains(s)) {
                    self.end_here(sid);
                }
            }
            Err(e) => crate::event!(
                Error, "state_error", { error: e.to_string() },
                "state database: cannot check sessions: {e}"
            ),
        }
    }
}

impl Membership {
    /// The session id.
    pub fn sid(&self) -> &str {
        &self.sid
    }

    /// Ends the whole session, this connection's included: a logout.
    pub async fn end_session(&self) {
        self.sessions.end(&self.sid).await;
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

/// How often a proxy with a state database does its upkeep: a third of the idle timeout, so a
/// session in use is marked well before it could be taken for idle, and at most a minute.
fn maintenance_interval(settings: &Settings) -> Duration {
    (settings.idle_timeout / 3).clamp(Duration::from_millis(100), Duration::from_secs(60))
}

/// How long a published key stays valid without a refresh: long enough for every token it signed
/// before the proxy stopped to expire, plus two rounds of upkeep.
fn key_validity(settings: &Settings, tick: Duration) -> Duration {
    settings.token_lifetime + tick * 2
}

fn unavailable(e: &crate::Error) -> Refusal {
    crate::event!(Error, "state_error", { error: e.to_string() }, "state database: {e}");
    Refusal::Unavailable
}

/// The `kid` in a token's header, read before the key to check it with is known.
fn token_kid(token: &str) -> Option<String> {
    use base64::Engine;
    let header = token.split('.').next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(header).ok()?;
    let header: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    header["kid"].as_str().map(str::to_string)
}

/// A random version 4 UUID, the sid of a new session.
pub(crate) fn new_sid() -> String {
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
        let (first, token) = sessions.join(None, "alice", "shop").await.unwrap();
        let claims = sessions.check(&token).await.unwrap();
        assert_eq!(claims.sid, first.sid());
        assert_eq!((claims.sub.as_str(), claims.aud.as_str()), ("alice", "shop"));
        let (second, _) = sessions.join(Some(&claims.sid), "alice", "shop").await.unwrap();
        assert_eq!(second.sid(), first.sid());
        assert_eq!(sessions.len(), 1);
    }

    #[tokio::test]
    async fn ends_the_sessions_of_an_access_token_taken_away() {
        let sessions = Sessions::new(short());
        let (kept, _) = sessions.open(&new_sid(), "kiosk", "shop", Some([1; 32])).await.unwrap();
        let (mut gone, _) = sessions.open(&new_sid(), "kiosk", "shop", Some([2; 32])).await.unwrap();
        let (plain, _) = sessions.join(None, "alice", "shop").await.unwrap();
        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions.end_opened_by(|hash| *hash == [1; 32]).await, 1);
        assert!(gone.ended.changed().await.is_err());
        assert_eq!(sessions.len(), 2);
        assert!(sessions.renew(&kept).is_some() && sessions.renew(&plain).is_some());
        // Nothing left to end the second time.
        assert_eq!(sessions.end_opened_by(|hash| *hash == [1; 32]).await, 0);
        // An identity provider's token is never in the file: its sessions are not tagged.
        let (provider, _) = sessions.open(&new_sid(), "kiosk", "shop", None).await.unwrap();
        assert_eq!(sessions.end_opened_by(|_| false).await, 1);
        assert!(sessions.renew(&provider).is_some());
    }

    #[tokio::test]
    async fn wakes_every_connection_when_the_session_ends() {
        let sessions = Sessions::new(short());
        let (first, _) = sessions.join(None, "alice", "shop").await.unwrap();
        let (mut second, _) = sessions.join(Some(first.sid()), "alice", "shop").await.unwrap();
        first.end_session().await;
        assert!(second.ended.changed().await.is_err());
        assert!(sessions.join(Some(first.sid()), "alice", "shop").await.is_err());
        assert!(second.renew().is_none());
    }

    #[tokio::test]
    async fn refuses_a_token_of_an_ended_session() {
        let sessions = Sessions::new(short());
        let (member, token) = sessions.join(None, "alice", "shop").await.unwrap();
        member.end_session().await;
        assert_eq!(sessions.check(&token).await, Err(Refusal::Ended));
        // A token from another proxy, or from before a restart.
        let other = Sessions::new(short());
        let (_m, foreign) = other.join(None, "alice", "shop").await.unwrap();
        assert_eq!(
            sessions.check(&foreign).await,
            Err(Refusal::Token(TokenError::UnknownKey))
        );
    }

    #[tokio::test]
    async fn ends_a_session_idle_for_too_long() {
        let sessions = Sessions::new(short());
        let (member, token) = sessions.join(None, "alice", "shop").await.unwrap();
        let sid = member.sid().to_string();
        drop(member);
        // Rejoined before the idle timeout: the timer started at the first leave is void.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (member, _) = sessions.join(Some(&sid), "alice", "shop").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(sessions.check(&token).await.is_ok());
        drop(member);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(sessions.check(&token).await, Err(Refusal::Ended));
    }

    #[tokio::test]
    async fn ends_a_session_at_its_lifetime_with_connections_in_it() {
        let sessions = Sessions::new(Settings {
            max_lifetime: Duration::from_millis(100),
            ..short()
        });
        let (mut member, _) = sessions.join(None, "alice", "shop").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), member.ended.changed())
            .await
            .unwrap()
            .unwrap_err();
        assert!(sessions.is_empty());
    }
}
