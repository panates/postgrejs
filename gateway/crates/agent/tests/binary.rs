//! The `postgrejs-agent` binary as an operator runs it: `--check`, `--print-config`, the key
//! from `PGAGENT_KEY`, a run against a proxy in the test's process, a reload on `SIGHUP`, and
//! stopping on `SIGTERM`.

mod common;

use std::process::Stdio;
use std::time::Duration;

use common::{Proxy, WAIT, monitor_url, test_pg};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

const KEY: &str = "pgak_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// The agent binary, without the `PGAGENT_*` variables of the environment the tests run in.
fn agent() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postgrejs-agent"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("PGAGENT_") {
            command.env_remove(name);
        }
    }
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

/// Runs `command` to the end: whether it succeeded, its standard output and standard error.
async fn output(mut command: Command) -> (bool, String, String) {
    let out = timeout(WAIT, command.output()).await.unwrap().unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn flags(command: &mut Command, gateway: &str) {
    command
        .args(["--gateway", gateway, "--backend-address", "127.0.0.1:5432"])
        .args(["--database", "postgres", "--monitor-url"])
        .arg("postgres://monitor:s3cret@127.0.0.1/postgres");
}

#[tokio::test]
async fn checks_and_prints_its_configuration() {
    let mut command = agent();
    flags(&mut command, "wss://gw.example.com:9443");
    command.env("PGAGENT_KEY", KEY).arg("--check");
    assert_eq!(
        output(command).await,
        (true, "the configuration is valid\n".into(), String::new())
    );

    let mut command = agent();
    flags(&mut command, "wss://gw.example.com:9443");
    command.env("PGAGENT_KEY", KEY).arg("--print-config");
    let (ok, printed, _) = output(command).await;
    assert!(ok);
    assert!(printed.contains("gateway = \"wss://gw.example.com:9443\""), "{printed}");
    assert!(printed.contains("monitor:***@"), "{printed}");
    assert!(!printed.contains("s3cret") && !printed.contains(KEY), "{printed}");

    // Without a key, and with one that is not one, it says so and stops.
    let mut command = agent();
    flags(&mut command, "wss://gw.example.com:9443");
    command.arg("--check");
    let (ok, out, err) = output(command).await;
    assert!(!ok && out.is_empty());
    assert_eq!(err, "no registration key: set PGAGENT_KEY, or pass --key-file\n");

    let mut command = agent();
    command.env("PGAGENT_KEY", "secret").arg("--check");
    let (ok, _, err) = output(command).await;
    assert!(!ok);
    assert!(
        err.contains("PGAGENT_KEY does not hold a registration key") && !err.contains("secret\n"),
        "{err}"
    );
    assert!(err.contains("no gateway") && err.contains("no backend"), "{err}");
}

#[tokio::test]
async fn reads_its_options_from_the_environment() {
    let mut command = agent();
    command
        .env("PGAGENT_GATEWAY", "ws://127.0.0.1:9443")
        .env("PGAGENT_KEY", KEY)
        .env("PGAGENT_BACKEND_SOCKET", "/var/run/postgresql")
        .env("PGAGENT_DATABASES", "shop,accounting")
        .env("PGAGENT_MONITOR_URL", "postgres://monitor@127.0.0.1/postgres")
        .env("PGAGENT_LOG_LEVEL", "debug")
        .arg("--print-config");
    let (ok, printed, err) = output(command).await;
    assert!(ok, "{err}");
    assert!(printed.contains("socket = \"/var/run/postgresql\""), "{printed}");
    assert!(printed.contains("databases = [\"shop\", \"accounting\"]"), "{printed}");
    assert!(printed.contains("level = \"debug\""), "{printed}");
}

/// The binary registers with the proxy, takes a new log level on `SIGHUP`, reports a change it
/// cannot take, and stops on `SIGTERM`.
#[cfg(unix)]
#[tokio::test]
async fn runs_reloads_and_stops() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let dir = std::env::temp_dir().join(format!("postgrejs-agent-binary-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("agent.toml");
    let file = |level: &str, databases: &str| {
        format!(
            "version = 1\ngateway = \"ws://{}\"\n[backend]\naddress = \"{server}\"\ndatabases = [{databases}]\n\
             monitor_url = \"{}\"\n[log]\nlevel = \"{level}\"\n",
            proxy.tunnel,
            monitor_url(&server)
        )
    };
    std::fs::write(&config, file("info", "\"postgres\"")).unwrap();

    let mut command = agent();
    command
        .env("PGAGENT_KEY", &proxy.key)
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut line_containing = async |text: &str| loop {
        let line = timeout(WAIT, stderr.next_line()).await.unwrap().unwrap().unwrap();
        if line.contains(text) {
            return line;
        }
    };
    assert_eq!(
        line_containing("registered with").await,
        format!("registered with ws://{}: postgres", proxy.tunnel)
    );
    proxy.wait_for_agents(1).await;
    assert!(proxy.agents.links()[0].serves("postgres"));

    let pid = child.id().unwrap().to_string();
    let signal = async |name: &str| {
        let status = Command::new("kill").args([name, &pid]).status().await.unwrap();
        assert!(status.success());
    };
    std::fs::write(&config, file("warn", "\"*\"")).unwrap();
    signal("-HUP").await;
    assert_eq!(
        line_containing("reload:").await,
        "reload: backend.databases changed; restart the agent to apply it"
    );
    // The new level is warn, so the info line about the reload is no longer written; the next
    // reload with errors is.
    std::fs::write(&config, "version = 1\nport = 1\n").unwrap();
    signal("-HUP").await;
    line_containing("nothing changed").await;

    signal("-TERM").await;
    let status = timeout(WAIT, child.wait()).await.unwrap().unwrap();
    assert!(status.success());
    proxy.wait_for_agents(0).await;
}
