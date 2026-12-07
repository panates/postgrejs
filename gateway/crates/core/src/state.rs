//! The state database: a small PostgreSQL database of the proxies' own, where every proxy keeps
//! the sessions and its public key, and hears about revocations through `NOTIFY`. It must not be a
//! schema inside the customer's database; it may sit on the same server as a database of its own.
//!
//! The proxy creates and upgrades the schema itself at startup (see [`StateDb::connect`]), so
//! installing it takes nothing but a connection string. Revoking a session is plain SQL:
//! `delete from gateway.sessions where role = 'alice'` closes every connection of alice's sessions
//! on every proxy.

use std::sync::Arc;
use std::time::Duration;

use std::path::Path;
use tokio::sync::{Mutex, mpsc};

use tokio_postgres::{AsyncMessage, Client};

use crate::Error;
use crate::pg_tls::PgTls;

/// The schema version this proxy creates and expects.
pub const SCHEMA_VERSION: i32 = 2;

/// The channel a deleted session is announced on, with its id as the payload.
pub const REVOKE_CHANNEL: &str = "gateway_revoke";

/// Any two proxies migrating at once take this advisory lock in turn.
const MIGRATION_LOCK: i64 = 0x7067_6a73_6777; // "pgjsgw"

const SCHEMA_V1: &str = r#"
create table gateway.sessions (
  sid         uuid primary key,
  role        text not null,
  database    text not null,
  opened_at   timestamptz not null default now(),
  expires_at  timestamptz not null,
  last_seen   timestamptz not null default now()
);

create table gateway.keys (
  kid         text primary key,
  proxy       text not null,
  public_key  bytea not null,
  created_at  timestamptz not null default now(),
  retire_at   timestamptz not null
);

create function gateway.notify_revoke() returns trigger language plpgsql as $$
begin
  perform pg_notify('gateway_revoke', old.sid::text);
  return old;
end $$;

create trigger revoke after delete on gateway.sessions
  for each row execute function gateway.notify_revoke();
"#;

/// Version 2: the proxies' agents' listeners, for each proxy to tell its agents about the others.
const SCHEMA_V2: &str = r#"
create table gateway.proxies (
  address     text primary key,
  proxy       text not null,
  seen_at     timestamptz not null default now()
);
"#;

/// A session as the state database has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSession {
    pub role: String,
    pub database: String,
    /// When it ends whatever happens, in seconds since the Unix epoch.
    pub ends_at: u64,
}

/// `config` with keepalives that notice a dead path within about a minute, where the URL sets none
/// of its own.
/* The listening connection only ever reads, so with the system's defaults a path cut without a
RST (a NAT or firewall that forgets an idle flow, after 350 s on an AWS NAT gateway) is noticed
after about two hours, and every revocation in between is missed on this proxy. The defaults are
tokio-postgres's: an idle time of two hours, no interval, no count, no user timeout. A URL that
sets the idle time to exactly two hours cannot be told from one that sets none. */
fn with_keepalives(config: &tokio_postgres::Config) -> tokio_postgres::Config {
    let mut config = config.clone();
    if config.get_keepalives_idle() == Duration::from_secs(2 * 60 * 60) {
        config.keepalives_idle(Duration::from_secs(30));
    }
    if config.get_keepalives_interval().is_none() {
        config.keepalives_interval(Duration::from_secs(10));
    }
    if config.get_keepalives_retries().is_none() {
        config.keepalives_retries(3);
    }
    if config.get_tcp_user_timeout().is_none() {
        config.tcp_user_timeout(Duration::from_secs(60));
    }
    config
}

/// A connection to the state database, made again when it breaks.
pub struct StateDb {
    config: tokio_postgres::Config,
    /// `config` with keepalives for the connection that listens for revocations.
    listen_config: tokio_postgres::Config,
    tls: PgTls,
    client: Mutex<Option<Arc<Client>>>,
}

impl std::fmt::Debug for StateDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateDb").finish_non_exhaustive()
    }
}

