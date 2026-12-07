//! Revocations made in PostgreSQL itself: a role set to `NOLOGIN`, past its `VALID UNTIL`, or
//! dropped. The proxy cannot hear about these, so it asks. Every so often it reads `pg_roles` in
//! the customer's database for the roles it has sessions of, and ends the sessions of each role
//! that could no longer log in. `pg_roles` is readable by any role, so the monitor needs no
//! privileges.
//!
//! A changed password cannot be seen this way: that takes `pg_authid`, which only a superuser can
//! read. An application that changes a password and wants the old sessions gone ends them itself.
//!
//! Only sessions with connections on this proxy are checked. One that has none can only be used
//! again through a new login, which PostgreSQL itself refuses for such a role.
//!
//! With several upstreams each has a monitor of its own, since `pg_roles` belongs to one server:
//! it looks only at the sessions whose database that upstream takes.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio_postgres::Client;

use crate::Error;
use crate::pg_tls::PgTls;
use crate::session::Sessions;
use crate::upstream::Scope;

/// Watches the roles of the sessions in `sessions` for a database in `scope`, through the
/// database at `url`, until `sessions` is dropped. TLS follows the URL's `sslmode`, with the
/// server's certificate checked against `ca_file` when it is given (see [`PgTls`]). It waits the current value of `interval`
/// between rounds; a new value starts the wait over. Connection failures are logged and retried
/// on the next round.
///
/// # Errors
///
/// When `url` is not a PostgreSQL connection string, or `ca_file` cannot be read.
pub fn spawn(
    url: String,
    ca_file: Option<&Path>,
    sessions: &Arc<Sessions>,
    mut interval: watch::Receiver<Duration>,
    scope: Scope,
) -> Result<(), Error> {
    let config: tokio_postgres::Config = url.parse()?;
    let tls = PgTls::new(&config, ca_file)?;
    let weak = Arc::downgrade(sessions);
    tokio::spawn(async move {
        let mut client: Option<Client> = None;
        loop {
            let wait = *interval.borrow_and_update();
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                changed = interval.changed() => {
                    if changed.is_ok() {
                        continue;
                    }
                    // Nobody can change the interval any more: keep the last one.
                    tokio::time::sleep(wait).await;
                }
            }
            let Some(sessions) = weak.upgrade() else {
                return;
            };
            let roles = sessions.roles(&scope);
            if roles.is_empty() {
                continue;
            }
            if client.as_ref().is_none_or(Client::is_closed) {
                client = match config.connect(tls.clone()).await {
                    Ok((c, connection)) => {
                        tokio::spawn(connection);
                        Some(c)
                    }
                    Err(e) => {
                        crate::event!(
                            Error, "monitor_error", { error: e.to_string() },
                            "monitor: cannot connect: {e}"
                        );
                        continue;
                    }
                };
            }
            let c = client.as_ref().expect("connected above");
            match locked_out(c, &roles).await {
                Ok(locked) => {
                    for role in locked {
                        let n = sessions.end_role(&role, &scope).await;
                        crate::event!(
                            Info, "role_locked_out", { role: role, sessions: n },
                            "monitor: role {role} can no longer log in; ended {n} session(s)"
                        );
                    }
                }
                Err(e) => crate::event!(Error, "monitor_error", { error: e.to_string() }, "monitor: {e}"),
            }
        }
    });
    Ok(())
}

/// Which of `roles` could not log in now: gone, `NOLOGIN`, or past `VALID UNTIL`. An agent runs
/// the same query for the roles a proxy asks about.
///
/// # Errors
///
/// When the query fails.
pub async fn locked_out(client: &Client, roles: &[String]) -> Result<Vec<String>, Error> {
    let rows = client
        .query(
            "select r.name from unnest($1::text[]) as r(name)
              where not exists (
                select 1 from pg_roles p
                 where p.rolname = r.name and p.rolcanlogin
                   and (p.rolvaliduntil is null or p.rolvaliduntil > now()))",
            &[&roles],
        )
        .await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}
