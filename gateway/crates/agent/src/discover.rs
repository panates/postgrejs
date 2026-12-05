//! What the agent registers: the databases of the local server it is told to relay to, the
//! server's version, and whether it is a primary, read through the monitor URL.

use std::time::Duration;

use postgrejs_gateway_protocol::control::{Database, ServerRole};
use postgrejs_gateway_protocol::keys::Grant;
use tokio_postgres::NoTls;

/// How long the connection and its three queries may take.
pub const DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);

/// The databases found, and the ones asked for by name that the server does not have or that
/// do not allow connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub databases: Vec<Database>,
    pub missing: Vec<String>,
}

/// Reads, through `url`, which of the databases `wanted` names the server has.
///
/// # Errors
///
/// When the server cannot be reached or a query fails, with the reason.
pub async fn discover(url: &str, wanted: &Grant) -> Result<Found, String> {
    tokio::time::timeout(DISCOVER_TIMEOUT, read(url, wanted))
        .await
        .map_err(|_| "the monitor URL's server did not answer in time".to_string())?
}

async fn read(url: &str, wanted: &Grant) -> Result<Found, String> {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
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
