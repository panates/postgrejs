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

/// `--service` is for the Windows Service Control Manager to start the proxy with: anywhere else,
/// and at a prompt on Windows, it stops at once and says why, as it does next to `--check` or a
/// subcommand.
#[tokio::test]
async fn runs_as_a_service_only_under_the_service_manager() {
    for args in [
        &["--upstream", "127.0.0.1:1", "--service"][..],
        &["--upstream", "127.0.0.1:1", "--service", "--check"],
        &["--service", "agent-key", "shop"],
    ] {
        let output = timeout(WAIT, gateway().args(args).output()).await.unwrap().unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--service"), "{args:?}: {stderr}");
    }
    let output = timeout(
        WAIT,
        gateway().args(["--upstream", "127.0.0.1:1", "--service"]).output(),
    );
    let stderr = String::from_utf8(output.await.unwrap().unwrap().stderr).unwrap();
    let expected = if cfg!(windows) {
        "--service is for the Windows Service Control Manager, which did not start this process"
    } else {
        "--service is for Windows"
    };
    assert!(stderr.starts_with(expected), "{stderr}");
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

/// A role over `[limits] connections_per_role` gets `53300`, and a reload that lifts the limit
/// applies to the next login.
#[cfg(unix)]
#[tokio::test]
async fn limits_a_role_until_a_reload_lifts_it() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let text = |limits: &str| {
        format!(
            "version = 1\nlisten.address = \"127.0.0.1:0\"\n[[upstream]]\naddress = \"{}\"\n{limits}",
            upstream.local_addr().unwrap()
        )
    };
    let path = config_file("limited.toml", &text("[limits]\nconnections_per_role = 1\n"));
    let mut proxy = start_with(&path).await;

    let _first = send_login(&proxy, "shop").await;
    let (_pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut second = send_login(&proxy, "shop").await;
    let frame = timeout(WAIT, second.read_frame()).await.unwrap().unwrap();
    assert_eq!(frame.payload[0], b'E');
    assert!(
        String::from_utf8_lossy(&frame.payload).contains("C53300\0Mtoo many connections for role \"alice\"\0"),
        "{:?}",
        String::from_utf8_lossy(&frame.payload)
    );
    line_containing(
        &mut proxy,
        "role alice has reached its connection limit of 1 on 127.0.0.1:",
    )
    .await;

    std::fs::write(&path, text("")).unwrap();
    let status = tokio::process::Command::new("kill")
        .args(["-HUP", &proxy.child.id().unwrap().to_string()])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    line_containing(&mut proxy, "reloaded the configuration").await;
    let _third = send_login(&proxy, "shop").await;
    timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
}

/// Whether a TLS handshake with the proxy at `addr` succeeds trusting `certified` alone.
async fn trusts(addr: &str, certified: &rcgen::CertifiedKey<rcgen::KeyPair>) -> bool {
    use std::sync::Arc;
    use tokio_rustls::rustls::crypto::ring;
    use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(certified.cert.der().to_vec())).unwrap();
    let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from("127.0.0.1").unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .is_ok()
}

/// A certificate renewed in place is served from the next connection on, with no `SIGHUP`. A
/// pair caught halfway through being written is reported, and the one before stays.
#[tokio::test]
async fn serves_a_renewed_certificate_without_a_signal() {
    let first = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let cert = config_file("renewed-cert.pem", &first.cert.pem());
    let key = config_file("renewed-key.pem", &first.signing_key.serialize_pem());
    let mut command = gateway();
    command
        .args(["--listen", "127.0.0.1:0", "--upstream", "127.0.0.1:1"])
        .args(["--certificate-check-interval", "1s", "--tls-cert"])
        .arg(&cert)
        .arg("--tls-key")
        .arg(&key);
    let mut proxy = Proxy::spawn(command).await;
    assert!(trusts(&proxy.addr, &first).await);

    // The new certificate without its key does not go with the old key.
    let second = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    std::fs::write(&cert, second.cert.pem()).unwrap();
    line_containing(&mut proxy, "cannot serve the relay's certificate").await;
    assert!(trusts(&proxy.addr, &first).await);

    std::fs::write(&key, second.signing_key.serialize_pem()).unwrap();
    let line = line_containing(&mut proxy, "certificate from").await;
    assert_eq!(
        line,
        format!("serving the relay's certificate from {} again", cert.display())
    );
    assert!(trusts(&proxy.addr, &second).await);
    assert!(!trusts(&proxy.addr, &first).await);
}

/// Behind a trusted balancer that sends the PROXY protocol, the log names the client, not the
/// balancer.
#[tokio::test]
async fn logs_the_client_a_trusted_balancer_names() {
    use tokio::io::AsyncWriteExt;

    let mut command = gateway();
    command.args([
        "--listen",
        "127.0.0.1:0",
        "--upstream",
        "127.0.0.1:1",
        "--trusted-proxy",
        "127.0.0.1",
        "--proxy-protocol",
    ]);
    let mut proxy = Proxy::spawn(command).await;
    let mut stream = tokio::net::TcpStream::connect(&proxy.addr).await.unwrap();
    let request = format!(
        "PROXY TCP4 203.0.113.5 127.0.0.1 51234 8080\r\nGET / HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\n\
         Connection: upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        proxy.addr
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let line = line_containing(&mut proxy, "opened from").await;
    assert_eq!(line, "connection 1 opened from 203.0.113.5:51234");
}
