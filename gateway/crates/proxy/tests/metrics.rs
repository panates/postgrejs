//! The metrics and health checks on `--metrics-listen`, as Prometheus and a load balancer read
//! them.

mod common;

use common::{Proxy, WAIT, gateway};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Starts the proxy with these arguments and `--metrics-listen` on a free port, and returns it
/// with the metrics' address.
async fn start(args: &[&str]) -> (Proxy, String) {
    let mut command = gateway();
    command
        .args(["--listen", "127.0.0.1:0", "--metrics-listen", "127.0.0.1:0"])
        .args(args);
    let mut proxy = Proxy::spawn(command).await;
    let line = timeout(WAIT, proxy.stdout.next_line()).await.unwrap().unwrap().unwrap();
    let metrics = line.strip_prefix("metrics on http://").expect(&line).to_string();
    (proxy, metrics)
}

/// The status code and body of `GET path` at `addr`.
async fn get(addr: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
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

/// The value of the sample `series`, a metric's name with its labels.
fn value(metrics: &str, series: &str) -> Option<u64> {
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
}

#[tokio::test]
async fn serves_metrics_and_health_checks() {
    let (proxy, metrics) = start(&["--upstream", "127.0.0.1:1"]).await;
    assert_eq!(get(&metrics, "/healthz").await, (200, "ok\n".to_string()));
    assert_eq!(get(&metrics, "/readyz").await, (200, "ready\n".to_string()));
    assert_eq!(get(&metrics, "/").await.0, 404);

    let (status, text) = get(&metrics, "/metrics").await;
    assert_eq!(status, 200);
    let version = format!("postgrejs_gateway_info{{version=\"{}\"}}", env!("CARGO_PKG_VERSION"));
    assert_eq!(value(&text, &version), Some(1), "{text}");
    assert_eq!(value(&text, "postgrejs_gateway_connections"), Some(0), "{text}");
    assert_eq!(value(&text, "postgrejs_gateway_sessions"), Some(0));
    assert_eq!(value(&text, "postgrejs_gateway_agents"), Some(0));
    assert_eq!(
        value(
            &text,
            "postgrejs_gateway_connections_refused_total{limit=\"per_address\"}"
        ),
        Some(0),
        "{text}"
    );
    assert!(!text.contains("certificate_expiry"), "no TLS, no expiry: {text}");

    // A connection counts while it is open, and so do the bytes of its first message.
    let mut client = proxy.connect().await;
    let startup = common::startup_message("alice", "shop");
    client
        .write_frame(fastwebsockets::Frame::binary(fastwebsockets::Payload::Borrowed(
            &startup,
        )))
        .await
        .unwrap();
    // The upstream refuses the connection, and the relay closes the WebSocket.
    let close = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close.opcode, fastwebsockets::OpCode::Close);
    let text = loop {
        let (_, text) = get(&metrics, "/metrics").await;
        if value(&text, "postgrejs_gateway_connections") == Some(0) {
            break text;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(
        value(&text, "postgrejs_gateway_relayed_bytes_total{direction=\"to_server\"}"),
        Some(startup.len() as u64),
        "{text}"
    );
    assert_eq!(
        value(&text, "postgrejs_gateway_events_total{event=\"connection_opened\"}"),
        Some(1),
        "{text}"
    );
}

#[tokio::test]
async fn reports_when_the_certificate_expires() {
    let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    params.not_after = rcgen::date_time_ymd(2031, 7, 15);
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    let dir = std::env::temp_dir().join(format!("postgrejs-gateway-metrics-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert_file, key_file) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert_file, cert.pem()).unwrap();
    std::fs::write(&key_file, key.serialize_pem()).unwrap();

    let (cert_arg, key_arg) = (cert_file.display().to_string(), key_file.display().to_string());
    let args = [
        "--upstream",
        "127.0.0.1:1",
        "--tls-cert",
        &cert_arg,
        "--tls-key",
        &key_arg,
    ];
    let (_proxy, metrics) = start(&args).await;
    let (_, text) = get(&metrics, "/metrics").await;
    assert_eq!(
        value(
            &text,
            "postgrejs_gateway_certificate_expiry_timestamp_seconds{listener=\"relay\"}"
        ),
        Some(1_941_840_000),
        "{text}"
    );
}

#[tokio::test]
async fn refuses_an_address_it_cannot_listen_on() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let output = gateway()
        .args([
            "--listen",
            "127.0.0.1:0",
            "--upstream",
            "127.0.0.1:1",
            "--metrics-listen",
            &addr,
        ])
        .output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("cannot serve the metrics on {addr}")),
        "{stderr}"
    );
}
