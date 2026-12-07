//! What the agent reads from the local server: the databases it is told to relay to, the
//! server's version and whether it is a primary, which roles can no longer log in, all through
//! the monitor URL; and whether the server lets a login in without a password, or asks for an
//! OAuth token, the way a relayed login reaches it.

use std::time::Duration;

use postgrejs_gateway_core::monitor::locked_out;
use postgrejs_gateway_core::pg_tls::PgTls;
use postgrejs_gateway_core::wire::{self, FirstAuthentication, ProtocolError, first_authentication};
use postgrejs_gateway_protocol::control::{Database, ServerRole};
use postgrejs_gateway_protocol::keys::Grant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{Backend, ServerIo};

/// How long the connection and its three queries may take.
pub const DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);

/// The databases found, and the ones asked for by name that the server does not have or that
/// do not allow connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub databases: Vec<Database>,
    pub missing: Vec<String>,
}

/// Reads, through `url` with `tls`, which of the databases `wanted` names the server has.
///
/// # Errors
///
/// When the server cannot be reached or a query fails, with the reason.
pub async fn discover(url: &str, tls: &PgTls, wanted: &Grant) -> Result<Found, String> {
    tokio::time::timeout(DISCOVER_TIMEOUT, read(url, tls, wanted))
        .await
        .map_err(|_| "the monitor URL's server did not answer in time".to_string())?
}

