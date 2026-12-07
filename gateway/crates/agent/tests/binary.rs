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

/// `--service` is for the Windows Service Control Manager to start the agent with: anywhere
/// else, and at a prompt on Windows, it stops at once and says why.
#[tokio::test]
async fn runs_as_a_service_only_under_the_service_manager() {
    let mut command = agent();
    flags(&mut command, "ws://127.0.0.1:1");
    command.env("PGAGENT_KEY", KEY).arg("--service");
    let (ok, stdout, stderr) = output(command).await;
    assert!(!ok);
    assert_eq!(stdout, "");
    let expected = if cfg!(windows) {
        "--service is for the Windows Service Control Manager, which did not start this process"
    } else {
        "--service is for Windows"
    };
    assert!(stderr.starts_with(expected), "{stderr}");

    let mut command = agent();
    command.args(["--service", "--check"]);
    let (ok, _, stderr) = output(command).await;
    assert!(!ok);
    assert!(stderr.contains("--check"), "{stderr}");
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

/// The status code and body of `GET path` at `addr`.
async fn get(addr: &str, path: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(WAIT, stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let status = response[9..12].parse().unwrap();
    let body = response.split_once("\r\n\r\n").unwrap().1.to_string();
    (status, body)
}

/// Starts the agent with `--metrics-listen` on a free port, and returns it with the metrics'
/// address.
async fn start_with_metrics(mut command: Command) -> (tokio::process::Child, String) {
    command
        .args(["--metrics-listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = timeout(WAIT, stdout.next_line()).await.unwrap().unwrap().unwrap();
    let addr = line.strip_prefix("metrics on http://").expect(&line).to_string();
    (child, addr)
}

/// With no tunnel open the agent is alive but not ready, and says why.
#[tokio::test]
async fn is_not_ready_without_a_tunnel() {
    let mut command = agent();
    command
        .env("PGAGENT_KEY", KEY)
        .args(["--gateway", "ws://127.0.0.1:1", "--backend-address", "127.0.0.1:1"])
        .args([
            "--database",
            "postgres",
            "--monitor-url",
            "postgres://monitor@127.0.0.1:1/postgres",
        ]);
    let (_child, metrics) = start_with_metrics(command).await;
    assert_eq!(get(&metrics, "/healthz").await, (200, "ok\n".to_string()));
    assert_eq!(
        get(&metrics, "/readyz").await,
        (503, "no tunnel to a proxy is open\n".to_string())
    );
    let (_, text) = get(&metrics, "/metrics").await;
    assert!(
        text.contains("postgrejs_agent_tunnel_up{gateway=\"ws://127.0.0.1:1\"} 0\n"),
        "{text}"
    );
    assert!(text.contains("postgrejs_agent_connections 0\n"), "{text}");
}

/// Once registered with a proxy, the agent is ready and reports the tunnel open.
#[tokio::test]
async fn is_ready_once_registered() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let mut command = agent();
    command
        .env("PGAGENT_KEY", &proxy.key)
        .args([
            "--gateway",
            &format!("ws://{}", proxy.tunnel),
            "--backend-address",
            &server,
        ])
        .args(["--database", "postgres", "--monitor-url", &monitor_url(&server)]);
    let (_child, metrics) = start_with_metrics(command).await;
    proxy.wait_for_agents(1).await;
    let ready = timeout(WAIT, async {
        loop {
            let answer = get(&metrics, "/readyz").await;
            if answer.0 == 200 {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ready.1, "ready\n");
    let (_, text) = get(&metrics, "/metrics").await;
    let up = format!("postgrejs_agent_tunnel_up{{gateway=\"ws://{}\"}} 1\n", proxy.tunnel);
    assert!(text.contains(&up), "{text}");
    assert!(
        text.contains("postgrejs_agent_events_total{event=\"registered\"} 1\n"),
        "{text}"
    );
}
