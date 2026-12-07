//! Where each connection goes: the PostgreSQL servers the relay knows, chosen by the database a
//! login names, and the backends that cancel requests are routed to.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::agents::Target;
use crate::wire::BackendKey;

/// The PostgreSQL servers a relay connects to, each taking the logins for one database, and at
/// most one taking every database the others do not name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Upstreams {
    by_database: HashMap<String, String>,
    other: Option<String>,
}

impl Upstreams {
    /// No servers: every login is refused as a database that does not exist.
    pub fn new() -> Self {
        Self::default()
    }

    /// One server for every database, at `address` (`host:port`).
    pub fn single(address: impl Into<String>) -> Self {
        Self {
            by_database: HashMap::new(),
            other: Some(address.into()),
        }
    }

    /// Adds the server at `address` for `database`, or for every database no other server names
    /// when `database` is `None`.
    ///
    /// # Errors
    ///
    /// When another server already takes that database, or there already is one without a
    /// database.
    pub fn add(&mut self, database: Option<&str>, address: impl Into<String>) -> Result<(), String> {
        match database {
            None if self.other.is_some() => Err("more than one upstream has no database".to_string()),
            None => {
                self.other = Some(address.into());
                Ok(())
            }
            Some(db) if self.by_database.contains_key(db) => Err(format!("more than one upstream for database {db}")),
            Some(db) => {
                self.by_database.insert(db.to_string(), address.into());
                Ok(())
            }
        }
    }

    /// The address of the server that takes logins for `database`. Names are compared exactly,
    /// as PostgreSQL compares them.
    pub fn route(&self, database: &str) -> Option<&str> {
        self.by_database
            .get(database)
            .or(self.other.as_ref())
            .map(String::as_str)
    }

    /// Every server's address, each once, in a stable order.
    pub fn addresses(&self) -> Vec<&str> {
        let mut all: Vec<&str> = self
            .by_database
            .values()
            .chain(&self.other)
            .map(String::as_str)
            .collect();
        all.sort_unstable();
        all.dedup();
        all
    }

    /// The databases whose logins go to the server registered for `database` (`None` for the one
    /// without a database).
    pub fn scope(&self, database: Option<&str>) -> Scope {
        match database {
            Some(db) => Scope::Only(db.to_string()),
            None => {
                let mut named: Vec<String> = self.by_database.keys().cloned().collect();
                named.sort_unstable();
                Scope::AllBut(named)
            }
        }
    }
}

/// A set of databases: the ones one upstream takes, or one agent serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// This database only.
    Only(String),
    /// Every database but these.
    AllBut(Vec<String>),
    /// These databases.
    Among(Vec<String>),
}

impl Scope {
    /// Every database.
    pub fn all() -> Self {
        Scope::AllBut(Vec::new())
    }

    /// Whether `database` is in the set.
    pub fn contains(&self, database: &str) -> bool {
        match self {
            Scope::Only(db) => db == database,
            Scope::AllBut(named) => !named.iter().any(|n| n == database),
            Scope::Among(named) => named.iter().any(|n| n == database),
        }
    }
}

/// Which server each backend with a connection on this relay runs on, so that a cancel request,
/// which names no database, reaches the server that can act on it.
#[derive(Debug, Default)]
pub struct BackendKeys {
    map: Mutex<HashMap<BackendKey, Target>>,
}

impl BackendKeys {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Records that `key` belongs to a backend on the server `target` reaches, until the returned
    /// guard is dropped.
    pub fn register(self: &Arc<Self>, key: BackendKey, target: &Target) -> Registered {
        self.map
            .lock()
            .expect("not poisoned")
            .insert(key.clone(), target.clone());
        Registered {
            keys: self.clone(),
            key,
        }
    }

    /// The server holding the backend `key`, if a connection on this relay has it.
    pub fn find(&self, key: &BackendKey) -> Option<Target> {
        self.map.lock().expect("not poisoned").get(key).cloned()
    }
}

/// A backend key's record in [`BackendKeys`], removed when this is dropped.
#[derive(Debug)]
pub struct Registered {
    keys: Arc<BackendKeys>,
    key: BackendKey,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.keys.map.lock().expect("not poisoned").remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_by_database_and_falls_back_to_the_one_without() {
        let mut up = Upstreams::new();
        assert_eq!(up.route("shop"), None);
        up.add(Some("accounting"), "10.0.0.5:5432").unwrap();
        assert_eq!(up.route("shop"), None);
        up.add(None, "10.0.0.6:5432").unwrap();
        assert_eq!(up.route("accounting"), Some("10.0.0.5:5432"));
        assert_eq!(up.route("Accounting"), Some("10.0.0.6:5432"));
        assert_eq!(up.route("shop"), Some("10.0.0.6:5432"));
        assert!(up.add(Some("accounting"), "x:1").is_err());
        assert!(up.add(None, "x:1").is_err());
        up.add(Some("hr"), "10.0.0.5:5432").unwrap();
        assert_eq!(up.addresses(), ["10.0.0.5:5432", "10.0.0.6:5432"]);
        assert_eq!(Upstreams::single("a:1").addresses(), ["a:1"]);
    }

    #[test]
    fn scopes_each_upstream_to_its_databases() {
        let mut up = Upstreams::new();
        up.add(Some("accounting"), "a:1").unwrap();
        up.add(None, "b:1").unwrap();
        let named = up.scope(Some("accounting"));
        assert!(named.contains("accounting") && !named.contains("shop"));
        let rest = up.scope(None);
        assert!(rest.contains("shop") && !rest.contains("accounting"));
        assert!(Scope::all().contains("anything"));
        let among = Scope::Among(vec!["shop".into(), "hr".into()]);
        assert!(among.contains("hr") && !among.contains("accounting"));
    }

    #[test]
    fn forgets_a_backend_when_its_connection_ends() {
        let keys = BackendKeys::new();
        let key = BackendKey {
            pid: 7,
            key: vec![1, 2, 3, 4],
        };
        let found = |k: &BackendKey| keys.find(k).map(|t| t.to_string());
        let registered = keys.register(key.clone(), &Target::Address("a:1".into()));
        assert_eq!(found(&key).as_deref(), Some("a:1"));
        assert_eq!(
            found(&BackendKey {
                pid: 7,
                key: vec![0; 4]
            }),
            None
        );
        drop(registered);
        assert_eq!(found(&key), None);
    }
}
