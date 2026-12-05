//! The configuration file as an operator uses it: the proxy started from a file, a variable over
//! the file, `--check`, `--print-config`, the log in JSON, a reload on `SIGHUP`, and logins routed
//! to the upstream of their database.

mod common;

use std::path::PathBuf;

use common::{Proxy, WAIT, gateway, startup_message};
use fastwebsockets::{Frame, Payload, WebSocket};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::time::timeout;

type Client = WebSocket<TokioIo<Upgraded>>;

/// Writes `text` to a file of this test's own, readable by its owner only, and returns its path.
fn config_file(name: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("postgrejs-gateway-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

/// Starts the proxy with the file `path` and nothing else.
async fn start_with(path: &PathBuf) -> Proxy {
    let mut command = gateway();
    command.arg("--config").arg(path);
    Proxy::spawn(command).await
}

/// Reads standard error until a line containing `text`, and returns it.
async fn line_containing(proxy: &mut Proxy, text: &str) -> String {
    loop {
        let line = timeout(WAIT, proxy.stderr.next_line()).await.unwrap().unwrap().unwrap();
        if line.contains(text) {
            return line;
        }
    }
}

/// Sends a `StartupMessage` for `database`, and returns the client to keep the connection open.
async fn send_login(proxy: &Proxy, database: &str) -> Client {
    let mut client = proxy.connect().await;
    let startup = startup_message("alice", database);
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    client
}

#[tokio::test]
async fn starts_from_a_file_alone() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let path = config_file(
        "alone.toml",
        &format!(
            "version = 1\n[listen]\naddress = \"127.0.0.1:0\"\nallow_origins = [\"https://a.test\"]\n\
             [[upstream]]\naddress = \"{}\"\n",
            upstream.local_addr().unwrap()
        ),
    );
    let proxy = start_with(&path).await;
    assert!(proxy.try_connect(Some("https://b.test")).await.is_err());
    let mut client = proxy.try_connect(Some("https://a.test")).await.unwrap();
    let startup = startup_message("alice", "shop");
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = vec![0u8; startup.len()];
    pg.read_exact(&mut got).await.unwrap();
    assert_eq!(got, startup);
}

/// A variable wins over the file, as a container's deployment overrides the file in its image.
#[tokio::test]
async fn puts_a_variable_over_the_file() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let path = config_file(
        "overridden.toml",
        "version = 1\nlisten.address = \"127.0.0.1:0\"\n[[upstream]]\naddress = \"127.0.0.1:1\"\n",
    );
    let mut command = gateway();
    command
        .arg("--config")
        .arg(&path)
        .env("PGGATEWAY_UPSTREAM", upstream.local_addr().unwrap().to_string());
    let proxy = Proxy::spawn(command).await;
    let _client = send_login(&proxy, "shop").await;
    timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
}

#[tokio::test]
async fn checks_a_configuration_without_listening() {
    let good = config_file("good.toml", "version = 1\n[[upstream]]\naddress = \"127.0.0.1:1\"\n");
    let output = gateway().arg("--config").arg(&good).arg("--check").output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "the configuration is valid\n");

    let bad = config_file(
        "bad.toml",
        "version = 1\nsessions.idle = \"5d\"\nlog.level = \"loud\"\n[[upstream]]\naddress = \"127.0.0.1:1\"\n",
    );
    let output = gateway().arg("--config").arg(&bad).arg("--check").output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.lines().count(), 2, "{stderr}");
    assert!(
        stderr.contains("sessions.idle") && stderr.contains("log.level"),
        "{stderr}"
    );
}

#[tokio::test]
async fn prints_the_configuration_in_effect_without_passwords() {
    let path = config_file(
        "printed.toml",
        "version = 1\n[[upstream]]\naddress = \"127.0.0.1:1\"\nmonitor_url = \"postgres://m:s3cret@db/app\"\n",
    );
    let output = gateway()
        .arg("--config")
        .arg(&path)
        .arg("--print-config")
        .env("PGGATEWAY_SESSION_IDLE", "1h")
        .output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    assert!(output.status.success());
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        printed.contains("monitor_url = \"postgres://m:***@db/app\""),
        "{printed}"
    );
    assert!(printed.contains("idle = \"1h\""), "{printed}");
    assert!(printed.contains("address = \"127.0.0.1:8080\""), "{printed}");
    assert!(!printed.contains("s3cret"), "{printed}");
}