impl StateDb {
    /// Connects to the state database at `url` (a `postgres://` URL or a `key=value` string) and
    /// brings its schema to [`SCHEMA_VERSION`]. TLS follows the URL's `sslmode`, with the
    /// server's certificate checked against `ca_file` when it is given (see [`PgTls`]).
    ///
    /// # Errors
    ///
    /// When the URL is invalid, `ca_file` cannot be read, the database cannot be reached, or its
    /// schema is newer than this proxy knows.
    pub async fn connect(url: &str, ca_file: Option<&Path>) -> Result<Arc<Self>, Error> {
        let config: tokio_postgres::Config = url.parse()?;
        let tls = PgTls::new(&config, ca_file)?;
        let db = Arc::new(StateDb {
            listen_config: with_keepalives(&config),
            config,
            tls,
            client: Mutex::new(None),
        });
        db.migrate().await?;
        Ok(db)
    }

    /// The shared client, connecting again if the last one broke.
    async fn client(&self) -> Result<Arc<Client>, Error> {
        let mut slot = self.client.lock().await;
        if let Some(client) = slot.as_ref().filter(|c| !c.is_closed()) {
            return Ok(client.clone());
        }
        let (client, connection) = self.config.connect(self.tls.clone()).await?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                crate::event!(
                    Error, "state_error", { error: e.to_string() },
                    "state database connection lost: {e}"
                );
            }
        });
        let client = Arc::new(client);
        *slot = Some(client.clone());
        Ok(client)
    }

    async fn migrate(&self) -> Result<(), Error> {
        let (mut client, connection) = self.config.connect(self.tls.clone()).await?;
        let task = tokio::spawn(connection);
        let tx = client.transaction().await?;
        tx.execute("select pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])
            .await?;
        tx.batch_execute(
            "create schema if not exists gateway;
             create table if not exists gateway.version (version integer not null)",
        )
        .await?;
        let version: Option<i32> = tx
            .query_opt("select version from gateway.version", &[])
            .await?
            .map(|row| row.get(0));
        // Each step brings the schema from the version before it; a new database takes them all.
        let from = match version {
            None => {
                tx.execute("insert into gateway.version values (0)", &[]).await?;
                0
            }
            Some(v) if v > SCHEMA_VERSION => {
                return Err(format!(
                    "the state database has schema version {v}, and this proxy knows {SCHEMA_VERSION} at most"
                )
                .into());
            }
            Some(v) => v,
        };
        for (to, step) in [(1, SCHEMA_V1), (2, SCHEMA_V2)] {
            if from < to {
                tx.batch_execute(step).await?;
            }
        }
        if from < SCHEMA_VERSION {
            tx.execute("update gateway.version set version = $1", &[&SCHEMA_VERSION])
                .await?;
        }
        tx.commit().await?;
        drop(client);
        let _ = task.await;
        Ok(())
    }

    /// Whether the database answers within `within`, for the proxy's readiness check.
    ///
    /// # Errors
    ///
    /// Why it does not: it cannot be reached, or it took longer than `within`.
    /* Bounded by `within` because the client's lock is held while connecting: during an outage a
    check would otherwise wait as long as the connection attempt does. */
    pub async fn ping(&self, within: Duration) -> Result<(), Error> {
        let check = async { self.client().await?.simple_query("select 1").await.map_err(Error::from) };
        match tokio::time::timeout(within, check).await {
            Ok(result) => result.map(drop),
            Err(_) => Err(format!("no answer within {within:?}").into()),
        }
    }

    /// Records this proxy's public key, valid for `valid_for` unless refreshed.
    pub async fn put_key(&self, kid: &str, proxy: &str, public_key: &[u8], valid_for: Duration) -> Result<(), Error> {
        self.client()
            .await?
            .execute(
                "insert into gateway.keys (kid, proxy, public_key, retire_at)
                 values ($1, $2, $3, now() + make_interval(secs => $4))
                 on conflict (kid) do update set retire_at = excluded.retire_at",
                &[&kid, &proxy, &public_key, &valid_for.as_secs_f64()],
            )
            .await?;
        Ok(())
    }

    /// The public key `kid`, unless it has retired.
    pub async fn key(&self, kid: &str) -> Result<Option<Vec<u8>>, Error> {
        let row = self
            .client()
            .await?
            .query_opt(
                "select public_key from gateway.keys where kid = $1 and retire_at > now()",
                &[&kid],
            )
            .await?;
        Ok(row.map(|r| r.get(0)))
    }

    /// Records a new session that ends after `lifetime`.
    pub async fn insert_session(&self, sid: &str, role: &str, database: &str, lifetime: Duration) -> Result<(), Error> {
        self.client()
            .await?
            .execute(
                "insert into gateway.sessions (sid, role, database, expires_at)
                 values ($1::text::uuid, $2, $3, now() + make_interval(secs => $4))",
                &[&sid, &role, &database, &lifetime.as_secs_f64()],
            )
            .await?;
        Ok(())
    }

    /// The session `sid`, unless it has ended or been unused for longer than `idle`.
    pub async fn session(&self, sid: &str, idle: Duration) -> Result<Option<StoredSession>, Error> {
        let row = self
            .client()
            .await?
            .query_opt(
                "select role, database, extract(epoch from expires_at)::bigint
                   from gateway.sessions
                  where sid::text = $1 and expires_at > now()
                    and last_seen > now() - make_interval(secs => $2)",
                &[&sid, &idle.as_secs_f64()],
            )
            .await?;
        Ok(row.map(|r| StoredSession {
            role: r.get(0),
            database: r.get(1),
            ends_at: u64::try_from(r.get::<_, i64>(2)).unwrap_or(0),
        }))
    }

    /// Deletes the session `sid`, which tells every proxy. Returns whether it existed.
    pub async fn delete_session(&self, sid: &str) -> Result<bool, Error> {
        let n = self
            .client()
            .await?
            .execute("delete from gateway.sessions where sid::text = $1", &[&sid])
            .await?;
        Ok(n > 0)
    }

    /// Marks the sessions `sids` as in use now. Returns the ones that still exist: any other has
    /// been deleted, which is a revocation.
    pub async fn touch(&self, sids: &[String]) -> Result<Vec<String>, Error> {
        if sids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self
            .client()
            .await?
            .query(
                "update gateway.sessions set last_seen = now() where sid::text = any($1) returning sid::text",
                &[&sids],
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    /// Which of `sids` still exist.
    pub async fn existing(&self, sids: &[String]) -> Result<Vec<String>, Error> {
        let rows = self
            .client()
            .await?
            .query(
                "select sid::text from gateway.sessions where sid::text = any($1)",
                &[&sids],
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    /// Records that the proxy `proxy` takes agents at `address`, as of now.
    pub async fn advertise(&self, address: &str, proxy: &str) -> Result<(), Error> {
        self.client()
            .await?
            .execute(
                "insert into gateway.proxies (address, proxy) values ($1, $2)
                 on conflict (address) do update set proxy = excluded.proxy, seen_at = now()",
                &[&address, &proxy],
            )
            .await?;
        Ok(())
    }

    /// The addresses advertised within `fresh`, in order, after deleting the ones older than that:
    /// a proxy that stopped refreshing its row has stopped.
    pub async fn proxies(&self, fresh: Duration) -> Result<Vec<String>, Error> {
        let client = self.client().await?;
        client
            .execute(
                "delete from gateway.proxies where seen_at <= now() - make_interval(secs => $1)",
                &[&fresh.as_secs_f64()],
            )
            .await?;
        let rows = client
            .query("select address from gateway.proxies order by address", &[])
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    /// Deletes the row of `address`, for a proxy that is stopping.
    pub async fn withdraw(&self, address: &str) -> Result<(), Error> {
        self.client()
            .await?
            .execute("delete from gateway.proxies where address = $1", &[&address])
            .await?;
        Ok(())
    }

    /// Deletes the sessions that have ended or been unused for longer than `idle`, which closes
    /// their connections on every proxy, and the keys that have retired.
    pub async fn sweep(&self, idle: Duration) -> Result<(), Error> {
        let client = self.client().await?;
        client
            .execute(
                "delete from gateway.sessions
                  where expires_at <= now() or last_seen <= now() - make_interval(secs => $1)",
                &[&idle.as_secs_f64()],
            )
            .await?;
        client
            .execute("delete from gateway.keys where retire_at <= now()", &[])
            .await?;
        Ok(())
    }

    /// Listens for revocations on a connection of its own, for as long as `revoked` has a
    /// receiver. Every deleted session's id goes to `revoked`. After the listening connection
    /// breaks and is made again, `None` goes to `revoked`: a revocation may have been missed, and
    /// the receiver should check its sessions against the database.
    ///
    /// # Errors
    ///
    /// When the first connection fails. Later failures are retried every second.
    pub async fn listen(self: &Arc<Self>, revoked: mpsc::UnboundedSender<Option<String>>) -> Result<(), Error> {
        let first = self.listen_once(revoked.clone()).await?;
        let db = self.clone();
        tokio::spawn(async move {
            let mut ended = first;
            loop {
                let _ = ended.await;
                if revoked.is_closed() {
                    return;
                }
                crate::event!(
                    Warn,
                    "state_listen_lost",
                    {},
                    "state database: listening connection lost, connecting again"
                );
                ended = loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if revoked.is_closed() {
                        return;
                    }
                    match db.listen_once(revoked.clone()).await {
                        Ok(ended) => break ended,
                        Err(e) => crate::event!(
                            Error, "state_error", { error: e.to_string() },
                            "state database: cannot listen: {e}"
                        ),
                    }
                };
                if revoked.send(None).is_err() {
                    return;
                }
            }
        });
        Ok(())
    }

    /// Connects, listens, and returns a task that ends when the connection does.
    async fn listen_once(
        &self,
        revoked: mpsc::UnboundedSender<Option<String>>,
    ) -> Result<tokio::task::JoinHandle<()>, Error> {
        let (client, mut connection) = self.listen_config.connect(self.tls.clone()).await?;
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Client>();
        let task = tokio::spawn(async move {
            // Keeps the client, and with it the connection, alive as long as this task.
            let mut _client = None;
            let mut ready_rx = Some(ready_rx);
            loop {
                let message = std::future::poll_fn(|cx| connection.poll_message(cx)).await;
                if let Some(rx) = ready_rx.as_mut()
                    && let Ok(client) = rx.try_recv()
                {
                    _client = Some(client);
                    ready_rx = None;
                }
                match message {
                    Some(Ok(AsyncMessage::Notification(n))) => {
                        if revoked.send(Some(n.payload().to_string())).is_err() {
                            return;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => return,
                }
            }
        });
        client.batch_execute(&format!("listen {REVOKE_CHANNEL}")).await?;
        let _ = ready_tx.send(client);
        Ok(task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_the_listening_connection_keepalives_the_url_does_not_set() {
        let plain = with_keepalives(&"postgres://gw@db/state".parse().unwrap());
        assert!(plain.get_keepalives());
        assert_eq!(plain.get_keepalives_idle(), Duration::from_secs(30));
        assert_eq!(plain.get_keepalives_interval(), Some(Duration::from_secs(10)));
        assert_eq!(plain.get_keepalives_retries(), Some(3));
        assert_eq!(plain.get_tcp_user_timeout(), Some(&Duration::from_secs(60)));

        let own = with_keepalives(
            &"host=db user=gw keepalives_idle=5 keepalives_interval=2 keepalives_retries=9 tcp_user_timeout=7000"
                .parse()
                .unwrap(),
        );
        assert_eq!(own.get_keepalives_idle(), Duration::from_secs(5));
        assert_eq!(own.get_keepalives_interval(), Some(Duration::from_secs(2)));
        assert_eq!(own.get_keepalives_retries(), Some(9));
        assert_eq!(own.get_tcp_user_timeout(), Some(&Duration::from_secs(7)));
    }
}