async fn read(url: &str, tls: &PgTls, wanted: &Grant) -> Result<Found, String> {
    let (client, connection) = tokio_postgres::connect(url, tls.clone())
        .await
        .map_err(|e| format!("cannot connect through the monitor URL: {e}"))?;
    let connection = tokio::spawn(connection);
    let query = async {
        let names: Vec<String> = client
            .query(
                "select datname from pg_database where datallowconn and not datistemplate order by datname",
                &[],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let version: String = client.query_one("show server_version", &[]).await?.get(0);
        let replica: bool = client.query_one("select pg_is_in_recovery()", &[]).await?.get(0);
        Ok::<_, tokio_postgres::Error>((names, version, replica))
    };
    let result = query.await;
    drop(client);
    let _ = connection.await;
    let (names, server_version, replica) = result.map_err(|e| format!("reading the server's databases: {e}"))?;
    let role = if replica {
        ServerRole::Replica
    } else {
        ServerRole::Primary
    };
    let database = |name: &str| Database {
        name: name.to_string(),
        server_version: server_version.clone(),
        role,
    };
    Ok(match wanted {
        Grant::All => Found {
            databases: names.iter().map(|n| database(n)).collect(),
            missing: Vec::new(),
        },
        Grant::Only(only) => Found {
            databases: only.iter().filter(|n| names.contains(n)).map(|n| database(n)).collect(),
            missing: only.iter().filter(|n| !names.contains(n)).cloned().collect(),
        },
    })
}

/// Which of `roles` can no longer log in to the server at `url`, reached with `tls`: gone,
/// `NOLOGIN`, or past `VALID UNTIL`. A proxy asks this in place of reading `pg_roles` itself.
///
/// # Errors
///
/// When the server cannot be reached or the query fails, with the reason.
pub async fn locked_roles(url: &str, tls: &PgTls, roles: &[String]) -> Result<Vec<String>, String> {
    let read = async {
        let (client, connection) = tokio_postgres::connect(url, tls.clone())
            .await
            .map_err(|e| format!("cannot connect through the monitor URL: {e}"))?;
        let connection = tokio::spawn(connection);
        let result = locked_out(&client, roles).await;
        drop(client);
        let _ = connection.await;
        result.map_err(|e| format!("reading pg_roles: {e}"))
    };
    tokio::time::timeout(DISCOVER_TIMEOUT, read)
        .await
        .map_err(|_| "the monitor URL's server did not answer in time".to_string())?
}

/// The predefined roles whose members can reach the server's files or run programs on it, which
/// PostgreSQL's documentation counts as able to gain a superuser's access.
pub const SUPERUSER_EQUIVALENT: [&str; 3] = [
    "pg_execute_server_program",
    "pg_read_server_files",
    "pg_write_server_files",
];

/// Why `role` may not log in with an access token on the server at `url`, reached with `tls`, one
/// reason for each role that makes it so; empty when it may. A role may not when it is, or can
/// `SET ROLE` to, a superuser or a role with `REPLICATION` or `BYPASSRLS`, none of which is
/// inherited, or when it is a member of one of [`SUPERUSER_EQUIVALENT`], which are. A role that
/// is forbidden itself gets that one reason only.
///
/// # Errors
///
/// When the server cannot be reached, does not answer in time, or has no such role.
pub async fn forbidden_role(url: &str, tls: &PgTls, role: &str) -> Result<Vec<String>, String> {
    let read = async {
        let (client, connection) = tokio_postgres::connect(url, tls.clone())
            .await
            .map_err(|e| format!("cannot connect through the monitor URL: {e}"))?;
        let connection = tokio::spawn(connection);
        // pg_has_role knows 'SET' from PostgreSQL 16. Token logins need 18, so no older server
        // is asked.
        let rows = client
            .query(
                "select r.rolname, r.rolsuper, r.rolreplication, r.rolbypassrls
                   from pg_roles r
                  where (pg_has_role($1::text::name, r.oid, 'SET')
                         and (r.rolsuper or r.rolreplication or r.rolbypassrls))
                     or (r.rolname = any($2) and pg_has_role($1::text::name, r.oid, 'MEMBER'))
                  order by r.rolname",
                &[&role, &SUPERUSER_EQUIVALENT.to_vec()],
            )
            .await;
        drop(client);
        let _ = connection.await;
        // The server's own message, such as that the role does not exist, rather than "db error".
        let rows = rows.map_err(|e| {
            let why = e
                .as_db_error()
                .map_or_else(|| e.to_string(), |db| db.message().to_string());
            format!("reading pg_roles: {why}")
        })?;
        // A role that is forbidden itself needs no other reason, and a superuser would otherwise
        // list every role on the server: pg_has_role says yes to all of them.
        let own = rows.iter().find(|row| row.get::<_, &str>(0) == role);
        Ok(own
            .map_or(&rows[..], std::slice::from_ref)
            .iter()
            .map(|row| {
                let name: String = row.get(0);
                let what = match (row.get::<_, bool>(1), row.get::<_, bool>(2), row.get::<_, bool>(3)) {
                    (true, _, _) => "a superuser",
                    (_, true, _) => "a role with REPLICATION",
                    (_, _, true) => "a role with BYPASSRLS",
                    _ => "a role that reaches the server's files or programs",
                };
                if name == role {
                    format!("{role} is {what}")
                } else {
                    format!("{role} can become {name}, {what}")
                }
            })
            .collect())
    };
    tokio::time::timeout(DISCOVER_TIMEOUT, read)
        .await
        .map_err(|_| "the monitor URL's server did not answer in time".to_string())?
}

/// Whether the server at `backend` lets the monitor URL's role into its database without asking
/// for a password. The agent connects the way a relayed login arrives, which is not always the
/// way the monitor URL does: over the Unix socket, `pg_hba.conf` often says `trust` or `peer`.
///
/// # Errors
///
/// When `url` is not a connection string, the server cannot be reached, or it does not answer in
/// time.
pub async fn lets_in_without_a_password(backend: &Backend, url: &str) -> Result<bool, String> {
    let (first, mut server) = first_answer(backend, url, first_authentication).await?;
    if first == FirstAuthentication::Passwordless {
        // A Terminate, so the server does not log the session as lost.
        let _ = server.write_all(b"X\0\0\0\x04").await;
    }
    Ok(first == FirstAuthentication::Passwordless)
}

/// Whether the server at `backend`, the agent's route for token logins, asks the monitor URL's
/// role for an `OAUTHBEARER` token, which is what its `pg_hba.conf` line says when it has the
/// `oauth` method.
///
/// # Errors
///
/// As [`lets_in_without_a_password`].
pub async fn offers_oauth(backend: &Backend, url: &str) -> Result<bool, String> {
    Ok(first_answer(backend, url, wire::offers_oauth).await?.0)
}

/// Logs in to the server at `backend` as the monitor URL's role and database, without a
/// password, and reads its answer until `read` can tell what it says. Returns that and the open
/// connection.
async fn first_answer<T>(
    backend: &Backend,
    url: &str,
    read: fn(&[u8]) -> Result<Option<T>, ProtocolError>,
) -> Result<(T, Box<dyn ServerIo>), String> {
    let config: tokio_postgres::Config = url.parse().map_err(|e| format!("the monitor URL: {e}"))?;
    let user = config.get_user().unwrap_or("postgres").to_string();
    let database = config.get_dbname().unwrap_or(&user).to_string();
    let ask = async {
        let mut server = backend.connect().await.map_err(|e| e.to_string())?;
        server
            .write_all(&startup_message(&user, &database))
            .await
            .map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            if let Some(answer) = read(&bytes).map_err(|e| e.to_string())? {
                return Ok((answer, server));
            }
            let n = server.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the server closed the connection before it answered the login".to_string());
            }
            bytes.extend_from_slice(&buf[..n]);
        }
    };
    tokio::time::timeout(DISCOVER_TIMEOUT, ask)
        .await
        .map_err(|_| "the server did not answer the login in time".to_string())?
}

/// A `StartupMessage` of protocol 3.0 for `user` and `database`.
fn startup_message(user: &str, database: &str) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    for (name, value) in [("user", user), ("database", database)] {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut message = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    message.extend(body);
    message
}