#[tokio::test]
async fn writes_its_log_as_json_when_asked() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut command = gateway();
    command.args([
        "--listen",
        "127.0.0.1:0",
        "--upstream",
        &upstream.local_addr().unwrap().to_string(),
        "--log-format",
        "json",
    ]);
    let mut proxy = Proxy::spawn(command).await;
    let _client = send_login(&proxy, "shop").await;
    let line = line_containing(&mut proxy, "\"connection_opened\"").await;
    assert!(line.starts_with('{') && line.ends_with('}'), "{line}");
    assert!(line.contains("\"connection\":1"), "{line}");
    assert!(line.contains("\"level\":\"info\""), "{line}");
    assert!(line.contains("\"msg\":\"connection 1 opened from 127.0.0.1:"), "{line}");
}

/// A login for a database no upstream takes gets PostgreSQL's own error, and each other login
/// goes to its database's server.
#[tokio::test]
async fn routes_each_login_by_its_database() {
    let accounting = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hr = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let path = config_file(
        "routes.toml",
        &format!(
            "version = 1\nlisten.address = \"127.0.0.1:0\"\n\
             [[upstream]]\ndatabase = \"accounting\"\naddress = \"{}\"\n\
             [[upstream]]\ndatabase = \"hr\"\naddress = \"{}\"\n",
            accounting.local_addr().unwrap(),
            hr.local_addr().unwrap()
        ),
    );
    let mut proxy = start_with(&path).await;
    let mut client = send_login(&proxy, "shop").await;
    let error = timeout(WAIT, client.read_frame())
        .await
        .unwrap()
        .unwrap()
        .payload
        .to_vec();
    assert_eq!(error[0], b'E');
    assert!(String::from_utf8_lossy(&error).contains("C3D000"));
    line_containing(&mut proxy, "no upstream takes database shop").await;

    let _client = send_login(&proxy, "hr").await;
    timeout(WAIT, hr.accept()).await.unwrap().unwrap();
    assert!(
        timeout(std::time::Duration::from_millis(300), accounting.accept())
            .await
            .is_err()
    );
}

/// `SIGHUP` applies the new origins at once, reports what needs a restart, and leaves the proxy
/// as it was when the file has errors.
#[cfg(unix)]
#[tokio::test]
async fn reloads_on_sighup() {
    let text = |origin: &str, listen: &str| {
        format!(
            "version = 1\n[listen]\naddress = \"{listen}\"\nallow_origins = [\"{origin}\"]\n\
             [[upstream]]\naddress = \"127.0.0.1:1\"\n"
        )
    };
    let path = config_file("reloaded.toml", &text("https://a.test", "127.0.0.1:0"));
    let mut proxy = start_with(&path).await;
    let hangup = |pid: u32| async move {
        let status = tokio::process::Command::new("kill")
            .args(["-HUP", &pid.to_string()])
            .status()
            .await
            .unwrap();
        assert!(status.success());
    };
    let pid = proxy.child.id().unwrap();
    assert!(proxy.try_connect(Some("https://b.test")).await.is_err());

    std::fs::write(&path, text("https://b.test", "127.0.0.1:1")).unwrap();
    hangup(pid).await;
    let line = line_containing(&mut proxy, "reload:").await;
    assert_eq!(line, "reload: listen.address changed; restart the proxy to apply it");
    line_containing(&mut proxy, "reloaded the configuration").await;
    assert!(proxy.try_connect(Some("https://b.test")).await.is_ok());
    assert!(proxy.try_connect(Some("https://a.test")).await.is_err());

    std::fs::write(&path, "version = 1\nlisten.adress = \"x\"\n").unwrap();
    hangup(pid).await;
    line_containing(&mut proxy, "nothing changed").await;
    assert!(proxy.try_connect(Some("https://b.test")).await.is_ok());
}
