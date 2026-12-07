//! The agents connected to this proxy, the databases each one serves, and the connections the
//! relay opens to a server, whether over TCP or through an agent's tunnel.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};

use postgrejs_gateway_protocol::control::{Database, ServerRole};
use postgrejs_gateway_protocol::keys::{Grant, Keys};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_yamux::{Control, StreamHandle};

use crate::upstream::Scope;

/// The agents with a tunnel to this proxy, and the registration keys they are checked against.
#[derive(Debug)]
pub struct Agents {
    keys: RwLock<Keys>,
    links: Mutex<Vec<Arc<AgentLink>>>,
    ids: AtomicU64,
    /// The address this proxy advertises to agents, if any.
    address: RwLock<Option<String>>,
    /// Every proxy's agents' listener, this one's included, as the state database lists them.
    proxies: watch::Sender<Vec<String>>,
    /// Set once this proxy is shutting down.
    leaving: watch::Sender<bool>,
}

impl Default for Agents {
    fn default() -> Self {
        Self {
            keys: RwLock::default(),
            links: Mutex::default(),
            ids: AtomicU64::default(),
            address: RwLock::default(),
            proxies: watch::channel(Vec::new()).0,
            leaving: watch::channel(false).0,
        }
    }
}

impl Agents {
    /// No agents yet, admitted by `keys`.
    pub fn new(keys: Keys) -> Arc<Self> {
        Arc::new(Self {
            keys: RwLock::new(keys),
            ..Self::default()
        })
    }

    /// The databases `key` may register, if the registration key file has it.
    pub fn grant(&self, key: &str) -> Option<Grant> {
        self.keys.read().expect("not poisoned").find(key).cloned()
    }

    /// Replaces the registration keys, and closes the tunnel of every agent whose key no longer
    /// admits all its databases. Returns how many were closed.
    pub fn set_keys(&self, keys: Keys) -> usize {
        let links = self.links();
        let mut closed = 0;
        for link in links {
            let databases = link.databases();
            let admitted = keys
                .find_hash(&link.key_hash)
                .is_some_and(|grant| refused(grant, &databases).is_empty());
            if !admitted {
                link.close();
                closed += 1;
            }
        }
        *self.keys.write().expect("not poisoned") = keys;
        closed
    }

    /// The agent to relay a login for `database` through: one that serves it as a primary, with
    /// the fewest connections open. `None` when no agent serves it, and once this proxy is
    /// shutting down.
    pub fn pick(&self, database: &str) -> Option<Arc<AgentLink>> {
        self.pick_where(database, |_| true)
    }

    /// [`Self::pick`] among the agents that take token logins.
    pub fn pick_token_login(&self, database: &str) -> Option<Arc<AgentLink>> {
        self.pick_where(database, |l| l.token_logins)
    }

    /// [`Self::pick`] among the agents that take token logins and check the role of a login with
    /// an access token.
    pub fn pick_access_login(&self, database: &str) -> Option<Arc<AgentLink>> {
        self.pick_where(database, |l| l.token_logins && l.access_logins)
    }

    /// Sets the address this proxy advertises, which each `welcome` names.
    pub fn set_address(&self, address: Option<String>) {
        *self.address.write().expect("not poisoned") = address;
    }

    /// The address this proxy advertises.
    pub fn address(&self) -> Option<String> {
        self.address.read().expect("not poisoned").clone()
    }

    /// Replaces the list of proxies, and sends it to every agent when it changed.
    pub fn set_proxies(&self, proxies: Vec<String>) {
        self.proxies.send_if_modified(|current| {
            if *current == proxies {
                return false;
            }
            *current = proxies;
            true
        });
    }

    /// The list of proxies the agents were last told.
    pub fn proxies(&self) -> Vec<String> {
        self.proxies.borrow().clone()
    }

    /// Tells every agent this proxy is shutting down (`goaway`), and routes no more logins
    /// through them.
    pub fn go_away(&self) {
        self.leaving.send_replace(true);
    }

    /// Whether [`Self::go_away`] was called.
    pub fn leaving(&self) -> bool {
        *self.leaving.borrow()
    }

    /// Every agent, for a cancel request this proxy has no record of.
    pub fn links(&self) -> Vec<Arc<AgentLink>> {
        self.links.lock().expect("not poisoned").clone()
    }

