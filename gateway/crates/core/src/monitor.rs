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

use std::sync::Arc;
use std::time::Duration;

use tokio_postgres::{Client, NoTls};

use crate::Error;
use crate::session::Sessions;

/// Watches the roles of `sessions` through the database at `url`, every `interval`, until
/// `sessions` is dropped. Connection failures are logged and retried on the next round.
pub fn spawn(url: String, sessions: &Arc<Sessions>, interval: Duration) -> Result<(), Error> {
    let config: tokio_postgres::Config = url.parse()?;
    let weak = Arc::downgrade(sessions);
    tokio::spawn(async move {
        let mut client: Option<Client> = None;
        loop {
            tokio::time::sleep(interval).await;
            let Some(sessions) = weak.upgrade() else {
                return;
            };
            let roles = sessions.roles();
            if roles.is_empty() {
                continue;
            }
            if client.as_ref().is_none_or(Client::is_closed) {
                client = match config.connect(NoTls).await {
                    Ok((c, connection)) => {
                        tokio::spawn(connection);
                        Some(c)
                    }
                    Err(e) => {
                        eprintln!("monitor: cannot connect: {e}");
                        continue;
                    }
                };
            }
            let c = client.as_ref().expect("connected above");
            match locked_out(c, &roles).await {
                Ok(locked) => {
                    for role in locked {
                        let n = sessions.end_role(&role).await;
                        eprintln!("monitor: role {role} can no longer log in; ended {n} session(s)");
                    }
                }
                Err(e) => eprintln!("monitor: {e}"),
            }
        }
    });
    Ok(())
}

/// Which of `roles` could not log in now: gone, `NOLOGIN`, or past `VALID UNTIL`.
async fn locked_out(client: &Client, roles: &[String]) -> Result<Vec<String>, Error> {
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
