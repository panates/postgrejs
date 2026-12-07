//! The role monitor against the PostgreSQL that `PGGATEWAY_TEST_PG` names as `host:port`
//! (the `postgres` role must get in without a password and may create roles). Each test makes a
//! role of its own and drops it after. The logins themselves go to a fake PostgreSQL, so the role
//! only has to exist where the monitor looks. Without the variable the tests pass without doing
//! anything, and say so.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{SUBPROTOCOL_V1, close_code, config, fake_upstream, log_in_as};
use postgrejs_gateway_core::session::{Sessions, Settings};
use postgrejs_gateway_core::upstream::Scope;
use postgrejs_gateway_core::{CLOSE_SESSION_ENDED, monitor, serve_with};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls};

const INTERVAL: Duration = Duration::from_millis(200);

/// A login role of the test's own, dropped when this is.
struct TestRole {
    server: String,
    name: String,
}

impl TestRole {
    async fn create() -> Option<Self> {
        let Ok(server) = std::env::var("PGGATEWAY_TEST_PG") else {
            eprintln!("skipped: PGGATEWAY_TEST_PG is not set");
            return None;
        };
        let name = format!(
            "postgrejs_gateway_role_{}",
            postgrejs_gateway_core::token::random_hex(6)
        );
        let role = TestRole { server, name };
        role.admin()
            .await
            .batch_execute(&format!("create role {} login", role.name))
            .await
            .unwrap();
        Some(role)
    }

    fn url(&self) -> String {
        format!("postgres://postgres@{}/postgres", self.server)
    }

    async fn admin(&self) -> Client {
        let (client, connection) = tokio_postgres::connect(&self.url(), NoTls).await.unwrap();
        tokio::spawn(connection);
        client
    }
}

impl Drop for TestRole {
    fn drop(&mut self) {
        let url = self.url();
        let name = self.name.clone();
        // A runtime of its own: the test's is shutting down.
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async move {
                let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
                tokio::spawn(connection);
                let _ = client.batch_execute(&format!("drop role if exists {name}")).await;
            });
        })
        .join()
        .unwrap();
    }
}

/// A proxy whose monitor reads the test server every [`INTERVAL`], for the sessions of databases
/// in `scope`.
async fn proxy(role: &TestRole, scope: Scope) -> (SocketAddr, Arc<Sessions>, TcpListener) {
    let sessions = Sessions::new(Settings::default());
    monitor::spawn(role.url(), None, &sessions, watch::channel(INTERVAL).1, scope).unwrap();
    let (upstream, addr) = fake_upstream().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    tokio::spawn(serve_with(listener, config(addr), sessions.clone()));
    (relay, sessions, upstream)
}

/// Logs in as `role`, runs `sql` against the server with `{role}` filled in, and returns whether
/// the connection was closed with 4003 within a few rounds of the monitor.
async fn closed_after(role: &TestRole, sql: &str) -> bool {
    closed_after_in(role, sql, Scope::all()).await
}

/// [`closed_after`] with a monitor that watches only the databases in `scope`. The login is to
/// `shop`.
async fn closed_after_in(role: &TestRole, sql: &str, scope: Scope) -> bool {
    let (relay, sessions, upstream) = proxy(role, scope).await;
    let (mut client, _pg, _) = log_in_as(relay, &upstream, &[SUBPROTOCOL_V1], &role.name).await;
    // Unchanged for a few rounds first: a role that can log in is left alone.
    assert!(timeout(INTERVAL * 3, client.read_frame()).await.is_err());

    if !sql.is_empty() {
        role.admin()
            .await
            .batch_execute(&sql.replace("{role}", &role.name))
            .await
            .unwrap();
    }
    let closed = match timeout(INTERVAL * 5, client.read_frame()).await {
        Ok(frame) => close_code(&frame.unwrap()) == CLOSE_SESSION_ENDED,
        Err(_) => false,
    };
    assert_eq!(sessions.is_empty(), closed);
    closed
}

#[tokio::test]
async fn ends_the_sessions_of_a_role_set_to_nologin() {
    let Some(role) = TestRole::create().await else { return };
    assert!(closed_after(&role, "alter role {role} nologin").await);
}

#[tokio::test]
async fn ends_the_sessions_of_a_role_past_its_valid_until() {
    let Some(role) = TestRole::create().await else { return };
    assert!(closed_after(&role, "alter role {role} valid until '2000-01-01'").await);
}

#[tokio::test]
async fn ends_the_sessions_of_a_dropped_role() {
    let Some(role) = TestRole::create().await else { return };
    assert!(closed_after(&role, "drop role {role}").await);
}

#[tokio::test]
async fn leaves_a_role_that_can_still_log_in() {
    let Some(role) = TestRole::create().await else { return };
    assert!(!closed_after(&role, "alter role {role} valid until 'infinity'").await);
}

#[tokio::test]
async fn leaves_the_sessions_of_another_upstreams_databases() {
    let Some(role) = TestRole::create().await else { return };
    let scope = Scope::Only("accounting".to_string());
    assert!(!closed_after_in(&role, "alter role {role} nologin", scope).await);
}

#[tokio::test]
async fn waits_the_interval_it_is_given_last() {
    let Some(role) = TestRole::create().await else { return };
    let sessions = Sessions::new(Settings::default());
    let (interval, watched) = watch::channel(Duration::from_secs(3600));
    monitor::spawn(role.url(), None, &sessions, watched, Scope::all()).unwrap();
    let (upstream, addr) = fake_upstream().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    tokio::spawn(serve_with(listener, config(addr), sessions.clone()));
    let (mut client, _pg, _) = log_in_as(relay, &upstream, &[SUBPROTOCOL_V1], &role.name).await;
    role.admin()
        .await
        .batch_execute(&format!("alter role {} nologin", role.name))
        .await
        .unwrap();
    // An hour between rounds: nothing happens yet.
    assert!(timeout(INTERVAL * 2, client.read_frame()).await.is_err());
    interval.send(INTERVAL).unwrap();
    let frame = timeout(INTERVAL * 5, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
}