    /// How many agents have a tunnel open.
    pub fn len(&self) -> usize {
        self.links.lock().expect("not poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Adds an agent that has registered `databases` with the key whose hash is `key_hash`, and
    /// takes token logins when `token_logins`, and logins with an access token when also
    /// `access_logins`.
    pub(crate) fn add(
        &self,
        name: String,
        key_hash: [u8; 32],
        control: Control,
        databases: Vec<Database>,
        token_logins: bool,
        access_logins: bool,
    ) -> Arc<AgentLink> {
        let link = Arc::new(AgentLink {
            id: self.ids.fetch_add(1, Ordering::Relaxed) + 1,
            name,
            token_logins,
            access_logins,
            key_hash,
            control,
            databases: Mutex::new(databases),
            open: AtomicUsize::new(0),
            closed: watch::channel(false).0,
        });
        self.links.lock().expect("not poisoned").push(link.clone());
        link
    }

    /// Removes the agent `id`, whose tunnel has ended.
    pub(crate) fn remove(&self, id: u64) {
        self.links.lock().expect("not poisoned").retain(|l| l.id != id);
    }

    /// Follows the list of proxies, for a tunnel to pass on.
    pub(crate) fn watch_proxies(&self) -> watch::Receiver<Vec<String>> {
        self.proxies.subscribe()
    }

    /// Follows the shutdown, for a tunnel to pass on.
    pub(crate) fn watch_leaving(&self) -> watch::Receiver<bool> {
        self.leaving.subscribe()
    }

    /// The databases in `databases` the key with `key_hash` may not register, for an `update`.
    pub(crate) fn refused_now(&self, key_hash: &[u8; 32], databases: &[Database]) -> Vec<String> {
        match self.keys.read().expect("not poisoned").find_hash(key_hash) {
            Some(grant) => refused(grant, databases),
            None => databases.iter().map(|d| d.name.clone()).collect(),
        }
    }

    fn pick_where(&self, database: &str, also: impl Fn(&AgentLink) -> bool) -> Option<Arc<AgentLink>> {
        if *self.leaving.borrow() {
            return None;
        }
        self.links
            .lock()
            .expect("not poisoned")
            .iter()
            .filter(|l| l.serves(database) && also(l))
            .min_by_key(|l| l.open.load(Ordering::Relaxed))
            .cloned()
    }
}

/// The names in `databases` that `grant` does not admit.
pub(crate) fn refused(grant: &Grant, databases: &[Database]) -> Vec<String> {
    databases
        .iter()
        .filter(|d| !grant.admits(&d.name))
        .map(|d| d.name.clone())
        .collect()
}

/// One agent's tunnel.
pub struct AgentLink {
    /// A number of this proxy's own, for the log.
    pub id: u64,
    /// What the agent calls itself.
    pub name: String,
    /// Whether the agent said in its `hello` that it takes token logins: a login with a live
    /// token then reaches its server without the password.
    pub token_logins: bool,
    /// Whether the agent said that it checks the role of a login with an access token, and
    /// refuses one that is or can become a superuser, or has `REPLICATION` or `BYPASSRLS`.
    pub access_logins: bool,
    key_hash: [u8; 32],
    control: Control,
    databases: Mutex<Vec<Database>>,
    open: AtomicUsize,
    closed: watch::Sender<bool>,
}

impl fmt::Debug for AgentLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentLink")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("databases", &self.databases())
            .finish_non_exhaustive()
    }
}

impl AgentLink {
    /// The databases the agent registered last.
    pub fn databases(&self) -> Vec<Database> {
        self.databases.lock().expect("not poisoned").clone()
    }

    /// Whether the agent serves `database` as a primary.
    pub fn serves(&self, database: &str) -> bool {
        self.databases
            .lock()
            .expect("not poisoned")
            .iter()
            .any(|d| d.name == database && d.role == ServerRole::Primary)
    }

    /// Opens a stream to the agent, which connects it to its server.
    ///
    /// # Errors
    ///
    /// When the tunnel has ended.
    pub async fn open(self: &Arc<Self>) -> io::Result<AgentStream> {
        let stream = self
            .control
            .clone()
            .open_stream()
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("agent {}: {e:?}", self.name)))?;
        self.open.fetch_add(1, Ordering::Relaxed);
        Ok(AgentStream {
            inner: stream,
            link: self.clone(),
        })
    }

    /// Ends the tunnel, and with it every connection through it.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    /// The databases the agent registered last, as a set of sessions to check the roles of.
    pub fn scope(&self) -> Scope {
        Scope::Among(self.databases().into_iter().map(|d| d.name).collect())
    }

    pub(crate) fn key_hash(&self) -> [u8; 32] {
        self.key_hash
    }

    pub(crate) fn set_databases(&self, databases: Vec<Database>) {
        *self.databases.lock().expect("not poisoned") = databases;
    }

    pub(crate) fn closed(&self) -> watch::Receiver<bool> {
        self.closed.subscribe()
    }
}

/// A connection to a server through an agent: one stream of its tunnel.
pub struct AgentStream {
    inner: StreamHandle,
    link: Arc<AgentLink>,
}

impl Drop for AgentStream {
    fn drop(&mut self) {
        self.link.open.fetch_sub(1, Ordering::Relaxed);
    }
}

impl AsyncRead for AgentStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for AgentStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Where the relay connects a client to.
#[derive(Clone)]
pub enum Target {
    /// A PostgreSQL server at `host:port`, over TCP.
    Address(String),
    /// A server behind an agent, through its tunnel.
    Agent(Arc<AgentLink>),
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Address(address) => f.write_str(address),
            Target::Agent(link) => write!(f, "agent {}", link.name),
        }
    }
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The reading half of a connection [`Target::connect`] opens.
pub type ConnRead = Box<dyn AsyncRead + Send + Unpin>;
/// The writing half of a connection [`Target::connect`] opens.
pub type ConnWrite = Box<dyn AsyncWrite + Send + Unpin>;

impl Target {
    /// Opens a connection to the server.
    ///
    /// # Errors
    ///
    /// When the server cannot be reached, or the agent's tunnel has ended.
    pub async fn connect(&self) -> io::Result<(ConnRead, ConnWrite)> {
        match self {
            Target::Address(address) => {
                let tcp = TcpStream::connect(address).await?;
                tcp.set_nodelay(true)?;
                let (read, write) = tcp.into_split();
                Ok((Box::new(read), Box::new(write)))
            }
            Target::Agent(link) => {
                let (read, write) = tokio::io::split(link.open().await?);
                Ok((Box::new(read), Box::new(write)))
            }
        }
    }
}
